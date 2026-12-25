"""Offline sources, isolated snapshots, real Rust file tools and loopback recruitment."""
from email.message import Message
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
import os
from pathlib import Path
import socket
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import Mock, patch
from uuid import uuid4

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from apps.lab import room
from lab_setup import APPROACH, CASE, CASE_QUOTE, FIRST_READING, fixture_doc, lesson, prepare_company
from company import save_json, read_json
import learning
import research
import training


class ResearchTests(unittest.TestCase):
    def test_vector_search_points_to_original_not_thumbnail(self):
        page = research.Download("https://openclipart.org/search/", "text/html",
                                 b'<a href="/detail/12/bike">Bike</a><a href="/image/200px/12">Small</a>')
        with patch.object(research, "download", return_value=page):
            self.assertEqual(research.search("bike", research.OPENCLIPART), [
                dict(title="Bike", page="https://openclipart.org/detail/12/bike",
                     url="https://openclipart.org/download/12")])

    def test_bing_result_cards_and_original_images(self):
        html = """<h2><a href="https://search.test/login">Login</a></h2>
            <li class="b_algo extra"><a href="https://ref.test/">Home</a>
            <h2><a href="https://ref.test/art">Example <strong>work</strong></a></h2>
            <p>How <b>shapes</b> work</p></li>
            <a class="iusc" m="invalid"></a>
            <a class="iusc" m='{"murl":"file:///not-public","t":"Invalid"}'></a>
            <a class="iusc" m='{"t":"Scene","murl":"https://ref.test/scene.svg",
               "purl":"https://ref.test/art","turl":"https://ref.test/thumb"}'></a>"""
        page = research.Download("https://cn.bing.com/", "text/html", html.encode())
        with patch.object(research, "download", return_value=page) as fetch:
            self.assertEqual(research.search("shape", research.BING_SEARCH), [
                dict(url="https://ref.test/art", title="Example work", snippet="How shapes work")])
            self.assertEqual(research.search("shape", research.BING_IMAGES), [
                dict(url="https://ref.test/scene.svg", title="Scene", page="https://ref.test/art")])
            self.assertEqual(fetch.call_count, 2)
            page.data = b'<a href="https://search.test/help">Verify</a>'
            with self.assertRaises(research.ResearchError):
                research.search("shape", research.BING_SEARCH)

    def test_search_snippets_in_rss_and_json(self):
        snippet = "text" * 40
        rss = (f"<rss><channel><item><title>Work</title><link>https://ref.test/work</link>"
               f"<description>{snippet}</description></item></channel></rss>")
        result = dict(title="Work", url="https://ref.test/work", snippet=snippet)
        page = research.Download("https://www.bing.com/", "text/xml", rss.encode())
        with patch.object(research, "download", return_value=page):
            expected = [dict(result, snippet=snippet[:140])]
            self.assertEqual(research.search("work", research.BING_RSS), expected)
            page.data = b"<!DOCTYPE rss>" + page.data
            with self.assertRaises(research.ResearchError):
                research.search("work", research.BING_RSS)
            page.mime, page.data = "application/json", json.dumps(dict(results=[result])).encode()
            self.assertEqual(research.search("work", "https://ref.test/?q={query}"), expected)

    def test_pinned_public_https_rejects_local_and_redirects(self):
        for address in ("file:///private", "https://user:pass@site.org", "http://site.org",
                        "https://site.org:99", "https://host.local", "https://site.org/\nHost:test"):
            with self.assertRaises(research.ResearchError):
                research.public_url(address)
        for ip in ("127.0.0.1", "169.254.169.254", "192.168.1.1", "::1", "::ffff:127.0.0.1", "224.0.0.1"):
            addresses = [(socket.AF_INET, socket.SOCK_STREAM, 6, "", (addr, 443)) for addr in ("8.8.8.8", ip)]
            with patch.object(socket, "getaddrinfo", return_value=addresses), patch.object(socket, "socket") as conn:
                with self.assertRaises(research.ResearchError):
                    research.connect("test.example")
                conn.assert_not_called()
        fake = Mock()
        response = fake.getresponse.return_value
        response.status = 302
        response.getheader.return_value = "file:///secret"
        with patch.object(research, "connect", return_value=fake) as connect:
            with self.assertRaises(research.ResearchError):
                research.download("https://test.example")
            connect.assert_called_once()
            response.status, response.headers = 200, Message()
            response.headers["Content-Type"] = "text/plain; charset=utf-8"
            response.read1.side_effect = io.BytesIO(b"abcde").read1
            with self.assertRaises(research.ResearchError):
                research.download("https://test.example", 4)

    def test_textbook_download_and_text_extraction(self):
        from pypdf import PdfWriter
        from pypdf.generic import DecodedStreamObject, DictionaryObject, NameObject
        writer = PdfWriter()
        page = writer.add_blank_page(width=200, height=200)
        font = DictionaryObject({NameObject("/Type"): NameObject("/Font"),
                                 NameObject("/Subtype"): NameObject("/Type1"),
                                 NameObject("/BaseFont"): NameObject("/Helvetica")})
        page[NameObject("/Resources")] = DictionaryObject({
            NameObject("/Font"): DictionaryObject({NameObject("/F1"): font})})
        stream = DecodedStreamObject()
        stream.set_data(b"BT /F1 12 Tf 12 140 Td (Chapter One) Tj ET")
        page[NameObject("/Contents")] = stream
        pdf = io.BytesIO()
        writer.write(pdf)
        response = Mock(status=200, headers=Message())
        response.headers["Content-Type"] = "application/pdf"
        response.read1.side_effect = io.BytesIO(pdf.getvalue()).read1
        with patch.object(research, "connect") as conn:
            conn.return_value.getresponse.return_value = response
            doc = research.download("https://ref.test/book.pdf")
            self.assertIn("Chapter One", research.extract(doc)[1])

    def test_html_search_and_picture(self):
        html = (b'<a class="result__a" href="//x.test/?uddg=https%3A%2F%2Fref.test%2Fbook">Book</a>'
                b'<img alt="Scene" src="/scene.svg"><img src="file:///private.png">')
        page = research.Download("https://search.test/", "text/html", html)
        with patch.object(research, "download", return_value=page):
            self.assertEqual(research.search("topic", research.DEFAULT_SEARCH),
                             [dict(url="https://ref.test/book", title="Book")])
        self.assertEqual(research.extract(page, image_links=True)[2], research.extract(page)[2] + [
            dict(url="https://search.test/scene.svg", title="图片 Scene")])
        gallery = research.Download("https://ref.test/", "text/html", b'<img src="/scene.svg">')
        _, text, links, preview = research.extract(gallery, image_links=True)
        self.assertEqual((text, links[0]["url"], preview), ("", "https://ref.test/scene.svg", None))
        from PIL import Image
        buf = io.BytesIO()
        Image.new("RGB", (13, 15), "red").save(buf, "PNG")
        self.assertTrue(research.extract(research.Download("https://ref.test/case", "image/png", buf.getvalue()))[3])


class GraphTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.request = str(uuid4())
        self.role = dict(title="岗位甲", responsibilities="独立职责", skills_required="能力")
        self.progress = {}

    def open(self, budget=None, exe=None, key=None):
        def commit(path, data, **fields):
            save_json(path, data)
            self.progress.update(fields)
        return learning.Learning(self.root, key or self.request, self.role, exe,
                                 dict(os.environ, RUNTIME_SANDBOX_IMAGE=""), commit, budget)

    def test_management_prompt_follows_role_scope_across_resume(self):
        for scope in (None, "部门", "公司"):
            with self.subTest(scope=scope):
                key = str(uuid4())
                self.role = dict(title="美术负责人", responsibilities="设计画面")
                if scope:
                    self.role["management_scope"] = scope
                ask = Mock(return_value=dict(action="pause", reason="稍后继续"))
                for _ in range(2):
                    with self.assertRaises(learning.Paused):
                        self.open(3, key=key).run(ask)
                self.assertEqual(ask.call_count, 2)
                for call in ask.call_args_list:
                    instruction, context = call.args
                    self.assertEqual(context["role"], self.role)
                    self.assertIn("岗前培训", instruction)
                    self.assertIn("不挂载项目材料", instruction)
                    self.assertIn("上岗并接到任务后", instruction)
                    if scope is None:
                        self.assertEqual(instruction, learning.OPERATIONS)
                    else:
                        self.assertIn(scope + "负责人", instruction)
                        for topic in ("管理团队", "拆解任务", "分配任务", "验收", "反馈"):
                            self.assertIn(topic, instruction)
                        self.assertIn(learning.OPERATIONS, instruction)

    def test_recursive_reuse_resume_and_coverage(self):
        fetches = []

        def offline(url, limit):
            fetches.append(url)
            html = '<title>岗位资料</title><script>hidden</script><a href="/c">案例</a>定义要注明适用范围' + '文'*6000
            return research.Download(url, "text/html", html.encode())

        first = self.open(5)
        steps = iter([
            dict(action="fetch", goal=1, url="https://ref.test/a"),
            dict(action="discover", goal=1, title="基础", relation="理解定义",
                 quote="定义要注明适用范围", memo="核对适用条件"),
            dict(action="discover", goal=2, title="ABC", relation="前提"),
            dict(action="note", goal=3, conclusion="可复用的结论", sources=[1], complete=True),
            dict(action="discover", goal=1, title="Ａbc ", relation="复用"),
        ])
        with patch.object(research, "download", offline):
            with self.assertRaisesRegex(learning.Paused, "轮次"):
                first.run(lambda *_: next(steps))
            self.assertEqual(first.state["used"], 5)
            self.assertEqual(len(first.goals), 3)
            self.assertEqual(len(first.edges), 3)
            self.assertTrue(first.state["last"]["reused"])
            with self.assertRaises(learning.Paused):
                self.open().run(lambda *_: self.fail("retry bypassed budget"))
            resumed = self.open(10)
            with self.assertRaises(learning.InvalidAction):
                resumed.apply(dict(action="link", goal=3, target=1, relation="循环"))
            with self.assertRaises(learning.InvalidAction):
                resumed.apply(dict(action="finish", goal=1, sources=[9], conclusion="虚构"))
            self.assertEqual(resumed.apply(dict(action="recall", goal=2, query="可复用"))["matches"][0]["id"], 3)
            self.assertNotIn("hidden", resumed.apply(dict(action="read", source=1))["text"])
            self.assertIn("文", resumed.apply(dict(action="read", source=1, offset=5000))["text"])
            for url in ("https://ref.test/a#fragment", "https://ref.test/b"):
                self.assertTrue(resumed.apply(dict(action="fetch", url=url))["reused"])
            self.assertEqual(fetches, ["https://ref.test/a", "https://ref.test/b"])
            self.assertEqual(len(resumed.sources), 1)
            with self.assertRaisesRegex(learning.InvalidAction, "两份"):
                resumed.apply(dict(action="finish", conclusion="同一资料", sources=[1, 1], approach=APPROACH))
            self.assertFalse(resumed.state["finished"])
            self.assertFalse(resumed.state["revisions"])
            with patch.object(research, "download", fixture_doc):
                resumed.state["last"] = resumed.apply(dict(action="fetch", url="https://example.org/2"))
            result = resumed.run(lambda *_: dict(action="finish", conclusion="岗位研究", sources=[2],
                                                approach=APPROACH, quote=CASE_QUOTE, case=CASE))
            self.assertEqual(result["goals"][1]["conclusion"], "可复用的结论")
            self.assertEqual(result["goals"][1]["sources"], [1])
            self.assertEqual([s["id"] for s in result["sources"]], [2, 1])
            self.assertEqual(self.open().run(lambda *_: self.fail("replayed")), result)
            self.assertEqual(self.open().apply(dict(action="catalog"))["counts"]["goals"], 3)
            next((resumed.root/"materials").glob("*.bin")).write_bytes(b"tampered")
            with self.assertRaises(training.TrainingError):
                self.open().readings()
        other = self.open(key=str(uuid4()))
        self.assertFalse(other.sources)
        self.assertFalse(other.practices)
        self.assertEqual(len(other.goals), 1)
        with self.assertRaises(learning.InvalidAction):
            other.apply(dict(action="read", source=1))
        self.role = dict(title="岗位乙")
        with self.assertRaises(training.TrainingError):
            self.open()

    def test_tool_output_and_drafts_survive_restart(self):
        exe = room.build_server()
        session = self.open(exe=exe)
        steps = iter([dict(action="practice", goal=1, tool="write_file", purpose="写一份练习",
                           args=dict(path="练习/草稿.txt", content="练习成果")),
                      dict(action="pause", reason="回顾")])
        with self.assertRaisesRegex(learning.Paused, "回顾"):
            session.run(lambda *_: next(steps))
        resumed = self.open(exe=exe)
        self.assertEqual(resumed.files(), {"练习/草稿.txt":"练习成果"})
        result = resumed.apply(dict(action="practice", goal=1, tool="read_file", purpose="检查",
                                    args=dict(path="练习/草稿.txt")))
        self.assertEqual(result["result"]["content"], "练习成果")
        self.assertEqual(resumed.apply(dict(action="inspect", practice=1))["tool"], "write_file")
        for tool, args in [("write_file", dict(path="../escape", content="x")),
                           ("shell", dict(command="exit 0")), ("read_shared_file", dict(id=str(uuid4())))]:
            with self.assertRaises(learning.InvalidAction):
                resumed.apply(dict(action="practice", goal=1, tool=tool, purpose="测试", args=args))
        self.assertFalse((self.root / "escape").exists())

    def test_environment_and_resource_pause_follow_current_runtime(self):
        with patch.dict(os.environ, RUNTIME_HARNESS="codex", RUNTIME_CODEX_MODEL="test-codex",
                        RUNTIME_MODEL_KEY="private-token", RUNTIME_CODEX_HOME="private-path"):
            session = self.open()
        context = session.context()
        self.assertEqual(context["environment"]["model"], "test-codex")
        self.assertNotIn("private-", json.dumps(context))
        self.assertNotIn("shell", context["tools"])
        self.assertIn("view_image", context["tools"])
        with self.assertRaises(learning.Paused):
            session.run(lambda *_: dict(action="pause", reason="缺少环境", resource="需要隔离命令练习"))
        self.assertEqual(self.progress["learning"]["resource"], "需要隔离命令练习")
        resumed = learning.Learning(self.root, self.request, self.role, None,
                                    dict(RUNTIME_HARNESS="dsh", RUNTIME_SANDBOX_IMAGE="test"), session.commit)
        self.assertEqual(resumed.context()["environment"]["harness"], "dsh")
        self.assertIn("shell", resumed.context()["tools"])
        self.assertEqual(resumed.context()["last"]["resource"], "需要隔离命令练习")
        with self.assertRaises(learning.Paused):
            resumed.run(lambda *_: dict(action="pause", reason="自行继续研究"))
        self.assertNotIn("resource", self.progress["learning"])

    def test_visual_feedback_and_reusable_snapshot(self):
        exe = room.build_server()
        session = self.open(exe=exe)
        path = "test.svg"
        svg = '<svg xmlns="http://www.w3.org/2000/svg" width="16" height="8"><rect width="8" height="8"/></svg>'
        steps = iter([dict(action="practice", tool="write_file", purpose="制作样本", args=dict(path=path, content=svg)),
                      dict(action="practice", tool="view_image", purpose="观察局部", args=dict(path=path, crop="0,0,8,8"))])
        session.state["limit"] = 2
        with self.assertRaises(learning.TurnLimit):
            session.run(lambda *_: next(steps))
        resumed = self.open(budget=8, exe=exe)
        context = resumed.context()
        self.assertEqual(context["last"]["result"]["preview_width"], 8)
        self.assertNotIn("base64", resumed.path.read_text(encoding="utf-8"))
        self.assertFalse(training.StudyWindow(self.request).eligible(context))
        messages = []

        class Gateway(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                messages.extend(json.loads(self.rfile.read(int(self.headers["Content-Length"])))["messages"])
                answer = json.dumps(dict(action="inspect", practice=2))
                data = json.dumps({"choices":[{"message":{"content":answer},"finish_reason":"stop"}]}).encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        gateway = ThreadingHTTPServer(("127.0.0.1", 0), Gateway)
        threading.Thread(target=gateway.serve_forever, daemon=True).start()
        self.addCleanup(gateway.server_close)
        self.addCleanup(gateway.shutdown)
        env = dict(os.environ, RUNTIME_HARNESS="off", RUNTIME_MODEL="test",
                   RUNTIME_MODEL_URL=f"http://127.0.0.1:{gateway.server_port}/", RUNTIME_MODEL_KEY="")
        reply = training.model_turn(exe, env, threading.Event(), learning.OPERATIONS, context)
        self.assertNotIn(context["_png"], messages[1]["content"])
        self.assertEqual(messages[2]["content"][0]["image_url"]["url"], "data:image/png;base64,"+context["_png"])
        resumed.state["last"] = resumed.apply(reply["answer"])
        self.assertEqual(resumed.context()["_png"], context["_png"])
        with patch.object(research, "download", fixture_doc):
            for suffix in "12":
                resumed.apply(dict(action="fetch", url="https://example.org/" + suffix))
        resumed.sources[0].update(FIRST_READING)
        example = research.Download("https://ref.test/scene.svg", "image/svg+xml", svg.encode())
        with patch.object(research, "download", return_value=example):
            resumed.state["last"] = resumed.apply(dict(action="fetch", url=example.url))
        png = resumed.context()["_png"]
        self.assertTrue(png)
        self.assertNotEqual(png, context["_png"])
        self.assertEqual(resumed.state["last"]["text"], svg)
        resumed.checkpoint("查看外部案例")
        self.assertNotIn(png, resumed.path.read_text(encoding="utf-8"))
        resumed = self.open(exe=exe)
        resumed.state["last"] = resumed.apply(dict(action="read", source=3))
        self.assertEqual(resumed.context()["_png"], png)
        self.assertEqual(len(resumed.practices), 2)
        self.assertEqual(resumed.files(), {path: svg})
        finish = dict(action="finish", conclusion="归纳", sources=[3, 1], practices=[2])
        with self.assertRaisesRegex(learning.InvalidAction, "approach"):
            resumed.apply(finish)
        for ref in [dict(practice=1, path=path), dict(practice=2, path="../unknown")]:
            with self.assertRaises(learning.InvalidAction):
                resumed.apply(dict(finish, approach=dict(APPROACH, reuse=[ref])))
        self.assertFalse(resumed.state["finished"])
        approach = dict(APPROACH, feedback="局部预览呈黑色", reuse=[dict(practice=2, path=path)])
        case = dict(source=3, name="形状辨识", good="实见左半黑色与右半留白形成清晰边界",
                    bad="推演两侧同色会丢失边界", check="缩小后检查轮廓是否仍可分辨")
        docs = resumed.run(lambda *_: dict(finish, approach=approach, case=case))
        self.assertEqual(docs["approach"], dict(approach, practices=[2]))
        self.assertNotIn(context["_png"], json.dumps(docs))
        book = training.build_handbook(self.role, docs, lambda i, m: lesson(None, {}, None, i, m)["answer"], {}.update)
        self.assertEqual(book["standards"][0], case)
        self.assertEqual(book["approach"]["reuse"], approach["reuse"])
        self.assertEqual(book["approach"]["practices"], [2])

    def test_invalid_reply_gives_feedback_without_bypassing_the_turn_limit(self):
        session = self.open(2)
        ask = Mock(side_effect=[None, dict(action="pause", reason="已纠正格式")])
        with self.assertRaisesRegex(learning.Paused, "已纠正格式"):
            session.run(ask)
        feedback = ask.call_args_list[1].args[1]
        self.assertIn("本轮未执行", feedback["last"]["error"])
        self.assertIsNone(session.state["history"][0]["action"])
        self.assertEqual(session.state["used"], 2)
        with self.assertRaises(learning.TurnLimit):
            self.open(2).run(ask)
        self.assertEqual(ask.call_count, 2)

        repeated = self.open(4, key=str(uuid4()))
        with self.assertRaisesRegex(learning.Paused, "连续三轮回复格式无效"):
            repeated.run(lambda *_: None)
        self.assertEqual(repeated.state["used"], 3)

    def test_search_reuse_block_repetition_and_no_fake_evidence(self):
        session = self.open()
        with patch.object(research, "search", return_value=[dict(url="https://ref.test/", title="结果")]) as search:
            with self.assertRaisesRegex(learning.Paused, "重复"):
                session.run(lambda *_: dict(action="search", query="同一查询"))
            search.assert_called_once()
        self.assertFalse(session.sources)
        self.assertFalse(session.state["finished"])
        with self.assertRaises(learning.InvalidAction):
            session.apply(dict(action="finish", sources=[], conclusion="未读原文"))

    def test_web_and_image_results_have_separate_ranks_and_fetch_recovery(self):
        session = self.open()
        session.env.pop("LAB_STUDY_SEARCH", None)
        web = [dict(title="工具介绍", url="https://intro.test/", snippet="文字介绍")]
        images = [dict(title="作品一", url="https://one.test/1.png", page="https://ref.test/a"),
                  dict(title="作品二", url="https://two.test/2.png")]
        with patch.object(research, "search", side_effect=[web, images]) as search:
            query = dict(action="search", query="人物 自行车")
            self.assertIn("偏题", session.apply(query)["notice"])
            self.assertEqual(search.call_args.args[1], research.BING_SEARCH)
            found = session.apply(dict(query, kind="images"))
            self.assertEqual(search.call_args.args[1], research.BING_IMAGES)
            self.assertEqual(found["results"][0], dict(rank=1, title="作品一", host="one.test"))
            self.assertEqual(session.apply(dict(query, kind="images"))["same_as"], 2)
            self.assertEqual(session.apply(dict(action="results", search=2))["results"], images)
        with patch.object(research, "download", side_effect=research.ResearchError("连接失败")) as download:
            failed = session.apply(dict(action="fetch", search=2, rank=1))
        self.assertEqual(download.call_args.args[0], images[0]["url"])
        self.assertEqual(failed["alternatives"], [dict(rank=2, title="作品二")])
        challenge = research.Download("https://one.test/captcha/", "text/html", b"<title>challenge</title>")
        with patch.object(research, "download", return_value=challenge):
            refused = session.apply(dict(action="fetch", search=2, rank=1))
            self.assertIn("未返回图片", refused["error"])
            with self.assertRaisesRegex(research.ResearchError, "验证页"):
                session.apply(dict(action="fetch", url=challenge.url))
        self.assertFalse(session.sources)

    def test_same_search_hits_warn_without_stopping_new_queries(self):
        session = self.open(4)
        queries = iter(["构图 例子", "构图 技法", "构图 分析", "构图 案例"])
        hits = [dict(title="构图", url="https://ref.test/")]
        with patch.object(research, "search", return_value=hits), self.assertRaises(learning.TurnLimit):
            session.run(lambda *_: dict(action="search", query=next(queries)))
        self.assertIn("换首词", session.state["last"]["notice"])
        self.assertEqual(session.state["history"][-1]["repeat_of"], 3)

    def test_failed_downloads_suggest_untried_hits_and_pause_a_loop_without_losing_sources(self):
        session = self.open(12)
        hits = [dict(title=f"资料{i}", url=f"https://example.org/{i}") for i in range(1, 5)]
        with patch.object(research, "search", return_value=hits), patch.object(research, "download", fixture_doc):
            session.apply(dict(action="search", query="案例"))
            session.apply(dict(action="fetch", search=1, rank=1))
        session.sources[0].update(FIRST_READING)
        ranks = iter([2, 3, 2, 3, 2])
        ask = Mock(side_effect=lambda *_: dict(action="fetch", search=1, rank=next(ranks)))
        with patch.object(research, "download", side_effect=research.ResearchError("HTTP 403")), \
                self.assertRaisesRegex(learning.Paused, "重复取回失败"):
            session.run(ask)
        third = ask.call_args_list[2].args[1]
        self.assertEqual(third["last"]["alternatives"], [dict(rank=4, title="资料4")])
        self.assertEqual([r["failed_rank"] for r in third["recent"]], [2, 3])
        resumed = self.open()
        self.assertEqual(resumed.state["used"], 5)
        self.assertEqual(len(resumed.sources), 1)
        actions = iter([dict(action="fetch", search=1, rank=2),
                        dict(action="finish", conclusion="已取得原文", sources=[1, 2], approach=APPROACH,
                             quote=CASE_QUOTE, case=CASE)])
        with patch.object(research, "download", fixture_doc):
            self.assertEqual(len(resumed.run(lambda *_: next(actions))["sources"]), 2)
        self.assertEqual(resumed.state["used"], 7)

    def test_search_landing_challenges_and_titles_cannot_be_originals(self):
        study = self.open()
        for url, html in (("https://www.bing.com/search?q=x", "<title>查询结果</title>网页"),
                          ("https://ref.test/check", "<title>百度安全验证</title>请验证"),
                          ("https://ref.test/empty", "<title>空白页面</title><script>code</script>")):
            with self.subTest(url=url), patch.object(research, "download", return_value=research.Download(
                    url, "text/html", html.encode())), self.assertRaises(research.ResearchError):
                study.apply(dict(action="fetch", url="https://ref.test/start"))
        self.assertFalse(study.sources)

    def test_only_shown_originals_count_after_budget_resume(self):
        study = self.open(3)
        finish = dict(action="finish", conclusion="总结", sources=[1, 2], approach=APPROACH)
        steps = iter([dict(action="fetch", url="https://example.org/1", link_offset=0),
                      dict(action="fetch", url="https://example.org/2"), dict(finish, quote=CASE_QUOTE, case=CASE)])
        with patch.object(research, "download", fixture_doc), self.assertRaisesRegex(learning.TurnLimit, "还缺 1 份"):
            study.run(lambda *_: next(steps))
        resumed = self.open(5)
        self.assertIn("资料 1 尚未展示", resumed.state["last"]["error"])
        self.assertIn("还缺 1 份", resumed.context()["pending"][0])
        self.assertFalse(resumed.state["finished"])
        resumed.apply(dict(action="read", source=1, offset=10000))
        with self.assertRaisesRegex(learning.InvalidAction, "尚未展示"):
            resumed.apply(finish)
        steps = iter([dict(action="read", source=1), dict(finish, **FIRST_READING)])
        self.assertEqual(len(resumed.run(lambda *_: next(steps))["sources"]), 2)
        self.assertEqual(resumed.state["used"], 5)
        resumed.sources[1].pop("case")
        resumed.checkpoint("旧档误记为已完成")
        with self.assertRaises(learning.TurnLimit):
            self.open().run(lambda *_: self.fail("未追加预算"))
        self.assertFalse(self.open().state["finished"])

    def test_alternating_reviews_warn_then_pause_and_allow_new_work(self):
        session = self.open(9)
        recall = dict(action="recall", goal=1)
        inspect = dict(action="inspect", practice=1)
        steps = iter([dict(action="practice", tool="list_files", purpose="检查工作区"),
                      dict(recall, memo="目录为空", next="研究案例"), inspect,
                      dict(recall, query="不存在"), inspect, recall])
        seen = []

        def ask(_, material):
            seen.append(material)
            return next(steps)

        with patch.object(learning, "practice", return_value=({}, {"files":[]})), self.assertRaisesRegex(
                learning.Paused, "重复查阅"):
            session.run(ask)
        self.assertEqual(seen[2]["practices"][0]["memo"], "目录为空")
        self.assertEqual(seen[2]["next"], "研究案例")
        self.assertIn("第 2 轮", seen[4]["last"]["notice"])
        self.assertEqual(seen[5]["recent"][-1]["practice"], 1)
        self.assertEqual(session.state["used"], 6)
        self.assertTrue(session.state["history"][-1]["blocked"])
        resumed = self.open()
        steps = iter([recall, dict(action="note", conclusion="保存新的判断", complete=False), recall])
        with self.assertRaises(learning.TurnLimit):
            resumed.run(lambda *_: next(steps))
        self.assertEqual(resumed.state["last"]["goal"]["conclusion"], "保存新的判断")
        self.assertNotIn("repeat_of", resumed.state["history"][-1])

    def test_duplicate_hits_can_be_inspected_or_fetched_directly_after_resume(self):
        hits = [dict(title=f"标题{i}", url=f"https://ref.test/{'a' * 80}/{i}") for i in (1, 2)]
        session = self.open(2)
        queries = iter(["查询甲", "查询乙"])
        with patch.object(research, "search", return_value=hits) as search:
            with self.assertRaises(learning.TurnLimit):
                session.run(lambda *_: dict(action="search", query=next(queries)))
            self.assertEqual(search.call_count, 2)
        resumed = self.open(5)
        context = resumed.context()
        summary = context["last"]
        self.assertEqual((summary["search"], summary["same_as"]), (2, 1))
        self.assertEqual(summary["matches"], [["标题1", "ref.test"], ["标题2", "ref.test"]])
        self.assertNotIn("results", summary)
        self.assertNotIn(hits[0]["url"], json.dumps(context))
        self.assertEqual([h["search"] for h in context["recent"]], [1, 2])
        self.assertEqual(context["recent"][0]["query"], "查询甲")
        self.assertNotIn("query", context["recent"][1])
        with patch.object(research, "search") as search, patch.object(research, "download") as download:
            self.assertTrue(resumed.apply(dict(action="search", query=" 查询乙 "))["reused"])
            self.assertEqual(resumed.apply(dict(action="results", search=2))["results"], hits)
            self.assertEqual(resumed.apply(dict(action="catalog", offset=1))["searches"],
                             [dict(search=2, goal=1, query="查询乙")])
            self.assertFalse(resumed.sources)
            with self.assertRaisesRegex(learning.InvalidAction, "sources.*暂无"):
                resumed.apply(dict(action="finish", sources=[1], conclusion="还没取得原文"))
            for args in (dict(search=True, rank=1), dict(search=1, rank=0), dict(search=1, rank=3),
                         dict(search=2), dict(search=1, rank=1, url=hits[1]["url"])):
                with self.assertRaises(learning.InvalidAction):
                    resumed.apply(dict(action="fetch", **args))
            with self.assertRaises(learning.InvalidAction):
                self.open(key=str(uuid4())).apply(dict(action="results", search=1))
            search.assert_not_called()
            download.assert_not_called()
            download.return_value = research.Download(hits[1]["url"], "text/plain", b"reference")
            doc = resumed.apply(dict(action="fetch", search=2, rank=2))
            self.assertEqual((doc["source"], doc["url"], doc["text"]), (1, hits[1]["url"], "reference"))
            self.assertEqual(download.call_args.args[0], hits[1]["url"])
            self.assertTrue(resumed.apply(dict(action="fetch", url=hits[1]["url"]))["reused"])
            download.assert_called_once()
            self.assertEqual(resumed.goals[0]["consulted"], [1])
        self.assertEqual(resumed.state["searches"][1]["results"], hits)

    def test_exact_ordered_matches_only_and_legacy_search_index(self):
        session = self.open()
        hits = [dict(title=f"标题{i}", url=f"https://ref.test/{i}") for i in (1, 2)]
        session.state["searches"].append(dict(goal=1, query="旧查询", results=hits))
        session.checkpoint("旧版存档")
        resumed = self.open()
        renamed = [dict(hit, title="新标题") for hit in hits]
        with patch.object(research, "search", side_effect=[hits[::-1], renamed, hits]):
            self.assertEqual(resumed.apply(dict(action="search", query="倒序"))["results"], hits[::-1])
            self.assertEqual(resumed.apply(dict(action="search", query="改名"))["results"], renamed)
            self.assertEqual(resumed.apply(dict(action="search", query="另一个词"))["same_as"], 1)
            self.assertEqual(resumed.apply(dict(action="results", search=1))["results"], hits)
        resumed.state["searches"][0]["results"][0]["url"] = "file:///private"
        with patch.object(research, "download") as download, self.assertRaises(research.ResearchError):
            resumed.apply(dict(action="fetch", search=1, rank=1))
        download.assert_not_called()

    def test_reading_progress_survives_resume_without_hiding_gaps_or_explicit_rereads(self):
        study = self.open()
        url = "https://ref.test/long"
        doc = research.Download(url, "text/plain", ("甲"*5000+"乙"*5000+"丙"*20).encode())
        with patch.object(research, "download", return_value=doc) as download:
            first = study.apply(dict(action="fetch", url=url))
            self.assertEqual(first["next_offset"], 5000)
            self.assertEqual(first["text"], "甲"*5000)
            tail = study.apply(dict(action="read", source=1, offset=10000))
            self.assertEqual(tail["text"], "丙"*20)
            self.assertEqual(tail["next_offset"], 5000)
            study.checkpoint("续读")
            study = self.open()
            cursor = study.context()["sources"][0]["next_offset"]
            self.assertEqual(cursor, 5000)
            repeated = study.apply(dict(action="fetch", url=url))
            self.assertNotIn("text", repeated)
            self.assertEqual(study.apply(repeated["read"])["text"], first["text"])
            self.assertEqual(study.apply(dict(action="fetch", url=url, offset=0))["text"], first["text"])
            middle = study.apply(dict(action="read", source=1, offset=cursor))
            self.assertEqual(middle["text"], "乙"*5000)
            self.assertIsNone(middle["next_offset"])
            self.assertEqual(study.sources[0]["shown"], [[0, 10020]])
            self.assertEqual(download.call_count, 1)
            for offset in (None, -1, False, "0"):
                with self.assertRaises(learning.InvalidAction):
                    study.apply(dict(action="read", source=1, offset=offset))

    def test_optional_notes_and_separate_link_pages_do_not_replace_evidence(self):
        study = self.open(3)
        url = "https://ref.test/links"
        html = "内容" + "".join(f'<a href="/{i}">参考{i}</a>' for i in range(12))
        doc = research.Download(url, "text/html", html.encode())
        steps = iter([dict(action="fetch", url=url),
                      dict(action="read", source=1, offset=0, memo="有待核对原文。"),
                      dict(action="read", source=1, link_offset=10, memo="太长"*100)])
        with patch.object(research, "download", return_value=doc), self.assertRaises(learning.TurnLimit):
            study.run(lambda *_: next(steps))
        study = self.open(6)
        self.assertEqual(study.context()["sources"][0]["memo"], "有待核对原文。")
        self.assertNotIn("text", study.state["last"])
        self.assertEqual(len(study.state["last"]["links"]), 2)
        text = study.apply(dict(action="read", source=1, offset=0))
        self.assertNotIn("links", text)
        both = study.apply(dict(action="read", source=1, offset=0, link_offset=0))
        self.assertEqual(text["text"], both["text"])
        self.assertEqual(len(both["links"]), 10)
        self.assertEqual(study.readings(), dict(goals=[], sources=[]))
        self.assertEqual(self.open(key=str(uuid4())).context()["sources"], [])
        # Old archives contain no page ranges. Do not invent one on resume.
        del study.sources[0]["shown"]
        self.assertNotIn("next_offset", study.context()["sources"][0])
        self.assertEqual(study.apply(dict(action="fetch", url=url))["text"], text["text"])

    def test_quote_requires_a_contiguous_excerpt_on_the_current_page(self):
        study = self.open()
        url = "https://ref.test/guide"
        html = ("<title>项目交接质量标准</title><p>周四交接   周五复核</p>" + "文" * learning.CHUNK +
                "<p>交接双方签字确认</p>")
        with patch.object(research, "download", return_value=research.Download(url, "text/html", html.encode())):
            study.state["last"] = study.apply(dict(action="fetch", url=url))
        for excerpt in ("项目交接质量标准", "周四交接", "周四交接复核", "交接双方签字确认", "文" * 101):
            with self.subTest(excerpt=excerpt), self.assertRaisesRegex(learning.InvalidAction, "quote"):
                study.record_quote(excerpt)
        self.assertNotIn("quote", study.sources[0])
        study.record_quote("周四交接\n周五复核")
        self.assertEqual(study.sources[0]["quote"], "周四交接 周五复核")
        study.state["last"] = study.apply(dict(action="read", source=1, link_offset=0))
        with self.assertRaisesRegex(learning.InvalidAction, "quote"):
            study.record_quote("周四交接 周五复核")
        study.state["last"] = study.apply(dict(action="read", source=1, offset=learning.CHUNK))
        study.record_quote("交接双方签字确认")
        self.assertEqual(study.sources[0]["quote_offset"], learning.CHUNK)

    def test_text_requires_both_quote_and_observation_for_each_citation(self):
        study = self.open(3)
        finish = dict(action="finish", conclusion="比较交接与复核的时限", sources=[1, 2], approach=APPROACH)
        steps = iter([dict(action="fetch", url="https://example.org/1"),
                      dict(action="fetch", url="https://example.org/2", memo=FIRST_READING["memo"]),
                      dict(finish, case=CASE)])
        with patch.object(research, "download", fixture_doc), self.assertRaises(learning.TurnLimit):
            study.run(lambda *_: next(steps))
        resumed = self.open(6)
        self.assertIn("资料 1 缺阅读记录", resumed.state["last"]["error"])
        self.assertFalse(any(s["studied"] for s in resumed.context()["sources"]))
        resumed.state["last"] = resumed.apply(dict(action="read", source=1))
        with self.assertRaisesRegex(learning.InvalidAction, "quote"):
            resumed.record_quote(CASE_QUOTE)
        resumed.record_quote(FIRST_READING["quote"])
        with self.assertRaisesRegex(learning.InvalidAction, "资料 2 缺阅读记录"):
            resumed.apply(finish)
        resumed.sources[0].pop("memo")
        self.assertFalse(resumed.context()["sources"][0]["studied"])
        steps = iter([dict(action="read", source=1), dict(action="read", source=2, **FIRST_READING),
                      dict(finish, quote=CASE_QUOTE)])
        docs = resumed.run(lambda *_: next(steps))
        self.assertEqual(len(docs["sources"]), 2)
        self.assertTrue(all(s["studied"] for s in self.open().context()["sources"]))
        self.assertEqual(resumed.state["used"], 6)

    def test_learner_can_request_a_fresh_turn_without_bypassing_repetition_checks(self):
        study = self.open(4)
        study.env.update(RUNTIME_HARNESS="codex", RUNTIME_CODEX_HOME="company")
        seen = []

        def ask(instructions, material):
            self.assertIn("fresh:true", instructions)
            seen.append(material.get("_fresh"))
            return dict(action="catalog", fresh=len(seen) == 1, memo=str(len(seen)))

        with self.assertRaisesRegex(learning.Paused, "重复"):
            study.run(ask)
        self.assertEqual(seen, [None, True, None])

    def test_case_needs_a_displayed_page_and_follows_its_citation_across_resume(self):
        study = self.open(5)
        finish = dict(action="finish", conclusion="只掌握了工具说明", sources=[1, 2], approach=APPROACH)
        steps = iter([dict(action="fetch", url="https://example.org/1"),
                      dict(action="fetch", url="https://example.org/2", **FIRST_READING),
                      finish, dict(action="read", source=2, offset=3),
                      dict(action="fetch", url="https://example.org/3", quote=CASE_QUOTE, case=CASE)])
        seen = []

        def ask(_, material):
            seen.append(material)
            return next(steps)

        with patch.object(research, "download", fixture_doc), self.assertRaises(learning.TurnLimit):
            study.run(ask)
        self.assertIn("好坏对比", seen[3]["last"]["error"])
        self.assertFalse(study.state["finished"])
        self.assertFalse(study.goals[0]["conclusion"])
        resumed = self.open(6)
        self.assertEqual(resumed.context()["sources"][1]["case"]["offset"], 3)
        with self.assertRaisesRegex(learning.InvalidAction, "刚读"):
            resumed.record_case(CASE)  # The last page was from source 3.
        with self.assertRaisesRegex(learning.InvalidAction, "差异"):
            resumed.record_case(dict(CASE, source=3, bad=CASE["good"]))
        with self.assertRaisesRegex(learning.InvalidAction, "好坏对比"):
            resumed.apply(dict(finish, sources=[1, 3]))
        resumed.state["last"] = resumed.apply(dict(action="read", source=2, link_offset=0))
        with self.assertRaisesRegex(learning.InvalidAction, "刚读"):
            resumed.record_case(CASE)
        result = resumed.run(lambda *_: dict(finish, conclusion="能判断交接记录中的责任缺口"))
        self.assertEqual(result["sources"][1]["case"]["good"], CASE["good"])
        self.assertEqual(resumed.state["used"], 6)

    def test_handbook_has_one_full_note_per_goal_and_only_cited_material(self):
        study = self.open()
        ending = "未做工具实践，尚未在真实项目中验证。"
        conclusion = "论" * 1_050 + ending
        with patch.object(research, "download", fixture_doc):
            for suffix in "1234":
                study.apply(dict(action="fetch", url="https://example.org/" + suffix))
        study.sources[0].update(quote=FIRST_READING["quote"], memo="个人摘记，仍需核对")
        study.sources[2].update(quote=CASE_QUOTE, memo="留意复核期限")
        study.sources[3]["memo"] = "未引用的摘记"
        for i in range(4):
            study.apply(dict(action="discover", title=f"目标{i}", relation="同一依据"))
            study.apply(dict(action="note", goal=i+2, conclusion=f"结论{i}", sources=[2], complete=i > 0))
        with patch.object(learning, "practice", return_value=({}, {"content":"练习私有输出"})):
            study.apply(dict(action="practice", tool="list_files", purpose="检索练习"))
        study.state["last"] = study.apply(dict(action="read", source=2))
        result = study.run(lambda *_: dict(action="finish", sources=[1, 2, 3], approach=APPROACH,
                                          conclusion=conclusion, practices=[1], quote=CASE_QUOTE, case=CASE))
        data = json.dumps(result, ensure_ascii=False)
        self.assertEqual(data.count(conclusion), 1)
        self.assertEqual(len(result["goals"]), 5)
        self.assertFalse(result["goals"][1]["complete"])
        self.assertEqual(result["goals"][0]["practices"], [1])
        self.assertEqual(result["goals"][0]["sources"], [1, 2, 3])
        self.assertEqual(result["sources"][0]["memo"], "个人摘记，仍需核对")
        self.assertEqual(len(result["sources"]), 3)
        for private in ("未引用的摘记", "岗位说明和练习案例", "练习私有输出", "https://"):
            self.assertNotIn(private, data)
        self.assertEqual(self.open().readings(), result)

    def test_incomplete_finish_can_be_revised_in_budget_and_old_archive_reopens(self):
        study = self.open(4)
        with patch.object(research, "download", fixture_doc):
            study.apply(dict(action="fetch", url="https://example.org/1"))
            study.sources[0].update(FIRST_READING)
            study.apply(dict(action="note", goal=1, conclusion="旧结论", sources=[1], complete=False))
            study.state["last"] = study.apply(dict(action="fetch", url="https://example.org/2"))
        steps = iter([dict(action="finish", conclusion="暂缺", sources=[2], approach=APPROACH, quote=CASE_QUOTE, case=CASE),
                      dict(action="finish", conclusion="已补齐", sources=[1, 2], approach=APPROACH)])
        seen = []

        def ask(_, material):
            seen.append(material)
            return next(steps)

        result = study.run(ask)
        self.assertIn("两份", seen[1]["last"]["error"])
        self.assertEqual(seen[1]["goals"][0]["conclusion"], "旧结论")
        self.assertEqual(result["goals"][0]["conclusion"], "已补齐")
        self.assertEqual(len(study.state["revisions"]), 1)
        self.assertEqual(study.state["used"], 2)
        study.state.pop("handbook_goals", None)
        study.goals[0]["sources"] = [1]
        study.checkpoint("旧档误记为已完成")
        resumed = self.open()
        with self.assertRaisesRegex(learning.Paused, "待补充"):
            resumed.run(lambda *_: dict(action="pause", reason="待补充"))
        self.assertFalse(self.open().state["finished"])
        self.assertEqual(self.open().goals[0]["conclusion"], "已补齐")

    def test_long_handoff_can_select_complete_goals_without_truncating_or_losing_records(self):
        study = self.open()
        with patch.object(research, "download", fixture_doc):
            for suffix in "123":
                study.apply(dict(action="fetch", url="https://example.org/" + suffix))
        study.sources[0].update(FIRST_READING)
        study.sources[2].update(quote=CASE_QUOTE, memo="复核时间应明确")
        study.apply(dict(action="discover", title="长记录", relation="补充"))
        study.apply(dict(action="note", goal=2, conclusion="长"*3000, sources=[3], complete=True))
        study.apply(dict(action="discover", title="短记录", relation="补充"))
        study.apply(dict(action="note", goal=3, conclusion="短结论", sources=[2], complete=True))
        study.state["last"] = study.apply(dict(action="read", source=2))
        study.record_quote(CASE_QUOTE)
        study.record_case(CASE)
        action = dict(action="finish", conclusion="总述", sources=[1], approach=APPROACH)
        with patch.object(learning, "MAX_READINGS_CHARS", 1024):
            with self.assertRaisesRegex(learning.InvalidAction, "include_goals"):
                study.apply(action)
            with self.assertRaisesRegex(learning.InvalidAction, "两份"):
                study.apply(dict(action, include_goals=[]))
            self.assertFalse(study.state["finished"])
            result = study.run(lambda *_: dict(action, include_goals=[3]))
        self.assertEqual([g["id"] for g in result["goals"]], [1, 3])
        self.assertEqual([s["id"] for s in result["sources"]], [1, 2])
        self.assertEqual(self.open().readings(), result)
        self.assertEqual(self.open().goals[1]["conclusion"], "长"*3000)

    def test_prompt_history_omits_internal_fields_without_weakening_gates(self):
        session = self.open(2)
        self.assertNotIn("finish_requires", session.context())
        with self.assertRaises(learning.TurnLimit):
            session.run(lambda *_: dict(action="finish", practices=[1], conclusion="尚未实践"))
        loaded = self.open(3)
        history = loaded.state["history"]
        self.assertTrue(all(h["key"] and h["time"] for h in history))
        recent = loaded.context()["recent"]
        self.assertTrue(all("key" not in h and "time" not in h for h in recent))
        self.assertIn("practices", recent[0]["error"])
        self.assertEqual([h["step"] for h in recent], [1, 2])
        self.assertLess(len(json.dumps(recent, ensure_ascii=False)), len(json.dumps(history, ensure_ascii=False)))
        with self.assertRaisesRegex(learning.Paused, "重复"):
            loaded.run(lambda *_: dict(action="finish", practices=[1], conclusion="尚未实践"))
        self.assertFalse(loaded.state["finished"])
        self.assertEqual(loaded.state["used"], 3)


class RecruitmentTrainingTests(unittest.TestCase):
    def test_concept_hire_pause_budget_and_appointment(self):
        role = dict(role_title="记录员", responsibilities="核对决定", skills_required="归纳",
                    reason="需要独立复核")
        calls = []

        class Gateway(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                data = json.loads(payload["messages"][1]["content"])
                assignment = json.loads(data["assignment"])
                calls.append(assignment)
                answer = (dict(action="done", progress="公开回复") if assignment["recruitment"]["pending"]
                          else dict(action="request_hire", role=role))
                body = json.dumps({"choices": [{"message":{"content":json.dumps(answer)}, "finish_reason":"stop"}]}).encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        lab = room.Lab()
        gateway = ThreadingHTTPServer(("127.0.0.1",0), Gateway)
        threading.Thread(target=gateway.serve_forever,daemon=True).start()
        self.addCleanup(gateway.server_close)
        self.addCleanup(gateway.shutdown)
        started, proceed = threading.Event(), threading.Event()
        seen = []

        def teach(exe, env, stop, instruction, material):
            seen.append(material["role"])
            if not started.is_set():
                started.set()
                proceed.wait(15)
            return lesson(exe, env, stop, instruction, material)

        def wait_for(predicate):
            until = time.monotonic()+35
            while time.monotonic() < until:
                with room.LOCK:
                    state = lab.snapshot()
                if predicate(state):
                    return state
                time.sleep(.2)
            self.fail(str(state["training"]))

        with tempfile.TemporaryDirectory() as base, patch.dict(os.environ, {"AI_COMPANY_PROJECTS_ROOT":base}), \
                patch.object(room, "GATEWAY", f"http://127.0.0.1:{gateway.server_port}/"), \
                patch.object(room, "load_hhh_key", return_value=""), \
                patch.object(training, "model_turn", teach), patch.object(research, "download", fixture_doc):
            try:
                prepare_company(lab, "事务部")
                actor = lab.leaders()[1]
                onboarding = lab.onboarding
                lab.command("/consult", dict(text="了解需求", recipients=[actor]))
                self.assertIs(lab.onboarding, onboarding)
                state = wait_for(lambda s:s["requests"] and s["consultations"][0]["response"])
                self.assertEqual(len(calls), 2)
                self.assertEqual(state["consultations"][0]["response"], "公开回复")
                self.assertFalse(state["tasks"])
                req, = state["requests"]
                self.assertEqual((req["origin"],req["dept"]), ("concept",lab.people[actor]["dept"]))
                self.assertEqual(req["responsibilities"], role["responsibilities"])
                self.assertFalse(started.is_set())
                with self.assertRaises(ValueError):
                    lab.api(f"/v1/hiring-requests/{req['id']}/fulfill", {}, version=1)
                key = req["id"]
                again = dict(id=key, action="fulfill")
                lab.onboarding.env["LAB_LEARNING_TURNS"] = "2"
                with room.LOCK:
                    lab.command("/hire", again)
                self.assertTrue(started.wait(10))
                with room.LOCK:
                    lab.command("/hire", dict(id=key,action="pause"))
                proceed.set()
                def paused(state):
                    return any(r["id"]==key and r["state"]=="paused" for r in state["training"])
                wait_for(paused)
                self.assertEqual(len(lab.people), 2)
                with room.LOCK:
                    lab.command("/hire", again)
                wait_for(paused)
                self.assertEqual(lab.onboarding.records[key]["learning"]["used"], 2)
                folder = lab.company_dir / "training" / key
                self.assertEqual(len(read_json(folder/"graph.json")["sources"]), 1)
                self.assertFalse((lab.project_dir / "training").exists())
                with room.LOCK:
                    lab.close()
                    lab.command("/open-company", dict(company_id=state["company_id"]))
                    self.assertEqual(lab.onboarding.records[key]["state"], "paused")
                    lab.command("/hire", dict(again,extra=2))
                result = wait_for(lambda s:len(s["people"])==3 and not s["requests"])
                record = lab.onboarding.records[key]
                self.assertEqual(record["state"], "active")
                self.assertEqual(record["learning"]["practices"], 0)
                self.assertEqual(record["handbook"]["concepts"], "协作与验收·记录员")
                self.assertFalse({"exam", "score"}.intersection(record))
                worker = record["employment"]
                approach = lab.query(f"SELECT handbook->'approach' FROM current_handbooks WHERE employment_id='{worker}'")
                self.assertEqual(approach, dict(APPROACH, practices=[], basis="未引用练习，方法待验证"))
                self.assertEqual(result["people"][worker]["dept"], req["dept"])
                self.assertNotIn(worker, [member["employee"] for member in result["team"]["members"]])
                self.assertTrue(all(r["responsibilities"]=="核对决定" and r["skills_required"]=="归纳" for r in seen))
                self.assertEqual(read_json(folder/"graph.json")["used"], 4)
                self.assertEqual(len(list((folder/"materials").glob("*.bin"))), 2)
                inherited = lab.query(f"""SELECT json_build_object(
                    'imported', r.knowledge_imported_at IS NOT NULL,
                    'conclusions', (SELECT count(*) FROM memory_entries m WHERE m.agent_id=e.agent_id
                        AND m.layer='knowledge' AND m.content='结合资料理解岗位职责'),
                    'materials', (SELECT count(*) FROM training_records s WHERE s.agent_id=e.agent_id
                        AND s.request_id=r.request_id AND s.kind='material'))
                    FROM role_training r JOIN employments e ON e.id=r.employment_id
                    WHERE r.request_id='{key}' AND e.id='{worker}'""")
                self.assertEqual(inherited, dict(imported=True, conclusions=1, materials=2))
            finally:
                proceed.set()
                lab.close()


if __name__ == "__main__":
    unittest.main()
