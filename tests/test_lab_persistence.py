"""Verify persistent project storage, rebuildable cache pruning, and full Lab restart/reconnect."""
import json
import os
import shutil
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


class LabPersistenceTest(unittest.TestCase):
    def test_full_access_is_a_local_workspace_preference(self):
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ):
            for key in ("RUNTIME_DSH_PERMISSION_MODE", "AI_COMPANY_PROJECTS_ROOT", "LAB_HARNESS"):
                os.environ.pop(key, None)
            root = Path(tmp).resolve()
            path = root / "local.json"
            path.write_text(json.dumps({
                "AI_COMPANY_PROJECTS_ROOT": str(root),
                "LAB_HARNESS": "dsh", "RUNTIME_DSH_PERMISSION_MODE": "danger-full-access",
                "LAB_CHROME_GOOGLE_LOGIN": "1",
            }), encoding="utf-8")
            os.environ["AI_COMPANY_PROJECTS_ROOT"] = str(root / "elsewhere")
            room.load_lab_settings(path)
            self.assertEqual(room.Lab().permission_mode, "workspace-write")
            del os.environ["AI_COMPANY_PROJECTS_ROOT"]
            room.load_lab_settings(path)
            lab = room.Lab()
            self.assertEqual(lab.snapshot()["permission_mode"], "danger-full-access")
            project = root / "project"
            env = lab._build_runtime_env(project, "12", "34", "test", True)
            self.assertEqual(env["RUNTIME_DSH_PERMISSION_MODE"], "danger-full-access")
            self.assertEqual(Path(env["RUNTIME_DSH_WORKSPACE_ROOT"]), project / "worktrees")
            self.assertEqual(Path(env["TEMP"]), project / "cache" / "tmp")
            self.assertTrue((Path(env["AI_COMPANY_TOOLS_ROOT"]) / "bin").is_dir())
            self.assertEqual(env["LAB_CHROME_GOOGLE_LOGIN"], "1")

    def test_restart_reconnect_and_cache_cleanup_preserve_project_state(self):
        projects_tmp = Path(tempfile.mkdtemp(prefix="ai-company-persist-test-"))
        self.addCleanup(lambda: shutil.rmtree(projects_tmp, ignore_errors=True))

        class Gateway(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                ctx = json.loads(body["messages"][1]["content"])
                purpose = ctx.get("purpose", "meeting")
                if "candidates" in ctx:
                    result = json.dumps({"hints": []})
                elif purpose == "agenda":
                    assignment = json.loads(ctx["assignment"])
                    profile = ctx["coordination"]["my_profile"]
                    assert profile["initiative"]["description"] == "独立安排工作"
                    if assignment["source"] == "initiative":
                        assert "idle" in body["messages"][0]["content"]
                        result = json.dumps({"action": "idle"})
                    else:
                        assert assignment["title"] == "整理公开资料"
                        result = json.dumps({"action": "done", "progress": "私有例行笔记"})
                elif ctx.get("dialogue") == "invite":
                    result = json.dumps({"action": "accept", "progress": "可以答复"})
                elif ctx.get("dialogue") == "speak":
                    result = json.dumps({"action": "resolved", "progress": "交接范围已明确"})
                elif purpose == "plan" and not ctx["checkpoint"]:
                    result = json.dumps({
                        "action": "schedule", "plan": {"title": "仅本人可读的计划内容", "after_minutes": 30},
                        "progress": "已安排跟进",
                    })
                elif purpose == "plan" and not ctx["coordination"]["decisions"]:
                    result = json.dumps({
                        "action": "meet", "topic": "核对交接范围",
                        "invitees": [ctx["coordination"]["colleagues"][0]["id"]],
                        "progress": "待确认范围",
                    })
                elif purpose == "plan":
                    result = json.dumps({
                        "packages": [{
                            "owner": {"vacancy": "项目负责人"},
                            "objective": "编写项目说明",
                            "criteria": "主场景无头启动通过",
                            "brief": {"refs": ["part0"], "outputs": ["notes.txt"], "checks": []},
                        }]
                    })
                else:
                    result = json.dumps({"action": "done", "progress": ctx["employee"] + "已确认方案"})
                data = json.dumps({
                    "choices": [{"message": {"content": result}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 10},
                }).encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        gateway = ThreadingHTTPServer(("127.0.0.1", 0), Gateway)
        threading.Thread(target=gateway.serve_forever, daemon=True).start()
        self.addCleanup(gateway.server_close)
        self.addCleanup(gateway.shutdown)

        def wait_for(predicate, timeout_s=25):
            until = time.monotonic() + timeout_s
            while time.monotonic() < until:
                if predicate():
                    return
                time.sleep(0.2)
            self.fail("timed out waiting for lab condition")

        pid = "team_persist_demo"
        with patch.dict(os.environ, {"AI_COMPANY_PROJECTS_ROOT": str(projects_tmp)}), \
                patch.object(room, "GATEWAY", f"http://127.0.0.1:{gateway.server_port}/"), \
                patch.object(room, "load_hhh_key", return_value=""):
            lab1 = room.Lab()
            self.addCleanup(lab1.close)

            # 1. Start persistent project & run opening meeting
            prepare_company(lab1, "程序部，美术部")
            sheet = lab1.upload(room.materials.prepare("会前说明.md", b"private excerpt", projects_tmp))
            lab1.speak({
                "materials": [sheet["id"]],
                "text": "完成协作演示",
                "departments": "程序部，美术部",
                "harness": "off",
                "project_id": pid,
            })
            wait_for(lambda: lab1.snapshot()["can_release"])

            lab1.command("/publish-material", dict(title="会前说明",material=sheet["id"]))
            # 2. Release root task -> persists requirement, task tree & triggers plan/hiring request
            lab1.release({
                "goal": "编写说明",
                "requirement": "撰写协作说明",
                "outputs": "notes.txt",
                "criteria": "无头导入与主场景运行通过",
            })
            # Once the only guest resolves the question, planning resumes without
            # a chair call. A closed calendar and the conclusion survive restart.
            wait_for(lambda: bool(lab1.snapshot()["requests"]))
            snap_before = lab1.snapshot()
            planning = [a for a in snap_before["attempts"] if a["scope"] == "plan"]
            self.assertGreaterEqual(len(planning), 3)
            self.assertEqual([a["step"] for a in planning[:3]], [1, 2, 3])
            self.assertTrue(all(a["started_at"] and a["finished_at"] and a["outcome"] for a in planning[:3]))
            self.assertEqual(planning[0]["input_tokens"], 10)
            self.assertEqual(planning[0]["tools"], [])
            self.assertIn("active_steps", lab1.monitoring())
            self.assertEqual(len(snap_before["plans"]), 1)
            self.assertIsNone(snap_before["plans"][0]["ready"])
            self.assertNotIn("仅本人可读的计划内容", json.dumps(snap_before, ensure_ascii=False))
            self.assertEqual(len(snap_before["dialogues"]), 1)
            dialogue = snap_before["dialogues"][0]
            self.assertIn("交接范围已明确", dialogue["conclusion"])
            self.assertTrue(dialogue["closed"])
            self.assertEqual(snap_before["meetings"], [])
            turns = [j["dialogue_round"] for j in snap_before["jobs"] if j["meeting_id"] == dialogue["id"]]
            self.assertEqual(turns, [0, 1])
            # Daily duty and optional initiative are separate. Only the latter can idle.
            actor = next(e for e in lab1.people if e != lab1.director)
            current = lab1.command("/work-profile", {"employee": actor})
            schedule = dict(version=0, cadence="daily", local_time="00:00", automatic=True)
            lab1.command("/work-profile", {"employee": actor, "profile": {
                "position_id": current["position_id"],
                "duty": dict(schedule, description="整理公开资料"),
                "initiative": dict(schedule, description="独立安排工作"),
            }})
            wait_for(lambda: any(p["outcome"] == "idle" for p in lab1.snapshot()["plans"]))
            snap_before = lab1.snapshot()
            self.assertEqual({p["source"]:p["outcome"] for p in snap_before["plans"] if p["actor"] == actor},
                             {"duty":"done", "initiative":"idle"})
            self.assertNotIn("私有例行笔记", json.dumps(snap_before, ensure_ascii=False))
            root_task_id = snap_before["tasks"][0]["id"]
            people_before = dict(snap_before["people"])
            project_root = Path(snap_before["project_root"])
            company_root = Path(snap_before["company_root"])
            company_id = lab1.company_id

            shared = Path(snap_before["team"]["workspaces"][0]["path"])
            self.assertEqual(shared.parent, project_root / "repo")
            (shared / "team.txt").write_text("自主管理", encoding="utf8")
            # 3. Populate durable layers + rebuildable cache layers
            (project_root / "repo" / "notes.txt").write_text("config_version=5\n", encoding="utf-8")
            wt_dev = project_root / "worktrees" / "dev1"
            (wt_dev / ".local").mkdir(parents=True, exist_ok=True)
            (wt_dev / "player.gd").write_text("extends Node2D\n", encoding="utf-8")
            (wt_dev / ".local" / "cache.bin").write_bytes(b"\x01" * 2048)
            (project_root / "artifacts" / "hero.png").write_bytes(b"\x89PNG" + b"\x00" * 512)
            (project_root / "releases" / "demo.pck").write_bytes(b"GDPC" + b"\x00" * 512)
            (project_root / "cache" / "tmp" / "scratch.tmp").write_bytes(b"X" * 4096)

            # 4. Close lab1 (simulates stopping the Lab completely!)
            lab1.close()

            # Verify rebuildable cache/tmp was cleaned while all durable layers survived
            self.assertFalse((project_root / "cache" / "tmp" / "scratch.tmp").exists())
            self.assertEqual((project_root / "repo" / "notes.txt").read_text(encoding="utf-8"), "config_version=5\n")
            self.assertEqual((wt_dev / "player.gd").read_text(encoding="utf-8"), "extends Node2D\n")
            self.assertEqual(len((project_root / "artifacts" / "hero.png").read_bytes()), 516)
            self.assertEqual(len((project_root / "releases" / "demo.pck").read_bytes()), 516)
            self.assertTrue((company_root / "state" / "pgdata" / "PG_VERSION").is_file())
            self.assertTrue((project_root / "state" / "lab_session.json").is_file())

            self.assertTrue((wt_dev / ".local" / "cache.bin").is_file())
            self.assertTrue((wt_dev / "player.gd").is_file())

            # 6. Restart with a brand-new Lab instance and reconnect to the same project!
            lab2 = room.Lab()
            self.addCleanup(lab2.close)
            idle_snap = lab2.snapshot()
            self.assertEqual(idle_snap["phase"], "idle")
            self.assertTrue(any(c["company_id"] == company_id for c in idle_snap["companies"]))

            lab2.open_company(company_id)
            snap_after = lab2.snapshot()
            self.assertEqual(snap_after["phase"], "running")
            self.assertEqual(snap_after["project_id"], pid)
            self.assertEqual(snap_after["people"], people_before)
            self.assertEqual(snap_after["team"],snap_before["team"])
            self.assertEqual((shared / "team.txt").read_text(encoding="utf8"), "自主管理")
            self.assertEqual(snap_after["team"]["library"][0]["id"],sheet["id"])
            self.assertEqual(snap_after["tasks"][0]["id"], root_task_id)
            self.assertEqual(len(snap_after["rounds"]), 1)
            self.assertEqual(snap_after["rounds"][0]["materials"], [sheet])
            self.assertEqual(lab2.download(sheet["id"]), b"private excerpt")
            self.assertNotIn("private excerpt", json.dumps(snap_after))
            self.assertEqual(snap_after["plans"], snap_before["plans"])
            self.assertEqual([a for a in snap_after["attempts"] if a["scope"] == "plan"], planning)
            self.assertEqual(snap_after["dialogues"], [dialogue])
            self.assertEqual(snap_after["meetings"], [])
            self.assertIn("协作演示", snap_after["requirement"] + snap_after["rounds"][0]["text"])

            # Durable source/assets remain readable after reconnect
            self.assertEqual((project_root / "repo" / "notes.txt").read_text(encoding="utf-8"), "config_version=5\n")
            self.assertEqual((project_root / "artifacts" / "hero.png").read_bytes()[:4], b"\x89PNG")


if __name__ == "__main__":
    unittest.main()
