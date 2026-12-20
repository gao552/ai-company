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
from contextlib import closing
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from unittest.mock import patch
from uuid import uuid4

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from apps.lab import room
from lab_setup import fixture_doc, lesson, research, wait_leaders
import training


# Either backend can be assigned to the chair after a binding change.
DSH_SPEECH = "DSH fixture。两位员工独立核对需求，汇总时逐项标记共识与尚待确认的交接事项。"
CODEX_SPEECH = "Codex fixture。两位员工分别提交意见，按议题汇总共识并列出需要复核的分歧。"


ACP = """
import {createInterface} from 'node:readline';
export async function runCli() {
  const send = body => console.log(JSON.stringify({jsonrpc:"2.0", ...body}));
  for await (const line of createInterface({input:process.stdin})) {
    const {method,id,params}=JSON.parse(line);
    if(method==='session/prompt'){
      const text=JSON.stringify({action:"done",progress:%s});
      send({method:"session/update",params:{sessionId:params.sessionId,update:{sessionUpdate:"agent_message_chunk",content:{text}}}});
    }
    send({id,result:{sessionId:"fixture",stopReason:"end_turn"}});
  }
}
""" % json.dumps(DSH_SPEECH)


class LocalResponses(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        self.send_error(404)

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.calls.append(request)
        tokens = getattr(self.server, "input_tokens", 12)
        answer = json.dumps({"action": "done", "progress": self.server.reply})
        events = [
            dict(type="response.created", response={"id": "resp_local"}),
            dict(type="response.output_item.done", item=dict(
                type="message", id="msg_local", phase="final_answer", role="assistant",
                content=[dict(type="output_text", text=answer)])),
            dict(type="response.completed", response=dict(
                id="resp_local", status="completed",
                usage=dict(input_tokens=tokens, output_tokens=3, total_tokens=tokens+3))),
        ]
        data = "".join("event: " + e["type"] + "\ndata: " + json.dumps(e) + "\n\n" for e in events).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


class CodexLabTest(unittest.TestCase):
    def test_reuse_is_optional_bounded_and_stops_on_cold_followups(self):
        with closing(training.StudyWindow(str(uuid4()))) as window:
            empty = dict(remaining=6, last=None)
            self.assertTrue(window.eligible(empty))
            for field in ("text", "links", "result", "results", "matches"):
                self.assertFalse(window.eligible(dict(remaining=6, last={field: "body"})))
            self.assertFalse(window.eligible(dict(empty, _jpeg="image")))
            self.assertFalse(window.eligible(dict(empty, _fresh=True)))
            self.assertFalse(window.eligible({"readings": []}))
            metered = dict(input_tokens=1100, output_tokens=20,
                           usage_summary=dict(cache_reported=1, cache_read_tokens=0))
            for reply in (dict(metered, input_tokens=981), dict(metered, output_tokens=513),
                          dict(metered, usage_summary={})):
                with patch.object(window, "close") as close:
                    window.observe(reply, False)
                    close.assert_called_once()
            window.observe(metered, True)
            self.assertTrue(window.eligible(empty))
            window.observe(dict(metered, usage_summary={"cache_read_tokens": 990}), True)
            self.assertEqual(window.misses, 0)
            window.observe(metered, True)
            window.observe(metered, True)
            self.assertFalse(window.eligible(empty))

    def test_codex_does_not_require_gateway(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(room, "load_hhh_key", side_effect=AssertionError):
            lab = room.Lab()
            lab.harness, lab.dsh_available = "codex", False
            env = lab._build_runtime_env(Path(tmp), "1", "2", "test", False)
            self.assertEqual(env["RUNTIME_HARNESS"], "codex")
            self.assertEqual(env["RUNTIME_MODEL_URL"], "")
            self.assertEqual(env["RUNTIME_MODEL_KEY"], "")

    def test_mixed_employees(self):
        self._mixed_employees()

    @unittest.skipUnless(os.environ.get("AI_COMPANY_TEST_ISOLATED_IMAGE"), "Requires a pinned local employee image")
    def test_isolated_mixed_employees(self):
        self._mixed_employees(os.environ["AI_COMPANY_TEST_ISOLATED_IMAGE"])

    def _mixed_employees(self, image=None):
        codex = room.codex_executable()
        node = shutil.which("node")
        if not codex or not node:
            self.skipTest("Local Codex CLI and Node required for the protocol smoke test")
        server = ThreadingHTTPServer(("127.0.0.1", 0), LocalResponses)
        server.calls = []
        server.reply = "Codex fixture"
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

                def train(exe, env, stop, instruction, material, **options):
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
                    if image:
                        company = lab.company_dir
                        lab.close()
                        room.save_json(company / "state" / "execution_isolation.json",
                                       dict(version=1, epoch="mixed-test", image=image))
                        state = lab.command("/open-company", dict(company_id="mixed", harness="codex"))
                        self.assertTrue(state["isolated"])
                        self.assertEqual(lab.onboarding.env["AI_COMPANY_EXECUTION_EPOCH"], "mixed-test")
                        self.assertEqual(lab.onboarding.env["RUNTIME_SANDBOX_IMAGE"], image)
                        self.assertNotIn("CODEX_HOME", lab.onboarding.env)
                    answer = training.model_turn(lab.server_exe, dict(lab.onboarding.env, RUNTIME_MODEL_URL=""),
                                                 threading.Event(), "测试培训", {"sample": "local"})
                    self.assertEqual(answer["answer"]["progress"], "Codex fixture")
                    self.assertEqual((answer["input_tokens"], answer["output_tokens"]), (12, 3))
                    self._check_study_windows(lab, server)
                    lab.command("/employee-harness", dict(candidate=lab.staffing[1]["id"], harness="dsh"))
                    with patch.object(training, "model_turn", train):
                        with room.LOCK:
                            lab.command("/recruit", {})
                        wait_leaders(lab, timeout=75)
                    self.assertEqual(modes, {"codex", "dsh"})
                    lead, other = lab.leaders()
                    server.reply = CODEX_SPEECH
                    self.assertEqual(meeting(), {lead:CODEX_SPEECH, other:DSH_SPEECH})
                    lab.command("/employee-harness", dict(employee=other, harness="codex"))
                    lab.command("/employee-harness", dict(employee=lead, harness="dsh"))
                    self.assertEqual(meeting(), {lead:DSH_SPEECH, other:CODEX_SPEECH})
                    self.assertTrue(server.calls)
                    self.assertTrue(all(not r.get("tools") for r in server.calls))
                    lab.close()
                    state = lab.command("/open-company", dict(company_id="mixed", harness="dsh"))
                    self.assertEqual(state["harness_bindings"][other], "codex")
                    if image:
                        self.assertTrue(state["isolated"])
                        for name, backend in (("preflight.json", "dsh"), ("preflight-codex.json", "codex")):
                            proof = room.read_json(lab.folder / name)
                            self.assertEqual(proof["backend"], backend)
                            self.assertEqual(proof["image"], image)
                            self.assertFalse(proof["native_tools"])
                            self.assertEqual(proof["network"], "none")
                            self.assertEqual(proof["execution"], "disposable-container")
                    lab.command("/employee-harness", dict(employee=lead, harness=""))
                    self.assertEqual(meeting(), {lead:DSH_SPEECH, other:CODEX_SPEECH})
                    with self.assertRaises(ValueError):
                        lab.command("/employee-harness", dict(employee=lead, harness="fake"))
                finally:
                    lab.close()

    def _check_study_windows(self, lab, server):
        start = len(server.calls)
        server.input_tokens = 1280
        env = dict(lab.onboarding.env, RUNTIME_HARNESS="codex", RUNTIME_MODEL_URL="")
        with closing(training.StudyWindow(str(uuid4()))) as window:
            for i in range(4):
                material = dict(role={"title":"role_marker"}, tools={}, remaining=5-i,
                                last={"value":f"state_marker_{i}"}, _fresh=i == 3)
                reply = training.model_turn(lab.server_exe, env, threading.Event(), "学习",
                                            material, window=window)
                self.assertEqual((reply["input_tokens"], reply["output_tokens"]), (1280, 3))
                self.assertEqual(reply["usage_summary"]["events"], 1)
        calls = server.calls[start:]
        server.input_tokens = 12
        self.assertEqual(len(calls), 4)
        keys = [r["prompt_cache_key"] for r in calls]
        self.assertEqual(keys[0], keys[1])
        self.assertEqual(len(set(keys)), 3)
        self.assertTrue(all(not c.get("tools") for c in calls))
        second = json.dumps(calls[1]["input"])
        self.assertEqual(second.count("role_marker"), 1)
        self.assertIn("state_marker_1", second)
        for i in (2, 3):
            new = json.dumps(calls[i]["input"])
            self.assertNotIn(f"state_marker_{i-1}", new)
            self.assertNotIn("_fresh", new)
            self.assertIn(f"state_marker_{i}", new)
