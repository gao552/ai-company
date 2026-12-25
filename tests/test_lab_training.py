"""Local PostgreSQL + actual Rust scheduler, offline course and model fixtures."""
import json
import os
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest.mock import Mock, patch
from uuid import uuid4

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from apps.lab import monitor, room
from lab_setup import CASE, choose, fixture_doc, lesson, prepare_company, research
import training


class TrainingUsageTest(unittest.TestCase):
    def _training(self, limit):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        lab = Mock(company_dir=Path(folder.name), bindings={})
        board = training.Onboarding(lab, threading.RLock(), "stub", {"LAB_LEARNING_TURNS": str(limit)})
        req = dict(id=str(uuid4()), actor=str(uuid4()), dept=str(uuid4()), version=1,
                   title="专员", department="部门", skills="核对")
        record = dict(id=req["id"], state="training", stage="学习", candidate=req["title"],
                      harness="dsh", turns=0, input_tokens=0, output_tokens=0)
        board.records[req["id"]] = record
        return board, record, lambda: board._run(req, str(uuid4()), record, False, False)

    def test_transient_model_failures_reenter_budgeted_study_once_per_attempt(self):
        board, record, run = self._training(3)
        reply = dict(answer=dict(action="pause", reason="本人暂停"), input_tokens=12, output_tokens=8)
        responses = [training.model_failure(b"HTTP 503 secret"), training.model_failure(b"ACP step idle timeout"), reply]
        with patch.object(training, "model_turn", side_effect=responses) as model, patch.object(board.stop, "wait") as wait:
            run()
        self.assertEqual([call.args[0] for call in wait.call_args_list], [1, 2])
        self.assertEqual([call.args[4]["remaining"] for call in model.call_args_list], [2, 1, 0])
        self.assertNotIn("secret", str(model.call_args_list))
        self.assertEqual((record["state"], record["turns"], record["learning"]["used"]), ("paused", 1, 3))
        self.assertEqual((record["input_tokens"], record["output_tokens"]), (12, 8))
        board.lab.appoint.assert_not_called()

    def test_unclassified_third_turn_recovers_without_replaying_completed_actions(self):
        board, record, run = self._training(4)
        answers = [dict(action="discover", title="案例", relation="核对依据"),
                   dict(action="catalog"), dict(action="pause", reason="本人暂停")]
        replies = [dict(answer=a, input_tokens=3, output_tokens=1) for a in answers]
        replies.insert(2, training.model_failure(b"opaque error secret", 2.8))
        with patch.object(training, "model_turn", side_effect=replies) as model, patch.object(board.stop, "wait") as wait:
            run()
        wait.assert_called_once_with(1)
        self.assertEqual([call.args[4]["remaining"] for call in model.call_args_list], [3, 2, 1, 0])
        graph = json.loads((board.root / record["id"] / "graph.json").read_text(encoding="utf8"))
        self.assertEqual([h["action"] for h in graph["history"]], ["discover", "catalog", "pause"])
        self.assertEqual((record["state"], record["turns"], graph["used"]), ("paused", 3, 4))
        self.assertNotIn("secret", str(replies[2]))
        board.lab.appoint.assert_not_called()

    def test_handbook_retry_does_not_replay_study_or_appointment(self):
        board, record, run = self._training(1)
        board.lab.appoint.return_value = str(uuid4())
        docs = dict(sources=[{"id": 1}, {"id": 2}], goals=[])
        book = dict(purpose="岗位定位", concepts="岗位知识", standards=[
            dict(name=f"维度{i}", good="有效", bad="缺陷", check="检查", source=1+i%2) for i in range(3)])
        responses = [training.model_failure(b"HTTP 502"), dict(answer=book, input_tokens=3, output_tokens=4)]
        with patch.object(training.Learning, "run", return_value=docs) as study, patch.object(board.stop, "wait"), \
                patch.object(training, "model_turn", side_effect=responses) as model:
            run()
        self.assertEqual((record["state"], record["turns"], model.call_count), ("active", 1, 2))
        study.assert_called_once()
        board.lab.appoint.assert_called_once()
        board.lab.api.assert_called_once()

    def test_handbook_only_recheck_never_reopens_study_when_evidence_is_missing(self):
        board, record, run = self._training(10)
        with patch.object(training, "Learning") as cls, patch.object(training, "model_turn") as model:
            learning = cls.return_value
            learning.state = {"finished": True}
            learning.readings.side_effect = training.TrainingError("学习资料缺失或内容变更")
            run()
        learning.run.assert_not_called()
        model.assert_not_called()
        board.lab.appoint.assert_not_called()
        self.assertIn("学习资料缺失", record["stage"])

    def test_training_recovery_stops_on_limit_owner_request_or_permanent_error(self):
        for limit, reason, interrupt, attempts, status in (
                (8, b"connection reset", None, 3, "failed"),
                (8, b"ACP server closed stdout while waiting for session/prompt", None, 3, "failed"),
                (8, b"incomplete training answer", None, 3, "failed"),
                (8, b"opaque failure", None, 2, "failed"),
                (1, b"opaque failure", None, 1, "paused"),
                (8, b"opaque failure", "pause", 1, "paused"),
                (1, b"http 429", None, 1, "paused"),
                (8, b"unauthorized", None, 1, "failed"),
                (8, b"HTTP 403", None, 1, "failed"),
                (8, b"invalid RUNTIME_DSH_PERMISSION_MODE", None, 1, "failed"),
                (8, b"trailing characters", None, 1, "failed"),
                (8, b"worker timeout", "pause", 1, "paused"),
                (8, b"worker timeout", "stop", 1, "training")):
            with self.subTest(reason=reason, interrupt=interrupt):
                board, record, run = self._training(limit)

                def backoff(_):
                    if interrupt == "pause":
                        board.pause(record["id"])
                    elif interrupt == "stop":
                        board.stop.set()

                error = training.model_failure(reason + b" secret")
                with patch.object(training, "model_turn", side_effect=error) as model, \
                        patch.object(board.stop, "wait", side_effect=backoff):
                    run()
                self.assertEqual((model.call_count, record["state"]), (attempts, status))
                self.assertNotIn("secret", record["stage"])
                board.lab.appoint.assert_not_called()

    def test_reader_uses_lab_python_without_control_plane_settings(self):
        with tempfile.TemporaryDirectory() as root, patch.object(training.subprocess, "Popen") as launch:
            env = dict(AI_COMPANY_USAGE_PYTHON="untrusted.exe", ai_company_usage_python="other.exe",
                       AI_COMPANY_PROJECTS_ROOT="private", ai_company_repo_root="private",
                       database_url="private", RUNTIME_HARNESS_BINDINGS="private",
                       RUN_MIGRATIONS="true", MIGRATIONS_DIR="private", RUNTIME_HARNESS="dsh")
            board = training.Onboarding(Mock(company_dir=Path(root)), threading.RLock(), "stub", env)
            self.assertFalse(any(k.upper().startswith("AI_COMPANY_") for k in board.env))
            child = launch.return_value.__enter__.return_value
            child.communicate.return_value = (b'{"answer":{}}', b"")
            child.returncode = 0
            training.model_turn("stub", dict(board.env, **env), board.stop, "test", {})
            settings = launch.call_args.kwargs["env"]
            self.assertEqual(settings["AI_COMPANY_USAGE_PYTHON"], str(Path(sys.executable).resolve()))
            self.assertEqual([k for k in settings if k.upper().startswith("AI_COMPANY_")],
                             ["AI_COMPANY_USAGE_PYTHON"])
            self.assertEqual(settings["RUNTIME_HARNESS"], "dsh")
            self.assertFalse(set(settings).intersection(env.keys() - {"AI_COMPANY_USAGE_PYTHON", "RUNTIME_HARNESS"}))
            self.assertFalse(Path(launch.call_args.kwargs["cwd"]).exists())

    @unittest.skipUnless(sys.platform == "win32", "Windows long paths")
    def test_dsh_turn_cleans_deep_session_before_returning_success(self):
        with tempfile.TemporaryDirectory(dir="\\\\?\\" + tempfile.gettempdir()) as parent, \
                patch.object(training.subprocess, "Popen") as launch:
            root = Path(parent.removeprefix("\\\\?\\"))
            board = training.Onboarding(Mock(company_dir=root), threading.RLock(), "stub", {"RUNTIME_HARNESS": "dsh"})

            def respond(payload, timeout):
                cwd = launch.call_args.kwargs["cwd"]
                self.assertEqual(Path(cwd).parent, root / "cache" / "tmp")
                session = Path("\\\\?\\" + cwd) / ".dsh" / "projects" / ("x" * 180) / "sessions"
                session.mkdir(parents=True)
                (session / ("a" * 60 + ".json")).write_bytes(b"{}")
                return b'{"answer":{"action":"search"}}', b""

            child = launch.return_value.__enter__.return_value
            child.communicate.side_effect = respond
            child.returncode = 0
            reply = training.model_turn("stub", board.env, board.stop, "test", {})
            self.assertEqual(reply["answer"]["action"], "search")
            self.assertEqual(list((root / "cache" / "tmp").iterdir()), [])

    def test_optional_counters_do_not_recount_legacy_tokens(self):
        record = dict(turns=0, input_tokens=0, output_tokens=0)
        reply = dict(input_tokens=11, output_tokens=3, answer={})
        base = dict(events=1, missing=0, cache_reported=1, cache_read_tokens=9, input_total=20)
        for bad in (None, {}, dict(base, events=True), dict(base, missing=-1),
                    dict(base, cache_read_tokens=21), dict(base, cache_reported=2)):
            record.update(training.turn_usage(record, dict(reply, usage_summary=bad)))
        self.assertEqual(record, dict(turns=6, input_tokens=66, output_tokens=18))
        record.update(training.turn_usage(record, dict(reply, usage_summary=dict(base, unknown="private"))))
        record.update(training.turn_usage(record, reply))
        self.assertEqual(record["usage_summary"], base)
        self.assertEqual(record["usage_summary_turns"], 1)
        self.assertEqual((record["turns"], record["input_tokens"], record["output_tokens"]), (8, 88, 24))

    def test_retry_accumulates_only_reported_summaries_after_restoring_old_record(self):
        req = dict(id=str(uuid4()), actor=str(uuid4()), position=str(uuid4()), leader=True,
                   title="负责人", department="部门", skills="协调", ordinal=1)
        previous = dict(turns=4, input_tokens=40, output_tokens=8, state="paused")
        first = dict(events=2, missing=0, cache_reported=1, cache_read_tokens=60, input_total=70)
        second = dict(events=0, missing=1, cache_reported=0, cache_read_tokens=0, input_total=0)
        with tempfile.TemporaryDirectory() as root, patch.object(training.threading, "Thread"):
            lab = Mock(company_dir=Path(root), bindings={}, harness="dsh")
            for n, usage in enumerate((first, second), 1):
                board = training.Onboarding(lab, threading.RLock(), "stub", {})
                lab.query.return_value = [dict(id=req["id"], progress=previous, state="pending", handbook=None)]
                board.restore()
                lab.query.return_value = False
                board.enroll(req)
                current = board.records[req["id"]]
                reply = dict(answer=dict(action="pause", reason="暂停"), input_tokens=10 if n == 1 else 0,
                             output_tokens=3 if n == 1 else 0, usage_summary=usage)
                with patch.object(training, "model_turn", return_value=reply):
                    board._run(req, req["position"], current, False, False)
                self.assertEqual(current["state"], "paused")
                self.assertEqual(current["turns"], 4+n)
                self.assertEqual((current["input_tokens"], current["output_tokens"]), (50, 11))
                self.assertEqual(current["usage_summary_turns"], n)
                self.assertEqual(current["usage_summary"], dict(first, missing=n-1))
                previous = json.loads(json.dumps(current))


class TrainingTest(unittest.TestCase):
    def test_handbook_needs_only_the_readings_and_valid_sources(self):
        record = {}
        role = {"title":"原画师"}
        docs = dict(sources=[{"id":1, "title":"结构分析"}, {"id":2, "title":"表达"}],
                    goals=[dict(id=1, title="岗位", conclusion="尚未实践", complete=True,
                                sources=[1, 2], practices=[])])
        book = dict(purpose="专业岗位", concepts="岗位知识", standards=[
            dict(name=f"维度{i}", good="优点", bad="缺陷", check="检查方法", source=1+i%2)
            for i in range(3)])
        requests = []

        def ask(_, data):
            requests.append(data)
            return book

        result = training.build_handbook(role, docs, ask, record.update)
        self.assertEqual(requests, [{"role": role, "readings": docs}])
        self.assertEqual(result, book)
        self.assertEqual(record["handbook"], book)
        self.assertFalse({"exam", "score"}.intersection(record))
        retry = Mock(side_effect=[None, book])
        self.assertEqual(training.build_handbook(role, docs, retry, {}.update), book)
        self.assertEqual(retry.call_count, 2)
        self.assertIn("上次手册格式无效", retry.call_args.args[0])
        malformed = Mock(return_value=None)
        with self.assertRaisesRegex(training.TrainingError, "连续两次回复格式无效"):
            training.build_handbook(role, docs, malformed, {}.update)
        self.assertEqual(malformed.call_count, 2)
        with self.assertRaisesRegex(training.TrainingError, "两份"):
            training.build_handbook(role, dict(docs, sources=docs["sources"][:1]), ask, {}.update)
        self.assertEqual(len(requests), 1)
        book["standards"][0]["source"] = 99
        with self.assertRaises(training.TrainingError):
            training.build_handbook(role, docs, ask, {}.update)

    def test_handbook_repairs_invalid_citation_without_replaying_study(self):
        docs = dict(sources=[dict(id=3, case=CASE), dict(id=6)])
        book = dict(purpose="岗位定位", concepts="核心概念", standards=[
            dict(name="任务范围", good="范围清楚", bad="界限不清", check="核对边界", source=3),
            dict(name="结果验收", good="可以复核", bad="无从复查", check="核实证据", source=6)])
        for invalid, reason in ((dict(source=[3, 6]), "source"), (dict(source=1), "source"),
                                (dict(bad="可以复核"), "好坏案例")):
            broken = dict(book, standards=[book["standards"][0], dict(book["standards"][1], **invalid)])
            ask = Mock(side_effect=[broken, book])
            result = training.build_handbook({}, docs, ask, {}.update)
            self.assertEqual([s["source"] for s in result["standards"]], [3, 3, 6])
            self.assertEqual(ask.call_count, 2)
            self.assertIn("第 2 项", ask.call_args.args[0])
            self.assertIn(reason, ask.call_args.args[0])
            self.assertIs(ask.call_args.args[1]["readings"], docs)
        ask = Mock(return_value=broken)
        record = {}
        with self.assertRaisesRegex(training.TrainingError, "好坏案例"):
            training.build_handbook({}, docs, ask, record.update)
        self.assertEqual(ask.call_count, 2)
        self.assertNotIn("handbook", record)

    def test_handbook_correction_identifies_missing_or_repeated_standards_and_sources(self):
        docs = dict(sources=[dict(id=2, case=CASE), dict(id=4)])
        item = dict(name="任务边界", good="清晰", bad="模糊", check="逐项核对", source=2)
        second = dict(item, name="交付时间", source=4)
        book = dict(purpose="岗位定位", concepts="核心概念", standards=[item, second])
        for rows, reason in (([item], "请返回 1 项"), ([item, item], "name 与已有标准重复"),
                             ([item, dict(second, source=2)], "只引用了资料 2，请从 [4]")):
            ask = Mock(side_effect=[dict(book, standards=rows), book])
            result = training.build_handbook({}, docs, ask, {}.update)
            self.assertEqual(len(result["standards"]), 3)
            self.assertIn(reason, ask.call_args.args[0])
            self.assertNotIn('"source": 1', ask.call_args.args[0])

    def test_handbook_echo_neither_replaces_the_case_nor_counts_as_extra_evidence(self):
        docs = dict(sources=[dict(id=2, case=CASE), dict(id=4)])
        echo = dict(CASE, good="改写首条", source=4)
        item = dict(name="证据范围", good="清楚", bad="缺失", check="对照原文", source=2)
        other = dict(item, name="验证步骤", source=4)
        book = dict(purpose="岗位定位", concepts="核心概念", standards=[echo, item, other])
        ask = Mock(return_value=book)
        result = training.build_handbook({}, docs, ask, {}.update)
        self.assertEqual(result["standards"], [CASE, item, other])
        self.assertEqual(ask.call_count, 1)
        for rows, error in (([echo, item], "请返回 1 项"), ([echo, item, dict(other, source=2)], "只引用了资料 2")):
            with self.assertRaisesRegex(training.TrainingError, error):
                training.build_handbook({}, docs, Mock(return_value=dict(book, standards=rows)), {}.update)

    def test_handbook_combines_partial_replies_and_keeps_the_original_case(self):
        docs = dict(sources=[dict(id=2, case=CASE), dict(id=4)])
        item = dict(name="证据范围", good="清楚", bad="缺失", check="对照原文", source=2)
        other = dict(item, name="验证步骤", source=4)
        echo = dict(CASE, name="  " + CASE["name"] + " ", source=4, good="不应入册")
        ask = Mock(side_effect=[
            dict(purpose="岗位定位", standards=[item, echo, dict(other, source=99)]),
            dict(concepts="核心概念", standards=[other])])
        book = training.build_handbook({}, docs, ask, {}.update)
        self.assertEqual(book, dict(purpose="岗位定位", concepts="核心概念", standards=[CASE, item, other]))
        prompt, material = ask.call_args.args
        self.assertEqual(material["accepted"], dict(purpose="岗位定位", standards=[CASE, item]))
        self.assertIn("请返回 1 项", prompt)
        self.assertNotIn("不应入册", json.dumps(material, ensure_ascii=False))

    def test_full_reply_can_supply_a_missing_citation_without_discarding_the_draft(self):
        docs = dict(sources=[dict(id=2, case=CASE), dict(id=4)])
        item = dict(name="原有标准", good="清楚", bad="缺失", check="对照原文", source=2)
        draft = dict(purpose="岗位定位", concepts="核心概念", standards=[item])
        rows = [dict(item, name=f"补充标准{i}") for i in range(4)]
        other = dict(item, name="另一份依据", source=4)
        ask = Mock(side_effect=[draft, dict(standards=rows + [other])])
        book = training.build_handbook({}, docs, ask, {}.update)
        self.assertEqual(book["standards"], [CASE, item, *rows[:2], other])
        self.assertEqual(ask.call_count, 2)
        with self.assertRaisesRegex(training.Paused, "只引用了资料 2"):
            training.build_handbook({}, docs, Mock(side_effect=[draft, dict(standards=rows)]), {}.update)

    def test_handbook_continues_after_reopen_with_no_study_budget(self):
        lab = room.Lab()
        calls = []
        item = dict(name="验收依据", good="明确范围", bad="遗漏范围", check="查阅依据", source=2)
        other = dict(item, name="交接安排", source=1)

        def teach(exe, env, stop, instruction, material):
            if material["role"]["title"] != "验收部负责人" or "readings" not in material:
                return lesson(exe, env, stop, instruction, material)
            calls.append(material)
            answer = (dict(purpose="岗位定位", concepts="核心概念", standards=[item, CASE])
                      if len(calls) <= 2 else dict(standards=[other]))
            return dict(answer=answer, input_tokens=1, output_tokens=1)

        def wait_for(state):
            until = time.monotonic() + 40
            while time.monotonic() < until:
                with room.LOCK:
                    record = lab.onboarding.records.get(key, {})
                    if record.get("state") == state:
                        return lab.command("/state", {})
                    if record.get("state") == "failed":
                        self.fail(record["stage"])
                time.sleep(.2)
            self.fail(str([(r["state"], r["stage"]) for r in lab.onboarding.records.values()]))

        with tempfile.TemporaryDirectory() as base, patch.dict(os.environ, {
                "AI_COMPANY_PROJECTS_ROOT": base, "LAB_LEARNING_TURNS": "3"}), \
                patch.object(room, "GATEWAY", "http://127.0.0.1:1/"), patch.object(room, "load_hhh_key", return_value=""), \
                patch.object(training, "model_turn", teach), patch.object(research, "download", fixture_doc):
            try:
                lab.command("/company", dict(company_id="handbook", departments=["验收部"], harness="off"))
                key = lab.staffing[1]["id"]
                with room.LOCK:
                    lab.command("/recruit", {})
                paused = wait_for("paused")
                self.assertNotIn("handbook_draft", json.dumps(paused))
                self.assertNotIn("验收依据", (lab.folder / "activity.json").read_text(encoding="utf8"))
                self.assertTrue(lab.query(f"SELECT to_json(handbook IS NULL AND completed_at IS NULL "
                                          f"AND employment_id IS NULL) FROM role_training WHERE request_id='{key}'"))
                graph = lab.onboarding.root / key / "graph.json"
                snapshot = graph.read_bytes()
                lab.close()
                lab.command("/open-company", dict(company_id="handbook", harness="off"))
                with room.LOCK:
                    lab.command("/hire", dict(id=key, action="fulfill"))
                done = wait_for("active")
                self.assertTrue(done["ready"])
                self.assertEqual(graph.read_bytes(), snapshot)
                self.assertEqual(len(calls), 3)
                self.assertEqual(calls[-1]["accepted"]["standards"], [CASE, item])
                current = lab.onboarding.records[key]
                self.assertNotIn("handbook_draft", current)
                self.assertEqual(current["handbook"]["standards"], [CASE, item, other])
                self.assertEqual((current["learning"]["used"], current["learning"]["limit"]), (3, 3))
            finally:
                lab.close()

    def test_wait_training_retry_and_review(self):
        lab = room.Lab()
        started, proceed = threading.Event(), threading.Event()
        calls, executions, reviews, knowledge = [], [], [], []

        def respond(text):
            try:
                x = json.loads(text)
            except ValueError:
                executions.append(text)
                if len(executions) == 1:
                    return {"action": "request_access", "kind": "environment",
                            "request": "需要本机查看器", "progress": "资源申请前私有记录"}
                if len(executions) == 2:
                    return {"action": "request_help", "request": "请在浏览器确认登录", "progress": "协助前私有记录"}
                draft = "甲"*4000 + "待补说明" + "乙"*4000 if len(executions) == 3 else "示例结果"
                return {"progress": "完成", "outputs": {"answer": draft},
                        "verification": dict(method="抽查", outcome="passed", evidence="抽查内容完整")}
            if "boundary_review" in x:
                return {"verdict": "allow"}
            if set(x) == {"candidates"}:
                return {"entries": []}
            if "candidates" in x:
                return {"hints": []}
            if "standards" in x:
                reviews.append(x)
                if len(reviews) == 1:
                    return {"decision":"read", "pages":[{"key":"answer", "offset":4000, "limit":4}],
                            "note":"核实原文中段"}
                if len(reviews) == 2:
                    return {"decision":"revise", "task":"需补充方案说明"}
                return {"decision":"submit", "task":"已核对方案", "role":"实测留到实施阶段"}
            if "readings" in x:
                return dict(purpose="专业岗位", concepts="核心知识", standards=[
                    dict(name=f"维度{i}", good="正例", bad="反例", check="可观察检查", source=1+i%2) for i in range(2)])
            if "goals" in x:
                return choose(x)
            data = json.loads(x["assignment"])
            calls.append((x["employee"], x["purpose"]))
            knowledge.append((x["employee"], x["purpose"], data.get("training", {})))
            if x["purpose"] == "plan":
                reports = data["direct_reports"]
                owner = {"report": reports[0]["id"]} if reports else {"vacancy": "概念设计师"}
                return {"packages": [{"owner": owner}]}
            if x["purpose"] == "review":
                return {"action":"approve"}
            return {"action":"done", "progress":"讨论完成"}

        class Gateway(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                messages = json.loads(self.rfile.read(int(self.headers["Content-Length"])))["messages"]
                result = json.dumps(respond(messages[1]["content"]))
                data = json.dumps({"choices": [{"message": {"content":result}, "finish_reason":"stop"}]}).encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        def readings(url, limit):
            if not started.is_set():
                started.set()
                proceed.wait(15)
                raise training.TrainingError("资料暂不可用")
            return fixture_doc(url, limit)

        def wait_for(predicate):
            until = time.monotonic() + 50
            while time.monotonic() < until:
                with room.LOCK:
                    state = lab.snapshot()
                if predicate(state):
                    return state
                time.sleep(.35)
            self.fail(str((calls, [(j["purpose"],j["state"]) for j in state["jobs"]],state["training"])))

        gateway = ThreadingHTTPServer(("127.0.0.1", 0), Gateway)
        threading.Thread(target=gateway.serve_forever, daemon=True).start()
        self.addCleanup(gateway.server_close)
        self.addCleanup(gateway.shutdown)
        self.addCleanup(lab.close)
        self.addCleanup(proceed.set)
        with patch.object(room, "GATEWAY", f"http://127.0.0.1:{gateway.server_port}/"), \
                patch.object(room, "load_hhh_key", return_value=""), patch.object(research,"download",readings):
            prepare_company(lab, "美术部")
            lab.speak({"text":"设计", "departments":"美术部", "harness":"off"})
            wait_for(lambda s: s["can_release"])
            reference=lab.upload(room.materials.prepare("通用参考.md","可交接资料".encode(),lab.projects_root()))
            library=lab.command("/publish-material",dict(title="规范",category="参考",material=reference["id"]))
            self.assertEqual(library["team"]["library"][0]["revision"],1)
            lab.release(dict(goal="设计", requirement="给出方案", outputs="answer",
                             materials=[reference["id"]]))
            req = wait_for(lambda s: s["requests"])["requests"][0]
            approve = dict(id=req["id"],action="fulfill")
            with room.LOCK:
                lab.command("/hire", approve)
            self.assertTrue(started.wait(15))
            position = lab.query(f"SELECT to_json(position_id) FROM role_training WHERE request_id='{req['id']}'")
            with self.assertRaises(ValueError):
                lab.appoint(req["title"], lab.people[req["actor"]]["dept"], req["actor"],
                            room.uid(), position, head=False)
            with self.assertRaises(ValueError):
                lab.api(f"/v1/hiring-requests/{req['id']}/fulfill", {}, version=req["version"])
            time.sleep(1.2)
            self.assertFalse(executions)
            self.assertEqual(len(lab.people),2)
            self.assertEqual(calls[-1], ("美术部负责人","plan"))
            proceed.set()
            wait_for(lambda s:any(t["state"]=="failed" for t in s["training"]))
            with room.LOCK:
                lab.command("/hire", approve)
            pending = wait_for(lambda s: any(j["access_kind"] for j in s["jobs"]))
            access = next(j for j in pending["jobs"] if j["access_kind"])
            self.assertEqual(access["access_kind"], "environment")
            self.assertNotIn("资源申请前私有记录", json.dumps(pending, ensure_ascii=False))
            with room.LOCK:
                after = lab.command("/iteration", dict(action="decide_access", job=access["id"],
                                    step=access["steps"], approve=True, note="已配置查看器"))
            self.assertNotIn("资源申请前私有记录", json.dumps(after, ensure_ascii=False))
            waiting = wait_for(lambda s: any(j["owner_request"] for j in s["jobs"]))
            job = next(j for j in waiting["jobs"] if j["owner_request"])
            self.assertEqual(job["state"], "waiting")
            with self.assertRaisesRegex(ValueError, "409"):
                lab.command("/operations", dict(project=lab.source, action="retry", job=job["id"], step=job["steps"]))
            self.assertNotIn("协助前私有记录", json.dumps(waiting, ensure_ascii=False))
            # The monitor works with the browser closed and only sees public requests.
            with patch.object(room, "lab", lab), ThreadingHTTPServer(("127.0.0.1", 0), room.Handler) as console:
                port = console.server_port
                console.address = f"127.0.0.1:{port}"
                threading.Thread(target=console.serve_forever, daemon=True).start()
                try:
                    cli = [sys.executable, "-X", "utf8", monitor.__file__, "--port", str(port)]
                    notice = subprocess.check_output(cli, timeout=15).decode("utf-8")
                    self.assertNotIn("协助前私有记录", notice)
                    self.assertNotIn(room.SESSION, notice)
                    pending = json.loads(notice)["pending"]
                    self.assertEqual(pending[0]["request"], "请在浏览器确认登录")
                    self.assertEqual(pending[0]["id"], job["id"])
                    self.assertEqual(pending[0]["name"], "概念设计师")
                    self.assertEqual(len(reviews), 0)
                    reply = [*cli, "reply", job["id"], str(job["steps"]), "done"]
                    self.assertEqual(json.loads(subprocess.check_output(reply, timeout=15))["id"], job["id"])
                    with self.assertRaisesRegex(RuntimeError, "409"):
                        monitor.assistance(port, dict(id=job["id"], step=job["steps"], completed=True))
                    self.assertEqual(monitor.assistance(port)["pending"], [])
                finally:
                    console.shutdown()
            state = wait_for(lambda s:any(j["self_review"] for j in s["jobs"]))
            self.assertFalse(state["requests"])
            worker = next(t for t in state["training"] if not t["leader"])
            self.assertEqual(worker["state"], "active")
            self.assertEqual(worker["attempt"], 2)
            self.assertFalse({"exam", "score"}.intersection(worker))
            self.assertEqual(len(lab.people),3)
            self.assertEqual(calls[4],("概念设计师","kickoff"))
            self.assertIn("核心知识",executions[0])
            self.assertIn(CASE["good"], executions[0])
            self.assertEqual(reviews[0]["standards"][0], CASE)
            self.assertIn("可交接资料",executions[0])
            self.assertEqual(len(state["team"]["members"]),3)
            members = {m["employee"]: m for m in state["team"]["members"]}
            self.assertEqual(set(members), set(lab.people))
            self.assertEqual(sum(m["reports_to"] is None for m in members.values()), 2)
            for m in members.values():
                if m["reports_to"]:
                    self.assertEqual(m["department_id"], members[m["reports_to"]]["department_id"])
            self.assertNotIn("待补说明", json.dumps(reviews[0], ensure_ascii=False))
            self.assertGreater(reviews[0]["evidence"]["outputs_summary"]["answer"]["omitted_bytes"], 0)
            self.assertEqual(reviews[1]["pages"][0]["text"], "待补说明")
            self.assertEqual(reviews[1]["note"], "核实原文中段")
            self.assertEqual(reviews[1]["requirements"], reviews[0]["requirements"])
            self.assertEqual(reviews[2]["evidence"]["outputs_summary"], {"answer":"示例结果"})
            self.assertNotIn("pages", reviews[2])
            self.assertNotIn("note", reviews[2])
            self.assertEqual(reviews[0]["deliverables"], ["answer"])
            self.assertIn("给出方案", reviews[0]["requirements"])
            self.assertNotIn("验收条件：", reviews[0]["requirements"])
            reviewed = next(j for j in state["jobs"] if j["self_review"])
            self.assertEqual(reviewed["task_review"], "已核对方案")
            self.assertEqual(reviewed["self_review"], ["实测留到实施阶段"])
            self.assertEqual(len(reviews), 3)
            self.assertIn("已配置查看器", executions[1])
            self.assertIn("所有者已确认完成", executions[2])
            self.assertIn("需补充方案说明", executions[3])
            self.assertEqual(len(executions), 4)
            # Finishing the first project must leave the company and the new hire intact.
            state = wait_for(lambda s:any(t["id"]==lab.root and t["state"]=="submitted" for t in s["tasks"]))
            self.assertTrue({"meeting","plan","kickoff","review"} <= {phase for _,phase,_ in knowledge})
            for person, phase, book in knowledge:
                self.assertEqual(book["concepts"], "核心知识" if person=="概念设计师" else "协作与验收·"+person, phase)
                self.assertNotIn("exam", book)
            root = next(t for t in state["tasks"] if t["id"] == lab.root)
            leaf = next(f for f in state["files"] if f["task"] == job["task_id"])
            snapshot = lab.command("/delivery", leaf)
            self.assertEqual(snapshot["checks"][0]["method"], "抽查")
            self.assertEqual(snapshot["checks"][0]["employee"], leaf["employee"])
            final = dict(task=root["id"], version=root["version"])
            lab.command("/verification", dict(**final, report=dict(method="复验", outcome="inconclusive", evidence="待补充")))
            self.assertEqual(lab.command("/delivery", final)["checks"][0]["method"], "复验")
            self.assertTrue(any(w["kind"]=="review" for w in lab.monitoring()["waits"]))
            original, cluster, team = lab.project_dir, lab.pgdata, set(lab.people)
            with room.LOCK:
                with self.assertRaisesRegex(ValueError, "验收"):
                    lab.command("/archive", {})
                first = lab.command("/review", {"expected":root["version"],"decision":"approve"})
                stage = first["team"]["stages"][0]
                self.assertEqual(first["team"]["selected_stage"], root["id"])
                issue = lab.command("/iteration", dict(action="report", task_id=root["id"], description="需要补充依据"))
                self.assertEqual(len(issue["team"]["issues"]), 1)
                lab.command("/iteration", dict(action="resolve", issue=issue["team"]["issues"][0]["id"], note="已确认范围"))
                # Advance the fixture past the normal meeting gap, without
                # changing the company's scheduling rules or the new booking.
                lab.pg("psql", "-Xqw", "-v", "ON_ERROR_STOP=1", sql="""
                    UPDATE meetings SET starts_at=starts_at-interval '10 minutes', ends_at=ends_at-interval '10 minutes'
                    WHERE ends_at<=now() AND task_id IS NOT NULL""")
                lab.command("/revision", dict(root=root["id"], expected=stage["version"], reason="补充要求",
                    goal="更新", requirement="补充方案", outputs="answer", criteria="明确", materials=[reference["id"]]))
                self.assertNotEqual(lab.root, root["id"])
            latest = wait_for(lambda s: any(t["id"]==lab.root and t["state"]=="submitted" for t in s["tasks"]))
            next_root = next(t for t in latest["tasks"] if t["id"] == lab.root)
            compared = lab.command("/delivery", dict(task=lab.root, version=next_root["version"], compare=final))
            self.assertEqual(compared["changes"], {})
            self.assertFalse(compared["checks"])
            self.assertEqual(lab.command("/delivery", final)["checks"][0]["outcome"], "inconclusive")
            with room.LOCK:
                lab.command("/review", {"expected":next_root["version"],"decision":"approve"})
                restored = lab.command("/iteration", dict(action="restore", current=lab.root, stage=root["id"],reason="复核第一阶段"))
                self.assertEqual(lab.root, root["id"])
                self.assertEqual(restored["requirement"], "给出方案")
                self.assertEqual(len(restored["team"]["stages"]), 2)
                standing = lab.command("/archive", {})
            self.assertEqual(standing["phase"], "company")
            self.assertFalse(standing["tasks"] or standing["files"] or standing["rounds"])
            self.assertEqual(standing["history"][0]["root"], root["id"])
            self.assertTrue((original / "logs" / "deliveries.json").is_file())
            self.assertEqual(lab.pgdata, cluster)
            with self.assertRaises(ValueError):
                lab.begin_project(original.name)
            with room.LOCK:
                lab.command("/speak", {"text":"新计划","project_id":"second"})
            second = wait_for(lambda s:s.get("can_release"))
            self.assertEqual(lab.pgdata, cluster)
            self.assertEqual(set(second["people"]),team)
            self.assertEqual(len(second["rounds"][0]["jobs"]),2)
            self.assertFalse(second["team"]["library"])
            self.assertEqual([m["employee"] for m in second["team"]["members"]], [lab.director])
            self.assertNotEqual(lab.project_dir, original)
            self.assertFalse(second["tasks"] or second["files"] or second["events"])
            with self.assertRaises(ValueError):
                lab.command("/delivery", final)
            self.assertTrue(all(j["purpose"]=="meeting" for j in second["jobs"]))
            self.assertEqual(len(second["training"]),3)
            self.assertEqual(lab.query("SELECT to_json(count(*)) FROM tasks WHERE parent_id IS NULL"),2)


if __name__ == "__main__":
    unittest.main()
