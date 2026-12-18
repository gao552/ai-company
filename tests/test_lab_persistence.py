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


class LabPersistenceTest(unittest.TestCase):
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
                if purpose == "plan":
                    result = json.dumps({
                        "packages": [{
                            "owner": {"vacancy": "Godot 主程"},
                            "objective": "搭建最小可运行 Godot 工程骨架",
                            "criteria": "主场景无头启动通过",
                            "brief": {"refs": ["part0"], "outputs": ["project.godot"], "checks": []},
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

        pid = "godot_persist_demo"
        with patch.dict(os.environ, {"AI_COMPANY_PROJECTS_ROOT": str(projects_tmp)}), \
                patch.object(room, "GATEWAY", f"http://127.0.0.1:{gateway.server_port}/"), \
                patch.object(room, "load_hhh_key", return_value=""):
            lab1 = room.Lab()
            self.addCleanup(lab1.close)

            # 1. Start persistent project & run opening meeting
            lab1.speak({
                "text": "开发一款 2D Godot 动作原型",
                "departments": "程序部，美术部",
                "harness": "off",
                "project_id": pid,
            })
            wait_for(lambda: lab1.snapshot()["can_release"])

            # 2. Release root task -> persists requirement, task tree & triggers plan/hiring request
            lab1.release({
                "goal": "搭建 Godot 4.8 动作原型",
                "requirement": "搭建 Godot 4.8 主场景与最小逻辑脚本",
                "outputs": "project.godot",
                "criteria": "无头导入与主场景运行通过",
            })
            wait_for(lambda: len(lab1.snapshot()["tasks"]) >= 1)
            snap_before = lab1.snapshot()
            root_task_id = snap_before["tasks"][0]["id"]
            people_before = dict(snap_before["people"])
            project_root = Path(snap_before["project_root"])

            # 3. Populate durable layers + rebuildable cache layers
            (project_root / "repo" / "project.godot").write_text("config_version=5\n", encoding="utf-8")
            wt_dev = project_root / "worktrees" / "dev1"
            (wt_dev / ".godot").mkdir(parents=True, exist_ok=True)
            (wt_dev / "player.gd").write_text("extends Node2D\n", encoding="utf-8")
            (wt_dev / ".godot" / "cache.bin").write_bytes(b"\x01" * 2048)
            (project_root / "artifacts" / "hero.png").write_bytes(b"\x89PNG" + b"\x00" * 512)
            (project_root / "releases" / "demo.pck").write_bytes(b"GDPC" + b"\x00" * 512)
            (project_root / "cache" / "tmp" / "scratch.tmp").write_bytes(b"X" * 4096)

            # 4. Close lab1 (simulates stopping the Lab completely!)
            lab1.close()

            # Verify rebuildable cache/tmp was cleaned while all durable layers survived
            self.assertFalse((project_root / "cache" / "tmp" / "scratch.tmp").exists())
            self.assertEqual((project_root / "repo" / "project.godot").read_text(encoding="utf-8"), "config_version=5\n")
            self.assertEqual((wt_dev / "player.gd").read_text(encoding="utf-8"), "extends Node2D\n")
            self.assertEqual(len((project_root / "artifacts" / "hero.png").read_bytes()), 516)
            self.assertEqual(len((project_root / "releases" / "demo.pck").read_bytes()), 516)
            self.assertTrue((project_root / "state" / "pgdata" / "PG_VERSION").is_file())
            self.assertTrue((project_root / "state" / "lab_session.json").is_file())

            # 5. Also verify optional deep engine cache cleanup (.godot/) preserves source
            clean_report = lab1.clean_cache(pid, include_engine_caches=True)
            self.assertEqual(clean_report["pruned_engine_caches"], 1)
            self.assertFalse((wt_dev / ".godot").exists())
            self.assertTrue((wt_dev / "player.gd").is_file())

            # 6. Restart with a brand-new Lab instance and reconnect to the same project!
            lab2 = room.Lab()
            self.addCleanup(lab2.close)
            idle_snap = lab2.snapshot()
            self.assertEqual(idle_snap["phase"], "idle")
            self.assertTrue(any(p["id"] == pid for p in idle_snap["projects"]))

            lab2.reopen(pid)
            snap_after = lab2.snapshot()
            self.assertEqual(snap_after["phase"], "running")
            self.assertEqual(snap_after["project_id"], pid)
            self.assertEqual(snap_after["people"], people_before)
            self.assertEqual(snap_after["tasks"][0]["id"], root_task_id)
            self.assertEqual(len(snap_after["rounds"]), 1)
            self.assertIn("2D Godot", snap_after["requirement"] + snap_after["rounds"][0]["text"])

            # Durable source/assets remain readable after reconnect
            self.assertEqual((project_root / "repo" / "project.godot").read_text(encoding="utf-8"), "config_version=5\n")
            self.assertEqual((project_root / "artifacts" / "hero.png").read_bytes()[:4], b"\x89PNG")


if __name__ == "__main__":
    unittest.main()
