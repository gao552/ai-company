"""Offline checks for the single-request public reader used by consultations."""
import hashlib
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from apps.lab import premeeting_reader as reader

research = reader.research


def reply(**request):
    return json.loads(reader.respond(reader.encode(request)))


class ReaderTests(unittest.TestCase):
    def test_search_sends_only_the_public_term_and_returns_links(self):
        endpoint = "https://search.example/?q={query}"
        data = {"results": [
            {"title": "案例", "url": "https://ref.example/books", "extra": "ignore"},
            {"title": "跳过", "url": "file:///not-public"},
        ]}
        doc = research.Download(endpoint, "application/json", reader.encode(data))
        with patch.dict(os.environ, {"LAB_STUDY_SEARCH": endpoint}), \
                patch.object(research, "download", return_value=doc) as fetch:
            result = reply(kind="search", query="light design")
        self.assertEqual(fetch.call_args.args[0], "https://search.example/?q=light%20design")
        self.assertEqual(result, {"results": [{"url": "https://ref.example/books", "title": "案例"}]})

    def test_fetch_pages_with_source_and_digest(self):
        url = "https://ref.example/first"
        body = "原" * reader.PAGE + "末段"
        doc = research.Download("https://ref.example/resolved", "text/html",
                                f'<p>{body}</p><a href="/more">相关</a>'.encode())
        with patch.object(research, "download", return_value=doc):
            first = reply(kind="fetch", url=url)
            end = reply(kind="fetch", url=url, offset=first["next_offset"])
            self.assertIn("error", reply(kind="fetch", url=url, offset=end["length"]))
        self.assertEqual(first["url"], doc.url)
        self.assertEqual(first["sha256"], hashlib.sha256(doc.data).hexdigest())
        self.assertEqual(first["links"], [{"url": "https://ref.example/more", "title": "相关"}])
        self.assertEqual(first["text"] + end["text"], body + "\n相关")
        self.assertIsNone(end["next_offset"])

    def test_refuses_malformed_or_private_requests_before_transport(self):
        url = "https://ref.example/"
        invalid = [
            {"kind": "search", "query": "ok", "notes": "private"},
            {"kind": "search", "query": "a" * 201},
            {"kind": "search", "query": "a@example.com"},
            {"kind": "fetch", "url": url, "headers": {}},
            {"kind": "fetch", "url": url + "?token=private"},
            {"kind": "fetch", "url": "https://username:password@ref.example/"},
            {"kind": "fetch", "url": "file:///private"},
            {"kind": "fetch", "url": "https://ref.example:8080/"},
            {"kind": "fetch", "url": url + "a%40example.com"},
            {"kind": "fetch", "url": url, "offset": True},
            {"kind": "fetch", "url": url, "offset": -1},
            {"kind": "fetch", "url": url, "offset": 0.5},
            {"kind": "fetch", "url": url, "offset": research.MAX_TEXT},
        ]
        with patch.object(research, "download") as fetch, patch.object(research, "search") as search:
            for raw in [b"bad", b"null", b"{}{}", b'{"kind":"search","query":"x","query":"y"}',
                        b" " * (reader.MAX_REQUEST + 1), *map(reader.encode, invalid)]:
                self.assertEqual(set(json.loads(reader.respond(raw))), {"error"})
            fetch.assert_not_called()
            search.assert_not_called()

    def test_reuses_network_and_redirect_checks_without_network_access(self):
        private = [(socket.AF_INET, socket.SOCK_STREAM, 6, "", ("127.0.0.1", 443))]
        with patch.object(socket, "getaddrinfo", return_value=private), \
                patch.object(socket, "socket") as connect:
            self.assertIn("error", reply(kind="fetch", url="https://ref.example/test"))
            connect.assert_not_called()
        redirect = Mock(status=302)
        redirect.getheader.return_value = "http://localhost/"
        with patch.object(research, "connect") as connect:
            connect.return_value.getresponse.return_value = redirect
            self.assertIn("error", reply(kind="fetch", url="https://ref.example/test"))
            connect.assert_called_once()

    def test_reply_has_a_byte_limit_and_never_exposes_exceptions(self):
        url = "https://ref.example/"
        rows = [{"title": "字" * 180, "url": url + str(i) + "a" * 2000} for i in range(10)]
        with patch.object(research, "search", return_value=rows):
            output = reader.respond(reader.encode({"kind": "search", "query": "test"}))
        self.assertLessEqual(len(output), reader.MAX_REPLY)
        self.assertTrue(0 < len(json.loads(output)["results"]) < len(rows))
        with patch.object(research, "download", side_effect=RuntimeError("secret")):
            failed = reply(kind="fetch", url=url)
        self.assertEqual(set(failed), {"error"})
        self.assertNotIn("secret", failed["error"])

    def test_isolated_cli_rejects_extra_fields(self):
        result = subprocess.run(
            [sys.executable, "-I", "-B", "-S", str(Path(reader.__file__).resolve())],
            input=b'{"kind":"fetch","url":"file:///local","private":"secret"}',
            capture_output=True, timeout=10, check=True,
        )
        self.assertEqual(set(json.loads(result.stdout)), {"error"})
        self.assertNotIn(b"secret", result.stdout)
        self.assertEqual(result.stderr, b"")


if __name__ == "__main__":
    unittest.main()
