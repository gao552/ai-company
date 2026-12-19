"""Verify the lab meeting flow with real PostgreSQL and a loopback model stub."""
import io
import json
from urllib.parse import quote
from urllib.request import Request
from PIL import Image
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
    def test_consult_first_then_invite_only_relevant_staff(self):
        calls = []

        class Gateway(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                messages = json.loads(self.rfile.read(int(self.headers["Content-Length"])))["messages"]
                ctx = json.loads(messages[1]["content"])
                assignment = json.loads(ctx["assignment"])
                calls.append((ctx["employee"], assignment, len(messages)))
                if ctx["purpose"] == "agenda":
                    answer = {"action": "done", "progress": "研究回复·" + ctx["employee"]}
                elif assignment["topic"] == "先定方向" and not assignment["summarize"]:
                    answer = {"action": "follow_up", "progress": "会后继续看"}
                else:
                    answer = {"action": "done", "progress": "听取意见"}
                raw = json.dumps({"choices": [{"message": {"content": json.dumps(answer)},
                                              "finish_reason": "stop"}]}).encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        gateway = ThreadingHTTPServer(("127.0.0.1", 0), Gateway)
        threading.Thread(target=gateway.serve_forever, daemon=True).start()
        self.addCleanup(gateway.server_close)
        self.addCleanup(gateway.shutdown)
        lab = room.Lab()
        self.addCleanup(lab.close)

        def wait_for(predicate):
            until = time.monotonic() + 35
            while time.monotonic() < until:
                state = lab.snapshot()
                if predicate(state):
                    return state
                time.sleep(.2)
            self.fail(str((calls, state["jobs"], state["consultations"])))

        with patch.object(room, "GATEWAY", f"http://127.0.0.1:{gateway.server_port}/"), \
                patch.object(room, "load_hhh_key", return_value=""):
            prepare_company(lab, "市场部，产品部，行政部")
            first, second, other = [i for i in lab.leaders() if i != lab.director]
            buf = io.BytesIO()
            Image.new("RGB", (10, 12), "red").save(buf, "PNG")
            pic = lab.upload(room.materials.prepare("样品.png", buf.getvalue(), lab.projects_root()))
            with self.assertRaisesRegex(ValueError, "同部门"):
                lab.command("/new-project", dict(project_lead=second, team_members=[first]))
            self.assertEqual(lab.phase, "company")
            initial = lab.command("/new-project", dict(project_lead=second))
            self.assertEqual(initial["director"], second)
            self.assertNotEqual(lab.director, second)
            folders = initial["team"]["workspaces"]
            self.assertEqual(len(folders), 4)
            self.assertEqual(len({f["path"] for f in folders}), 4)
            for folder in folders:
                path = Path(folder["path"])
                self.assertTrue(path.is_dir())
                self.assertEqual(path.parent, lab.project_dir / "repo")
                self.assertFalse((path / ".git").exists())
            self.assertFalse((lab.project_dir / "repo" / ".git").exists())
            self.assertEqual([m["employee"] for m in initial["team"]["members"]], [second])
            for action in ("assign", "invite"):
                with self.assertRaisesRegex(ValueError, "同部门"):
                    lab.command("/project-member", dict(action=action, employee=other, support_minutes=15))
            config = dict(project=lab.source, action="configure", paused=True, expected=0,
                          slots=1, idle_minutes=15, token_limit=None)
            with room.LOCK:
                self.assertTrue(lab.command("/operations", config.copy())["operations"]["paused"])
            lab.command("/consult", dict(text="了解样品", recipients=[first, second], materials=[pic["id"]]))
            self.assertTrue(lab.monitoring()["paused"])
            self.assertFalse(calls)
            with room.LOCK:
                lab.command("/operations", dict(config, expected=1, paused=False))
            state = wait_for(lambda s: len(s["consultations"]) == 2 and all(
                v["response"] for v in s["consultations"]))
            self.assertFalse(state["rounds"] or state["tasks"] or state["can_release"])
            self.assertEqual({c[0] for c in calls}, {"市场部负责人", "产品部负责人"})
            self.assertTrue(all(c[1]["source"] == "consultation" and c[2] == 3 for c in calls))
            lab.speak(dict(text="先定方向", recipients=[first], materials=[pic["id"]]))
            state = wait_for(lambda s: s["can_release"] and len(s["consultations"]) == 3
                             and all(v["response"] for v in s["consultations"]))
            self.assertEqual(list(state["rounds"][0]["jobs"]), [first, second])
            self.assertIn("会后继续看", state["consultations"][-1]["topic"])
            self.assertTrue(all(n == 3 for _, _, n in calls))
            summary=next(a for who,a,_ in calls if a.get("summarize"))
            self.assertNotIn("研究回复·市场部负责人",summary["prior"])
            self.assertIn("研究回复·产品部负责人",summary["prior"])
            lab.speak(dict(text="补充问题", recipients=[other]))
            state = wait_for(lambda s: s["can_release"])
            self.assertEqual(calls[-2][0], "行政部负责人")
            self.assertEqual(calls[-2][1]["prior"], "")
            self.assertEqual(calls[-2][2], 2)
            self.assertFalse(state["tasks"])
            lab.command("/archive", {})
            self.assertFalse(lab.snapshot()["consultations"] or lab.materials)

    def test_members_before_summary(self):
        calls, images = [], []
        allow_summary = threading.Event()

        class Gateway(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                messages = json.loads(self.rfile.read(int(self.headers["Content-Length"])))["messages"]
                ctx = json.loads(messages[1]["content"])
                assignment = json.loads(ctx["assignment"])
                images.append(messages[2:])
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
            console = ThreadingHTTPServer(("127.0.0.1", 0), room.Handler)
            console.address = f"127.0.0.1:{console.server_port}"
            origin = "http://" + console.address
            self.addCleanup(console.server_close)
            self.addCleanup(console.shutdown)
            threading.Thread(target=console.serve_forever, daemon=True).start()

            def send(path, raw, name=""):
                req = Request(origin + path, raw, headers={
                    "X-Room": room.SESSION, "Origin": origin, "X-Material-Name": quote(name)})
                with room.HTTP.open(req, timeout=10) as r:
                    return r.read()

            buf = io.BytesIO()
            Image.new("RGB", (12, 9), "blue").save(buf, "PNG")
            with patch.object(room, "lab", lab):
                pic = json.loads(send("/material", buf.getvalue(), "配色.png"))
                notes = json.loads(send("/material", "会议节选".encode(), "说明.txt"))
                with self.assertRaises(ValueError):
                    lab.speak({"text": "讨论风险", "materials": [pic["id"], pic["id"]]})
                self.assertEqual(lab.phase, "company")
                lab.speak({"text": "讨论风险", "materials": [notes["id"], pic["id"]]})
                self.assertEqual(send("/material-file", json.dumps({"id": pic["id"]}).encode()), buf.getvalue())
                preview = json.loads(send("/material-preview", json.dumps({"id": pic["id"]}).encode()))
                self.assertTrue(preview["previews"][0]["jpeg"].startswith("/9j/"))
                self.assertNotIn("jpeg", json.dumps(lab.snapshot()["rounds"]))
        wait_for(lambda: len(calls) == 3)
        self.assertEqual([c[0] for c in calls], ["算法部负责人", "美术部负责人", "项目负责人"])
        self.assertEqual([c[1]["summarize"] for c in calls], [False, False, True])
        for index, (person, a, _) in enumerate(calls):
            self.assertEqual(a["training"]["concepts"], "协作与验收·" + person)
            self.assertEqual(a["materials"][0]["excerpt"], "会议节选")
            self.assertEqual(a["materials"][1]["previews"], [{"image": 1, "label": "图片"}])
            url = images[index][0]["content"][1]["image_url"]["url"]
            self.assertTrue(url.startswith("data:image/jpeg;base64,/9j/"))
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
        self.assertEqual(images[3:], [[], []])
        self.assertNotIn("materials", calls[3][1])
        self.assertNotIn("会议节选", json.dumps(calls[3][1], ensure_ascii=False))
        self.assertEqual(lab.snapshot()["tasks"], [])


if __name__ == "__main__":
    unittest.main()
