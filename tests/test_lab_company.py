"""Zero-employee company, owner recruitment, durable admission and retries."""
import os
from pathlib import Path
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from apps.lab import room
from lab_setup import fixture_doc, lesson, research, wait_leaders
import training


class FoundingTest(unittest.TestCase):
    def test_old_pending_quiz_restores_learning_progress_only(self):
        with tempfile.TemporaryDirectory() as base:
            lab = Mock(company_dir=Path(base))
            lab.query.return_value = [dict(
                id="prior", state="pending", handbook=None,
                progress=dict(state="failed", stage="未通过全部案例，请查看错题后重新培训",
                              turns=8, learning={"finished": True}, exam=[{}], score="2/3"))]
            onboarding = training.Onboarding(lab, threading.RLock(), None, {})
            onboarding.restore()
            record = onboarding.records["prior"]
            self.assertEqual(record["stage"], "请继续整理岗位手册")
            self.assertTrue(record["learning"]["finished"])
            self.assertEqual(record["turns"], 8)
            self.assertFalse({"exam", "score"}.intersection(record))

    def test_company_without_project_and_first_hire(self):
        with tempfile.TemporaryDirectory() as base, \
             patch.dict(os.environ, {"AI_COMPANY_PROJECTS_ROOT":base}), \
             patch.object(room, "GATEWAY", "http://127.0.0.1:1/"), \
             patch.object(research, "download", fixture_doc), \
             patch.object(room, "load_hhh_key", return_value=""):
            lab = room.Lab()
            try:
                state = lab.command("/company", {
                    "company_id":"independent", "company_name":"独立公司", "harness":"off",
                    "director":{"title":"总经理", "name":"林", "skills":"统筹经营"},
                    "departments":[{"department":"研究部", "title":"研究主管", "skills":"组织研究"}, "交付部"]})
                self.assertEqual(state["phase"], "company")
                self.assertIsNone(state["project_id"])
                self.assertFalse(state["people"] or state["training"] or state["ready"])
                self.assertFalse(list((lab.company_dir / "projects").iterdir()))
                first = lab.staffing[0]
                self.assertEqual(len(lab.api("/v1/hiring-requests", method="GET")),3)
                self.assertTrue(all(s["position"] for s in lab.staffing))
                with self.assertRaises(ValueError):
                    lab.appoint("林", first["dept"], None, room.uid(), first["position"], head=True)
                with self.assertRaises(ValueError):
                    lab.api(f"/v1/hiring-requests/{first['id']}/fulfill", {}, version=1)
                with self.assertRaisesRegex(ValueError, "培训"):
                    lab.command("/speak", {"text":"提前开会"})

                failed = []
                def fail_handbook(*args):
                    if "readings" in args[-1]:
                        failed.append("handbook")
                        return dict(answer={"standards":[]}, input_tokens=1, output_tokens=1)
                    return lesson(*args)

                with patch.object(training, "model_turn", fail_handbook):
                    with room.LOCK:
                        lab.command("/recruit", {})
                    for _ in range(150):
                        with room.LOCK:
                            if lab.onboarding.records[first["id"]]["state"] == "failed":
                                break
                        time.sleep(.1)
                self.assertEqual(failed, ["handbook"])
                self.assertFalse(lab.people)
                self.assertEqual(len(lab.onboarding.records),1)
                lab.close()
                self.assertEqual(lab.snapshot()["companies"][0]["company_id"],"independent")
                state = lab.command("/open-company", {"company_id":"independent"})
                self.assertEqual(state["training"][0]["state"],"failed")
                self.assertFalse(state["ready"])
                seen = []
                paused = threading.Event()
                def observe(*args):
                    role = args[-1]["role"]
                    if "readings" in args[-1]:
                        seen.append(role)
                    return lesson(*args)
                def interrupt(*args):
                    if args[-1]["role"]["management_scope"] == "部门":
                        paused.set()
                        args[2].wait(30)
                        raise training.TrainingError("培训中断")
                    return observe(*args)
                with patch.object(training, "model_turn", interrupt):
                    with room.LOCK:
                        lab.command("/recruit", {})
                    self.assertTrue(paused.wait(35))
                    with room.LOCK:
                        self.assertEqual(len(lab.people),1)
                        director = lab.director
                        self.assertFalse(lab.leaders_ready())
                        # Older companies may have an active employee with historical test data.
                        lab.pg("psql", "-Xqw", "-v", "ON_ERROR_STOP=1", sql="""
                            UPDATE role_training
                            SET progress=progress || '{"exam":[{}],"score":"3/3"}'::jsonb
                            WHERE employment_id IS NOT NULL""")
                        lab.close()
                state = lab.command("/open-company", {"company_id":"independent"})
                self.assertEqual(director,lab.director)
                restored = next(r for r in state["training"] if r["id"] == first["id"])
                self.assertEqual(restored["handbook"]["concepts"], "协作与验收·总经理")
                self.assertFalse({"exam", "score"}.intersection(restored))
                self.assertFalse(state["ready"])
                self.assertTrue(any(r["state"] == "failed" for r in state["training"]))
                with patch.object(training, "model_turn", observe):
                    with room.LOCK:
                        lab.command("/recruit", {})
                    wait_leaders(lab)
                self.assertEqual(seen[0]["responsibilities"], "统筹经营")
                self.assertEqual({s["management_scope"] for s in seen[1:]},{"部门"})
                self.assertEqual(lab.people[lab.director]["name"], "林")
                self.assertTrue(all(p["head"] for p in lab.people.values()))
                self.assertEqual(len(lab.people),3)
                self.assertEqual(lab.onboarding.records[first["id"]]["attempt"],2)
                for slot in lab.staffing:
                    record = lab.onboarding.records[slot["id"]]
                    self.assertEqual(record["state"], "active")
                    self.assertEqual(record["handbook"]["concepts"], "协作与验收·" + slot["title"])
                    self.assertFalse({"exam", "score"}.intersection(record))
                self.assertEqual(lab.query("SELECT to_json(count(*)) FROM role_training WHERE completed_at IS NOT NULL"), 3)
                self.assertEqual(lab.query("SELECT to_json(count(*)) FROM founding_roster WHERE ready"),3)
                self.assertEqual(lab.query("SELECT to_json(count(*)) FROM employments WHERE manager_employment_id IS NULL"),1)
                with self.assertRaises(ValueError):
                    lab.command("/recruit", {})
                self.assertFalse(lab.snapshot()["tasks"])
                self.assertTrue((lab.company_dir / "state" / "pgdata" / "PG_VERSION").is_file())
                self.assertFalse(list((lab.company_dir / "projects").iterdir()))
            finally:
                lab.close()
