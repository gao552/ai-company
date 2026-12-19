"""Verify the lab meeting flow with real PostgreSQL and a loopback model stub."""
import json
import sys
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from apps.lab import room
from lab_setup import prepare_company


class OpeningTest(unittest.TestCase):
    def test_members_before_summary(self):
        calls = []
        allow_summary = threading.Event()

        class Gateway(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                messages = json.loads(self.rfile.read(int(self.headers["Content-Length"])))["messages"]
                ctx = json.loads(messages[1]["content"])
                assignment = json.loads(ctx["assignment"])
                calls.append((ctx["employee"], assignment, messages[0]["content"]))
                if assignment["summarize"]:
                    allow_summary.wait(15)
                result = json.dumps({"action": "done", "progress": ctx["employee"] + "发言"})
                data = json.dumps({"choices": [{"message": {"content": result}, "finish_reason": "stop"}]}).encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        gateway = ThreadingHTTPServer(("127.0.0.1", 0), Gateway)
        threading.Thread(target=gateway.serve_forever, daemon=True).start()
        self.addCleanup(gateway.server_close)
        self.addCleanup(gateway.shutdown)
        lab = room.Lab()
        self.addCleanup(lab.close)
        self.addCleanup(allow_summary.set)

        def wait_for(predicate):
            until = time.monotonic() + 25
            while time.monotonic() < until:
                if predicate():
                    return
                time.sleep(.2)
            self.fail(str([name for name, _, _ in calls]))

        with patch.object(room, "GATEWAY", f"http://127.0.0.1:{gateway.server_port}/"), \
                patch.object(room, "load_hhh_key", return_value=""):
            prepare_company(lab, "算法部，美术部")
            lab.speak({"text": "讨论风险", "departments": "算法部，美术部", "harness": "off"})
        wait_for(lambda: len(calls) == 3)
        self.assertEqual([c[0] for c in calls], ["算法部负责人", "美术部负责人", "项目负责人"])
        self.assertEqual([c[1]["summarize"] for c in calls], [False, False, True])
        self.assertIn("独立发表看法", calls[1][2])
        self.assertIn("最后发言", calls[2][2])
        self.assertEqual([x["speech"] for x in calls[2][1]["speeches"]], ["算法部负责人发言", "美术部负责人发言"])
        with self.assertRaisesRegex(ValueError, "总结"):
            lab.release({})
        allow_summary.set()
        wait_for(lambda: lab.snapshot()["can_release"])
        member = next(iter(lab.rounds[0]["jobs"]))
        lab.speak({"speaker": member, "text": "补充意见"})
        wait_for(lambda: lab.snapshot()["can_release"])
        self.assertEqual([c[0] for c in calls[3:]], ["算法部负责人", "项目负责人"])
        self.assertIn("项目负责人发言", calls[4][1]["prior"])
        self.assertEqual(lab.snapshot()["tasks"], [])


if __name__ == "__main__":
    unittest.main()
