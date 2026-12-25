"""Check search yield across interleaved actions and saved training sessions."""
import tempfile
import unittest
from unittest.mock import Mock, patch
from uuid import uuid4

from apps.lab import learning, research


class SearchProgressTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.args = (tmp.name, str(uuid4()), {"title": "研究员"}, None, {},
                     lambda path, data, **kw: learning.save_json(path, data))
        self.study = learning.Learning(*self.args)

    def run_steps(self, *actions):
        self.study.state["limit"] = self.study.state["used"] + len(actions)
        with self.assertRaises(learning.TurnLimit):
            self.study.run(Mock(side_effect=actions))

    def test_empty_query_reuse_and_interleaved_lookups_do_not_hide_stall(self):
        def query(term, kind="web"):
            return dict(action="search", query=term, kind=kind)

        with patch.object(research, "search", side_effect=research.NoResults("无匹配")) as search:
            self.run_steps(query("Case Study"), dict(action="catalog"))
            self.study = learning.Learning(*self.args)
            self.run_steps(query(" case   study "))
            self.assertIn("未重复访问", self.study.state["last"]["error"])
            self.assertIn("2 次搜索", self.study.context()["pending"][0])
            self.run_steps(query("案例"), dict(action="recall"), query("案例分析"), query("再换尾词"))
            self.assertTrue(self.study.state["last"]["needs_reading"])
            self.assertEqual(search.call_count, 3)
            self.run_steps(query("Case Study", "images"))
            self.assertEqual(search.call_args.args[1], research.BING_IMAGES)

    def test_new_original_resets_guidance_but_rereading_does_not(self):
        def article(url, limit):
            return research.Download(url, "text/plain", ("具体可读的正文" + url[-1]).encode())

        note = dict(quote="具体可读的正文", memo="记录细节")
        with patch.object(research, "download", article), \
                patch.object(research, "search", side_effect=research.NoResults("无匹配")):
            self.run_steps(dict(action="fetch", url="https://paper.test/1"),
                           dict(action="fetch", url="https://paper.test/2", **note),
                           dict(action="search", query="问题甲", **note),
                           dict(action="read", source=1), dict(action="search", query="问题乙"))
            self.assertIn("practice", self.study.context()["pending"][0])
            self.run_steps(dict(action="fetch", url="https://paper.test/3"))
            self.assertFalse(self.study.stalled_searches())

    def test_repeated_host_failure_triggers_fallback_then_expires(self):
        with patch.object(research, "download", side_effect=research.ResearchError("HTTP 521")):
            self.run_steps(*(dict(action="fetch", url=f"https://bad.test/{i}") for i in (1, 2)))
        self.study = learning.Learning(*self.args)
        self.assertIn("bad.test", self.study.context()["pending"][0])
        blocked = dict(url="https://bad.test/3", title="项目复盘")
        other = dict(url="https://new.test/4", title="项目复盘")
        page = research.Download(other["url"], "text/plain", "完整的复盘案例。".encode())
        with patch.object(research, "search_provider", return_value=[blocked]), \
                patch.object(research, "alternate_articles", return_value=[other]) as alternate, \
                patch.object(research, "download", return_value=page) as download:
            self.run_steps(dict(action="search", query="项目复盘"))
            self.assertEqual(self.study.state["last"]["text"], "完整的复盘案例。")
            self.assertEqual(download.call_args.args[0], other["url"])
            self.study.state["used"] += learning.SEARCH_WINDOW
            self.assertEqual(research.search("项目复盘", research.BING_SEARCH,
                                             failed_urls=self.study.failed_urls()), [blocked])
            alternate.assert_called_once()
