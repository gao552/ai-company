"""Offline tests for the lab's opening-turn context, without a model or database."""
import json
import sys
import unittest
from pathlib import Path
from uuid import uuid4

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from apps.lab import room


def response(key, actor, topic, text, *materials, **scope):
    return dict(id=key, actor=actor, topic=topic, response=text, materials=list(materials),
                state="done" if text else "scheduled", **scope)


class OpeningPreparationTest(unittest.TestCase):
    def setUp(self):
        # Bypass executable discovery, company startup and all external services.
        lab = self.lab = room.Lab.__new__(room.Lab)
        lab.phase, lab.source = "meeting", str(uuid4())
        lab.project_id, lab.root = "project", None
        lab.company_id = None
        lab.director = lab.project_lead = "lead"
        lab.people = {who: {"name": who} for who in ("lead", "a", "b", "other")}
        lab.materials = [dict(id=k, labels=[], chars=0) for k in ("sample", "guide")]
        lab.rounds = []
        lab.leaders = lambda: list(lab.people)
        lab.check_dsh_gateway = lambda staff: None
        lab.save_session_state = lambda: None
        self.state = {"consultations": [], "jobs": []}
        lab._check_service = lambda: None
        lab.snapshot = lambda: self.fail("command preflight must not rebuild the dashboard")
        lab.query = lambda sql: self.state["jobs"]
        self.sent = []

        def send(path, body=None, method="POST"):
            if method == "GET":
                self.assertEqual(path, f"/owner/v1/consultations/{lab.source}")
                return self.state["consultations"]
            self.assertEqual(path, "/owner/v1/meetings/turn")
            self.sent.append(json.loads(json.dumps(body)))
            return {"job_id": f"job-{len(self.sent)}"}

        lab.api = send

    def test_release_rechecks_last_turn_and_requires_the_lead(self):
        lab = self.lab
        lab.rounds = [{"jobs": {"lead": "previous"}}, {"jobs": {"a": "member", "lead": "summary"}}]
        jobs = [dict(id="previous", state="done"), dict(id="summary", state="done")]
        lab.query = lambda sql: [j["id"] for j in jobs if j["state"] == "done"]
        self.assertFalse(lab._can_release(jobs))
        with self.assertRaisesRegex(ValueError, "请等待本轮"):
            lab.release({})
        jobs.append(dict(id="member", state="done"))
        self.assertTrue(lab._can_release(jobs))
        self.assertTrue(lab._can_release())
        del lab.rounds[-1]["jobs"]["lead"]
        self.assertFalse(lab._can_release(jobs))
        self.assertFalse(lab._can_release())

    def test_matching_preparation_is_private_and_does_not_gate_the_round(self):
        self.state["consultations"] = [
            response("yes", "a", "核实样品", "甲的准备"),
            response("pending", "a", "核实样品", None),
            response("old", "a", "核实样品的成本", "相似题目", "sample"),
            response("foreign", "a", "核实样品", "别的项目", source="another"),
            response("private", "other", "核实样品", "其他员工"),
            response("research", "a", "核实样品", "私有调研", research=True),
            response("waiting", "b", "核实样品", None),
            response("chief", "lead", "核实样品", "负责人的准备"),
        ]
        self.lab.speak(dict(text="核实样品", recipients=["a", "b"], materials=["sample"]))
        a, b, lead = self.sent
        self.assertEqual([x["speaker"] for x in self.sent], ["a", "b", "lead"])
        self.assertEqual([x["prior_jobs"] for x in self.sent], [[], ["job-1"], ["job-1", "job-2"]])
        self.assertEqual(a["discussion"], "本人此前的回复：甲的准备")
        self.assertEqual(b["discussion"], "")
        self.assertEqual(lead["discussion"], "本人此前的回复：负责人的准备")
        self.assertTrue(lead["summarize"])
        self.assertNotIn("甲的准备", json.dumps(self.lab.rounds, ensure_ascii=False))

    def test_host_can_select_a_different_topic_or_skip_without_sharing_replies(self):
        self.state["consultations"] = [
            response("a1", "a", "看样片", "甲的观察"),
            response("b1", "b", "看样片", "乙的观察"),
            response("b2", "b", "谈预算", "预算草稿"),
            response("other", "a", "看样片", "其他项目", source="different"),
        ]
        body = dict(text="谈预算", recipients=["a", "b"])
        with self.assertRaisesRegex(ValueError, "当前项目"):
            self.lab.speak(dict(body, preparation="other"))
        self.assertFalse(self.sent)
        self.lab.speak(dict(body, preparation="a1"))
        self.assertEqual([i["discussion"] for i in self.sent],
                         ["本人此前的回复：甲的观察", "本人此前的回复：乙的观察", ""])
        self.lab.speak(dict(body, preparation="none"))
        self.assertEqual([i["discussion"] for i in self.sent[3:]], ["", "", ""])

    def test_only_an_unambiguous_nonempty_material_set_can_link_different_titles(self):
        self.state["consultations"] = [
            response("a1", "a", "先了解样品", "甲准备", "sample", "guide"),
            response("a2", "a", "另一件事", "部分重合", "sample"),
            response("b1", "b", "看成本", "成本意见", "guide", "sample"),
            response("b2", "b", "看质量", "质量意见", "sample", "guide"),
            response("c1", "lead", "了解市场", "无关回复"),
        ]
        self.lab.speak(dict(text="先定方向", recipients=["a", "b"], materials=["guide", "sample"]))
        a, b, lead = self.sent
        self.assertEqual(a["discussion"], "本人此前的回复：甲准备")
        self.assertEqual(b["discussion"], "")
        self.assertEqual(lead["discussion"], "")
        self.lab.speak(dict(text="再议", recipients=["lead"]))
        self.assertEqual(self.sent[-1]["discussion"], "")

    def test_restored_round_keeps_history_and_original_preparation_by_reference(self):
        self.lab.rounds = [
            {"text": "旧议题", "jobs": {"a": "old-a", "lead": "old-lead"}},
            {"text": "缺席的会议", "jobs": {"other": "old-other"}},
            {"text": "其他项目", "jobs": {"a": "foreign"}, "source": "another"},
        ]
        self.state["jobs"] = [dict(id=k, purpose="meeting", state="done", progress=k)
                              for k in ("old-a", "old-lead", "old-other", "foreign")]
        self.state["consultations"] = [
            response("a1", "a", "新议题", "甲准备"),
            response("b1", "b", "新议题", "乙准备"),
            response("b2", "b", "新议题", None),
            response("c1", "lead", "新议题", "负责人准备"),
        ]
        self.lab.speak(dict(text="新议题", recipients=["a", "b"]))
        first = list(self.sent)
        self.assertEqual(first[0]["discussion"], "主持人：旧议题\na：old-a\nlead：old-lead\n本人此前的回复：甲准备")
        self.assertEqual(first[1]["discussion"], "本人此前的回复：乙准备")
        self.lab.rounds = json.loads(json.dumps(self.lab.rounds))
        previous, turn = self.lab.rounds[:-1], self.lab.rounds[-1]
        self.state["consultations"][2].update(response="排队后才完成", state="done")
        self.state["consultations"].append(response("later", "lead", "新议题", "会后补充"))
        jobs = {j["id"]: j for j in self.state["jobs"]}
        for original in first:
            history = self.lab._opening_history(turn, original["speaker"], previous, jobs,
                                                self.state["consultations"])
            self.assertEqual(history, original["discussion"])

        # Worktrees with recovery enabled also exercise the actual retry path.
        if hasattr(self.lab, "retry_opening"):
            self.state["invalid_turns"] = ["b", "lead"]
            self.state["jobs"].extend(dict(id=f"job-{i}", purpose="meeting", state=status)
                                      for i, status in enumerate(("done", "failed", "queued"), 1))
            self.lab.retry_opening()
            self.assertEqual(self.sent[3:], [first[1], dict(first[2], prior_jobs=["job-1", "job-4"])])

    def test_retry_rechecks_scope_and_never_uses_a_saved_response_body(self):
        self.state["consultations"] = [response("mine", "a", "问题", "个人回复")]
        self.lab.speak(dict(text="问题", recipients=["a"]))
        turn = self.lab.rounds[0]
        self.assertEqual(self.lab._opening_history(turn, "a", [], {}, []), "")
        turn["preparation"]["lead"] = ["mine"]
        self.assertEqual(self.lab._opening_history(turn, "lead", [], {}, self.state["consultations"]), "")
        self.lab.source = "next-project"
        with self.assertRaisesRegex(ValueError, "不属于当前项目"):
            self.lab._opening_history(turn, "a", [], {}, self.state["consultations"])


if __name__ == "__main__":
    unittest.main()
