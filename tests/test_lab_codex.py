"""Offline integration: real PostgreSQL and Codex app-server, fixture ACP and model."""
import json
import os
from pathlib import Path
import shutil
import sys
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from apps.lab import room
from lab_setup import fixture_doc, lesson, research, wait_leaders
import training


ACP = """
import {createInterface} from 'node:readline';
export async function runCli() {
  const send = body => console.log(JSON.stringify({jsonrpc:"2.0", ...body}));
  for await (const line of createInterface({input:process.stdin})) {
    const {method,id}=JSON.parse(line);
    if(method==='session/prompt'){
      const text=JSON.stringify({action:"done",progress:"DSH fixture"});
      send({method:"session/update",params:{update:{sessionUpdate:"agent_message_chunk",content:{text}}}});
    }
    send({id,result:{sessionId:"fixture",stopReason:"end_turn"}});
  }
}
"""


class LocalResponses(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        self.send_error(404)

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.calls.append(request)
        answer = json.dumps({"action": "done", "progress": "Codex fixture"})
        events = [
            dict(type="response.created", response={"id": "resp_local"}),
            dict(type="response.output_item.done", item=dict(
                type="message", id="msg_local", phase="final_answer", role="assistant",
                content=[dict(type="output_text", text=answer)])),
            dict(type="response.completed", response=dict(
                id="resp_local", status="completed",
                usage=dict(input_tokens=12, output_tokens=3, total_tokens=15))),
        ]
        data = "".join("event: " + e["type"] + "\ndata: " + json.dumps(e) + "\n\n" for e in events).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


class CodexLabTest(unittest.TestCase):
    def test_codex_does_not_require_gateway(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(room, "load_hhh_key", side_effect=AssertionError):
            lab = room.Lab()
            lab.harness, lab.dsh_available = "codex", False
            env = lab._build_runtime_env(Path(tmp), "1", "2", "test", False)
            self.assertEqual(env["RUNTIME_HARNESS"], "codex")
            self.assertEqual(env["RUNTIME_MODEL_URL"], "")
            self.assertEqual(env["RUNTIME_MODEL_KEY"], "")

    def test_mixed_employees(self):
        codex = room.codex_executable()
        node = shutil.which("node")
        if not codex or not node:
            self.skipTest("Local Codex CLI and Node required for the protocol smoke test")
        server = ThreadingHTTPServer(("127.0.0.1", 0), LocalResponses)
        server.calls = []
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
            base = Path(tmp)
            home = base / "codex"
            home.mkdir()
            (home / "config.toml").write_text(f"""
model_provider = "fixture"
model = "offline-test-model"
[model_providers.fixture]
name = "Local fixture"
base_url = "http://127.0.0.1:{server.server_port}/v1"
wire_api = "responses"
request_max_retries = 0
stream_max_retries = 0
""", encoding="utf-8")
            (base / "acp.mjs").write_text(ACP, encoding="utf-8")
            config = dict(AI_COMPANY_PROJECTS_ROOT=str(base), RUNTIME_CODEX_HOME=str(home),
                          RUNTIME_CODEX_EXE=codex, RUNTIME_CODEX_MODEL="offline-test-model",
                          RUNTIME_DSH_EXE=node, RUNTIME_DSH_BIN_JS=str(base / "acp.mjs"),
                          LAB_DSH_DESKTOP="0", RUNTIME_DSH_PERMISSION_MODE="danger-full-access",
                          NO_PROXY="127.0.0.1,localhost", HTTPS_PROXY="http://127.0.0.1:1")
            with patch.dict(os.environ, config), patch.object(room, "GATEWAY", "http://127.0.0.1:1/"), \
                    patch.object(room, "load_hhh_key", return_value=""), \
                    patch.object(research, "download", fixture_doc):
                lab = room.Lab()
                modes = set()

                def train(exe, env, stop, instruction, material):
                    modes.add(env["RUNTIME_HARNESS"])
                    return lesson(exe, env, stop, instruction, material)

                def meeting():
                    lab.speak({"text": "测试两名员工分开处理", "recipients": lab.leaders()})
                    until = time.monotonic() + 40
                    while time.monotonic() < until:
                        state = lab.snapshot()
                        ids = state["rounds"][-1]["jobs"]
                        jobs = {j["id"]: j for j in state["jobs"]}
                        if state["can_release"]:
                            return {emp: jobs[j]["progress"] for emp, j in ids.items()}
                        if any(jobs[j]["state"] == "failed" for j in ids.values()):
                            break
                        time.sleep(.2)
                    self.fail(str(state["jobs"]))

                try:
                    lab.command("/company", dict(company_id="mixed", harness="codex", departments="工程部"))
                    answer = training.model_turn(lab.server_exe, dict(lab.onboarding.env, RUNTIME_MODEL_URL=""),
                                                 threading.Event(), "测试培训", {"sample": "local"})
                    self.assertEqual(answer["answer"]["progress"], "Codex fixture")
                    self.assertEqual((answer["input_tokens"], answer["output_tokens"]), (12, 3))
                    lab.command("/employee-harness", dict(candidate=lab.staffing[1]["id"], harness="dsh"))
                    with patch.object(training, "model_turn", train):
                        with room.LOCK:
                            lab.command("/recruit", {})
                        wait_leaders(lab, timeout=75)
                    self.assertEqual(modes, {"codex", "dsh"})
                    lead, other = lab.leaders()
                    self.assertEqual(meeting(), {lead:"Codex fixture", other:"DSH fixture"})
                    lab.command("/employee-harness", dict(employee=other, harness="codex"))
                    lab.command("/employee-harness", dict(employee=lead, harness="dsh"))
                    self.assertEqual(meeting(), {lead:"DSH fixture", other:"Codex fixture"})
                    self.assertTrue(server.calls)
                    self.assertTrue(all(not r.get("tools") for r in server.calls))
                    lab.close()
                    state = lab.command("/open-company", dict(company_id="mixed", harness="dsh"))
                    self.assertEqual(state["harness_bindings"][other], "codex")
                    lab.command("/employee-harness", dict(employee=lead, harness=""))
                    self.assertEqual(meeting(), {lead:"DSH fixture", other:"Codex fixture"})
                    with self.assertRaises(ValueError):
                        lab.command("/employee-harness", dict(employee=lead, harness="fake"))
                finally:
                    lab.close()
