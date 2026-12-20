"""First-meeting research with a disposable company, PostgreSQL and a loopback model."""
import json
import os
import sys
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from apps.lab import room
from lab_setup import prepare_company


class OpeningResearchTest(unittest.TestCase):
    def test_reader_handles_a_public_query_and_revisits_it_after_restart(self):
        tmp = tempfile.TemporaryDirectory(prefix="research-restart-")
        self.addCleanup(tmp.cleanup)
        folder = Path(tmp.name)
        # Use the real stdin reader in a child process. Only its search provider
        # is replaced, so no external connection or credential is needed.
        reader = folder / "premeeting_reader.py"
        reader.write_bytes((room.HERE / reader.name).read_bytes())
        (folder / "research.py").write_text('''
import os
DEFAULT_SEARCH = 'offline'
class ResearchError(Exception): pass
def public_url(url): return url
def search(query, endpoint):
    assert "DATABASE_URL" not in os.environ and "RUNTIME_MODEL_KEY" not in os.environ
    assert query == "night lighting"
    return [{"title":"private-result","url":"https://example.org/lighting"}]
''', encoding="utf-8")
        errors, turns = [], []

        def decide(messages):
            ctx = json.loads(messages[1]["content"])
            data = json.loads(ctx["assignment"])["research"]
            turns.append(data)
            self.assertTrue(data["web"])
            if len(turns) == 1:
                return dict(action="research", progress="private-start",
                            request={"kind":"search","query":"night lighting"})
            if len(turns) == 2:
                self.assertEqual(data["reading"]["results"][0]["title"], "private-result")
                return dict(action="pause", progress="private-paused")
            if len(turns) == 3:
                self.assertEqual(data["note"], "private-paused")
                self.assertEqual(data["sources"], [1])
                return dict(action="revisit", step=1, progress="private-check")
            self.assertEqual(len(turns), 4)
            self.assertEqual(data["reading"], turns[1]["reading"])
            return dict(action="done", progress="private-finish")

        class Gateway(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                try:
                    reply = decide(json.loads(self.rfile.read(int(self.headers["Content-Length"])))["messages"])
                except Exception as exc:
                    errors.append(exc)
                    self.send_error(500)
                    return
                raw = json.dumps({"choices": [{"finish_reason": "stop",
                                              "message": {"content": json.dumps(reply)}}]}).encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        gateway = ThreadingHTTPServer(("127.0.0.1", 0), Gateway)
        threading.Thread(target=gateway.serve_forever, daemon=True).start()
        self.addCleanup(gateway.server_close)
        self.addCleanup(gateway.shutdown)
        runtime = room.Lab._build_runtime_env

        def configured(lab, *args, **kwargs):
            return dict(runtime(lab, *args, **kwargs), AI_COMPANY_RESEARCH_READER=str(reader))

        def wait(lab, status):
            until = time.monotonic() + 40
            while time.monotonic() < until:
                if errors:
                    raise errors[0]
                snap = lab.snapshot()
                self.assertNotIn("private-", json.dumps(snap))
                if snap["research"] and snap["research"][0]["state"] == status:
                    return snap["research"][0]
                time.sleep(.2)
            self.fail(str((status, snap["research"], turns)))

        with patch.dict(os.environ, AI_COMPANY_PROJECTS_ROOT=str(folder / "projects"), LAB_HARNESS="off"), \
                patch.object(room, "GATEWAY", f"http://127.0.0.1:{gateway.server_port}/"), \
                patch.object(room, "load_hhh_key", return_value=""), \
                patch.object(room.Lab, "_build_runtime_env", configured):
            lab = room.Lab()
            self.addCleanup(lab.close)
            prepare_company(lab, "美术部")
            lab.command("/research", dict(text="设计夜景", recipients=[lab.director], web=True))
            saved = wait(lab, "waiting")
            company = lab.company_id
            lab.close()
            restored = room.Lab()
            self.addCleanup(restored.close)
            restored.open_company(company)
            self.assertEqual(wait(restored, "waiting"), saved)
            restored.command("/research-control", dict(id=saved["id"], step=saved["steps"], action="resume"))
            wait(restored, "done")
            self.assertEqual(len(turns), 4)

    def test_private_research_can_pause_and_outlive_the_first_meeting(self):
        art, script, lead = "美术部负责人", "策划部负责人", "项目负责人"
        topic = "雨夜路灯如何表现孤独感"
        delay = "还需要核实雨夜街景样例"
        drafts = {art: "画面笔记-A9", script: "叙事笔记-S7", lead: "方向笔记-L5"}
        ready = {name: text + "已核对" for name, text in drafts.items()}
        public = {art: "我建议先看整条街的照明效果。", script: "人物的动作需要能被看懂。",
                  lead: "已听取各部门意见，先确认人物动作与街景表达是否一致，仍需核实雨夜的路面效果。"}
        research = {name: [] for name in drafts}
        speeches, errors = [], []
        parallel = threading.Event()
        finish_summary = threading.Event()
        lock = threading.Lock()

        def decide(messages):
            ctx = json.loads(messages[1]["content"])
            actor, assignment = ctx["employee"], json.loads(ctx["assignment"])
            for other, text in drafts.items():
                if other != actor:
                    self.assertNotIn(text, json.dumps(ctx, ensure_ascii=False))
            if ctx["purpose"] == "meeting":
                speeches.append((actor, assignment))
                if actor == lead:
                    self.assertTrue(finish_summary.wait(30), "summary was not released")
                return dict(action="done", progress=public[actor])

            self.assertEqual(ctx["purpose"], "agenda")
            self.assertEqual(assignment["source"], "research")
            self.assertEqual(assignment["title"], topic)
            info = assignment["research"]
            self.assertFalse(info["web"])
            with lock:
                research[actor].append(assignment)
                turn = len(research[actor])
                if sum(bool(turns) for turns in research.values()) >= 2:
                    parallel.set()
            # Holding the first response tests actual overlap, not merely queue creation.
            self.assertTrue(parallel.wait(20), "research was serialized")
            if turn == 1:
                if actor == art:
                    return dict(action="pause", progress=drafts[actor])
                if actor == script:
                    return dict(action="request_delay", progress=drafts[actor], reason=delay)
                return dict(action="recall", query="雨夜照明", progress=drafts[actor])
            self.assertEqual(turn, 2)
            self.assertEqual(info["note"], drafts[actor])
            if actor == lead:
                self.assertIsNotNone(info["reading"])
            if actor == script:
                self.assertTrue(finish_summary.is_set(), "delay ended before the chair's summary")
                self.assertEqual(info["meeting_summary"], public[lead])
            return dict(action="done", progress=ready[actor])

        class Gateway(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                try:
                    answer = decide(json.loads(self.rfile.read(int(self.headers["Content-Length"])))["messages"])
                except Exception as exc:
                    errors.append(exc)
                    self.send_error(500)
                    return
                raw = json.dumps({"choices": [{"finish_reason": "stop",
                                              "message": {"content": json.dumps(answer)}}]}).encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        gateway = ThreadingHTTPServer(("127.0.0.1", 0), Gateway)
        threading.Thread(target=gateway.serve_forever, daemon=True).start()
        self.addCleanup(gateway.server_close)
        self.addCleanup(gateway.shutdown)
        tmp = tempfile.TemporaryDirectory(prefix="opening-research-")
        self.addCleanup(tmp.cleanup)
        with patch.dict(os.environ, AI_COMPANY_PROJECTS_ROOT=tmp.name, RUNTIME_CONCURRENCY="3",
                        LAB_HARNESS="off", LAB_DSH_DESKTOP="0"), \
                patch.object(room, "GATEWAY", f"http://127.0.0.1:{gateway.server_port}/"), \
                patch.object(room, "load_hhh_key", return_value=""):
            lab = room.Lab()
            self.addCleanup(lab.close)
            self.addCleanup(finish_summary.set)
            self.addCleanup(parallel.set)
            prepare_company(lab, "美术部，策划部")
            first, second = (i for i in lab.leaders() if i != lab.director)

            def wait_for(predicate):
                until = time.monotonic() + 45
                while time.monotonic() < until:
                    if errors:
                        raise errors[0]
                    state = lab.snapshot()
                    for text in drafts.values():
                        self.assertNotIn(text, json.dumps(state, ensure_ascii=False))
                    rows = {r["actor"]: r for r in state["research"]}
                    if predicate(rows, state):
                        return rows, state
                    time.sleep(.2)
                self.fail(f"timed out: {rows}, jobs={state['jobs']}")

            brief = lab.upload(room.materials.prepare("说明.txt", b"rainy street", lab.projects_root()))
            lab.command("/research", dict(text=topic, recipients=[first, second],
                                          materials=[brief["id"]], web=False))
            rows, state = wait_for(lambda r, s: len(r) == 3 and r[first]["state"] == "waiting"
                                   and r[second]["state"] == "waiting" and r[lab.director]["state"] == "done")
            self.assertEqual(rows[second]["delay"], delay)
            self.assertFalse(rows[first]["delay"])
            self.assertFalse(state["tasks"] or state["rounds"] or state["consultations"])
            self.assertEqual([m["employee"] for m in state["team"]["members"]], [lab.director])
            for turns in research.values():
                self.assertEqual(turns[0]["materials"][0]["excerpt"], "rainy street")

            lab.command("/research-control", dict(id=rows[first]["id"], step=rows[first]["steps"],
                                                  action="resume"))
            wait_for(lambda r, s: r[first]["state"] == "done")
            lab.speak(dict(text=topic, recipients=[first, second]))
            rows, state = wait_for(lambda r, s: len(speeches) == 3)
            self.assertEqual(rows[second]["state"], "waiting")
            self.assertFalse(state["can_release"])
            self.assertEqual([name for name, _ in speeches], [art, script, lead])
            self.assertEqual([a["private_preparation"]["note"] for _, a in speeches],
                             [ready[art], drafts[script], ready[lead]])
            self.assertEqual([p["speech"] for p in speeches[-1][1]["speeches"]],
                             [public[art], public[script]])
            finish_summary.set()
            rows, state = wait_for(lambda r, s: s["can_release"] and r[second]["state"] == "done")
            self.assertEqual([len(turns) for turns in research.values()], [2, 2, 2])
            self.assertFalse(state["tasks"] or state["consultations"])
            lab.command("/archive", {})
            self.assertFalse(lab.snapshot().get("research"))


if __name__ == "__main__":
    unittest.main()
