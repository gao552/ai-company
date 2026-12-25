"""Default public search ranking and bounded alternative sources."""
import json
import unittest
from unittest.mock import patch

from apps.lab import research


def page(body, mime="text/html"):
    return research.Download("https://cn.bing.com/search", mime, body.encode())


def card(path, title, snippet=""):
    return f'<li class="b_algo"><h2><a href="https://{path}">{title}</a></h2><p>{snippet}</p></li>'


class SearchTests(unittest.TestCase):
    def test_rank_relevant_pages_across_hosts_and_drop_first_word_hits(self):
        html = (card("news.test/", "项目 质量 验收") + card("store.test/app", "项目 软件")
                + card("book.test/a", "项目 质量", "验收") + card("book.test/b", "项目 质量 验收")
                + card("test.test/c", "质量 验收"))
        with patch.object(research, "download", return_value=page(html)) as get:
            found = research.search("项目 质量 验收", research.BING_SEARCH)
        self.assertEqual([row["url"] for row in found],
                         ["https://book.test/b", "https://test.test/c", "https://book.test/a"])
        self.assertEqual(get.call_count, 1)

    def test_chinese_fallback_keeps_canonical_article_not_tracking_or_other_hosts(self):
        html = card("shop.test/home", "无关推荐") + card("ref.test/one", "迭代 评审")
        article = dict(url="https://blog.csdn.net/author/article/details/123?utm_term=query",
                       title="实践<em>案例</em>", description="迭代 评审要点")
        blog = page(json.dumps(dict(result_vos=[article, dict(article, url="https://other.test/a")])),
                    "application/json")
        with patch.object(research, "download", side_effect=[page(html), blog]) as get:
            found = research.search("迭代 评审 案例", research.BING_SEARCH)
        self.assertEqual(get.call_count, 2)
        self.assertEqual(found, [dict(url="https://blog.csdn.net/author/article/details/123",
                                      title="实践案例", snippet="迭代 评审要点"),
                                 dict(url="https://ref.test/one", title="迭代 评审")])

    def test_repeated_unavailable_articles_switch_to_another_public_source(self):
        failed = {"https://blog.csdn.net/a/article/details/1", "https://blog.csdn.net/a/article/details/2"}
        url = "https://cloud.tencent.com/developer/article/123"
        html = (f'<a href="{url}">工作分解结构实践</a><a href="{url}">如何制作 WBS</a>'
                '<a href="/help">工作分解结构 WBS</a>')
        with patch.object(research, "download", side_effect=[page(""), page(html)]) as get:
            found = research.search("工作分解结构 WBS", research.BING_SEARCH, failed_urls=failed)
        self.assertEqual(get.call_count, 2)
        self.assertTrue(get.call_args.args[0].startswith("https://cloud.tencent.com/developer/search/"))
        self.assertEqual(found, [dict(url=url, title="工作分解结构实践", snippet="如何制作 WBS")])

    def test_english_fallback_uses_article_and_matching_excerpt(self):
        feed = page('<feed xmlns="http://www.w3.org/2005/Atom"><entry>'
                    '<id>http://arxiv.org/abs/2511.12345v1</id><title>A study</title><summary>'
                    + "intro " * 40 + "referee report</summary></entry></feed>", "application/atom+xml")
        with patch.object(research, "download", side_effect=[research.ResearchError("连接失败"), feed]) as get:
            found = research.search("mathematics referee report", research.BING_SEARCH)
        self.assertEqual(get.call_count, 2)
        self.assertEqual(found[0]["url"], "https://arxiv.org/pdf/2511.12345v1")
        self.assertEqual(found[0]["page"], "https://arxiv.org/abs/2511.12345v1")
        self.assertIn("referee report", found[0]["snippet"])

    def test_explicit_search_endpoint_does_not_send_query_elsewhere(self):
        with patch.object(research, "download", return_value=page("")) as get:
            with self.assertRaises(research.ResearchError):
                research.search("custom query", "https://search.test/?q={query}")
        self.assertEqual(get.call_count, 1)
