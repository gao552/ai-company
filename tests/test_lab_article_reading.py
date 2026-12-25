"""Exercise search, fallback downloads, and the transition to reading without a network."""
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch
from uuid import uuid4

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from apps.lab import learning, research


class ArticleReadingTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.study = learning.Learning(tmp.name, str(uuid4()), {"title": "研究员"}, None, {},
                                       lambda path, data, **kw: learning.save_json(path, data))

    def test_search_opens_alternative_article_and_retains_real_rank(self):
        hits = [dict(title="审稿意见案例", url=f"https://{host}.test/{i}")
                for i, host in enumerate(("bad", "bad", "portal", "good", "unused"))]
        home = '<title>门户</title>' + ''.join(f'<a href="/{i}">新闻{i}</a>' for i in range(12))
        documents = [research.ResearchError("HTTP 403"),
                     research.Download("https://portal.test/", "text/html", home.encode()),
                     research.Download(hits[3]["url"], "text/plain", "先核对证明中的假设，再复核推论。".encode())]
        with patch.object(research, "search", return_value=hits) as search, \
                patch.object(research, "download", side_effect=documents) as download:
            reply = self.study.apply(dict(action="search", query="审稿意见案例"))
            self.assertEqual([call.args[0] for call in download.call_args_list],
                             [hits[i]["url"] for i in (0, 2, 3)])
            self.assertEqual([x["rank"] for x in reply["attempts"]], [1, 3])
            self.assertEqual((reply["source"], reply["rank"], reply["url"]), (1, 4, hits[3]["url"]))
            self.assertIn("核对证明", reply["text"])
            self.study.state["last"] = reply
            blocked = self.study.apply(dict(action="search", query="换词再搜"))
            self.assertIn("先阅读", blocked["error"])
            self.assertEqual(blocked["text"], reply["text"])
            search.assert_called_once()
            self.assertFalse(self.study.source_entry(self.study.sources[0])["studied"])
            self.assertEqual(self.study.apply(dict(action="results", search=1))["results"], hits)

    def test_no_more_than_three_hosts_and_no_loop_on_changing_queries(self):
        hits = [dict(title="项目管理案例", url=f"https://site{i}.test/story") for i in range(6)]
        with patch.object(research, "search", return_value=hits), \
                patch.object(research, "download", side_effect=research.ResearchError("HTTP 403")) as download:
            reply = self.study.apply(dict(action="search", query="项目管理案例"))
        self.assertEqual(download.call_count, 3)
        self.assertEqual(len(reply["attempts"]), 3)
        self.assertFalse(self.study.sources)
        self.study.state["limit"] = 5
        actions = Mock(side_effect=[dict(action="search", query=f"其他查询{i}") for i in range(5)])
        with patch.object(research, "search", side_effect=research.ResearchError("没有结果")) as search, \
                self.assertRaises(learning.TurnLimit):
            self.study.run(actions)
        self.assertEqual(search.call_count, 4)
        self.assertIn("fetch", self.study.state["last"]["error"])
        self.study.state["limit"] = 6
        with patch.object(research, "search") as search, self.assertRaisesRegex(learning.Paused, "连续搜索"):
            self.study.run(lambda *_: dict(action="search", query="继续换词"))
        search.assert_not_called()


if __name__ == "__main__":
    unittest.main()
