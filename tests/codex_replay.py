"""Offline Codex app-server replay using a disposable home and loopback Responses API."""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Replay(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        self.send_error(404)

    def next_item(self, request, seq):
        def answer(text):
            return dict(type="message", id=f"msg_{seq}", phase="final_answer", role="assistant",
                        content=[dict(type="output_text", text=text)])

        def tool(name, **args):
            assert name in names, names
            return dict(type="function_call", id=f"fc_{seq}", call_id=f"call_{seq}",
                        name=name, arguments=json.dumps(args))

        body = json.dumps(request, ensure_ascii=False)
        names = {t["name"] for t in request.get("tools", [])}
        if "private_marker" not in body:
            assert not names and "inspect_marker" in body, names
            for private in ("fixture_exec", "fixture_review", "progress_marker", "roster_marker",
                            "a.jpg", "observation_"):
                assert private not in body, private
            assert body.count("data:image/jpeg;base64,") == 1
            self.server.observations += 1
            return answer(f"observation_{self.server.observations}")

        calls = [item for item in request["input"] if item["type"] == "function_call_output"]
        step = len(calls)
        last = str(calls[-1]["output"]) if calls else ""
        if "fixture_exec" in body:
            if step == 0:
                return tool("read_context", section="progress")
            if step == 1:
                assert "progress_marker" in last and "private_marker" not in last and "roster_marker" not in last, last
                return tool("coordination")
            if step == 2:
                assert "roster_marker" in last, last
                return tool("shell", command="printf x >> runs && printf 'head-middle-tail'", limit=8)
            if step == 3:
                assert "middle" not in last and "head" in last and "tail" in last, last
                handle = re.search(r"[0-9a-f-]{36}", last)[0]
                return tool("result", result_id=handle, offset=5, limit=6)
            if step == 4:
                assert "middle" in last, last
                return tool("read_image", path="a.jpg", question="inspect_marker")
            if step in (5, 6):
                assert "observation_1" in last and "base64" not in last, last
                assert ('"reused":true' in last.replace(" ", "")) == (step == 6), last
                return tool("read_image", path="a.jpg", question="inspect_marker", refresh=step == 6)
            assert step == 7 and "observation_2" in last, last
        else:
            assert "fixture_review" in body
            assert not names.intersection({"result", "shell", "write", "edit", "coordination"}), names
            if step == 0:
                return tool("read_image", path="a.jpg", question="inspect_marker")
            if step == 1:
                assert "observation_3" in last and "base64" not in last, last
                return tool("read_image", paths=["a.jpg", "b.jpg"])
            assert step == 2 and last.count("data:image/jpeg;base64,") == 1, last
            assert "[1,1]" in last.replace(" ", ""), last
        return answer('{"replay_ok":true}')

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests += 1
        seq = self.server.requests
        item = self.next_item(request, seq)
        usage = dict(input_tokens=120, output_tokens=20, total_tokens=140,
                     input_tokens_details=dict(cached_tokens=100))
        events = [
            dict(type="response.created", response={"id": f"resp_{seq}"}),
            dict(type="response.output_item.done", item=item),
            dict(type="response.completed", response=dict(id=f"resp_{seq}", status="completed", usage=usage)),
        ]
        data = "".join("event: " + e["type"] + "\ndata: " + json.dumps(e) + "\n\n" for e in events).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def main():
    for executable in ("codex", "docker", "cargo"):
        if not shutil.which(executable):
            raise SystemExit(f"Missing {executable} in PATH")
    if not os.environ.get("AI_COMPANY_EXEC_IMAGE"):
        raise SystemExit("Set AI_COMPANY_EXEC_IMAGE to a local image's full sha256 ID")
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Replay) as server:
        server.requests = server.observations = 0
        threading.Thread(target=server.serve_forever, daemon=True).start()
        home = Path(tmp) / "codex"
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
        env = dict(os.environ, RUNTIME_CODEX_HOME=str(home), RUNTIME_CODEX_MODEL="offline-test-model",
                   RUNTIME_CODEX_EXE=shutil.which("codex"), RUNTIME_WORKSPACE_ROOT=str(Path(tmp) / "workspace"),
                   AI_COMPANY_DOCKER_CLI=shutil.which("docker"), AI_COMPANY_EXECUTION_EPOCH="offline_codex_test",
                   TEST_CODEX_PORT=str(server.server_port), NO_PROXY="127.0.0.1,localhost",
                   HTTP_PROXY="http://127.0.0.1:1", HTTPS_PROXY="http://127.0.0.1:1", ALL_PROXY="http://127.0.0.1:1")
        env.pop("RUNTIME_CODEX_REASONING_EFFORT", None)
        try:
            subprocess.run(["cargo", "run", "--offline", "--locked", "-q", "-p", "ai-company-harness",
                            "--example", "codex_replay"], env=env, check=True, timeout=180)
            assert server.observations == 3
        finally:
            server.shutdown()


if __name__ == "__main__":
    main()
