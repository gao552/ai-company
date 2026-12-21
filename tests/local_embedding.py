"""Real local CPU model, company HTTP server and disposable PostgreSQL."""
import json
import re
import socket
import sys
import time
import unittest
import urllib.request

import e2e


class LocalEmbeddingTest(e2e.OrganizationTests):
    def start(self):
        log = self.log.with_name("embedding.log")
        with log.open("wb") as stderr:
            super().start(stderr=stderr)
        deadline = time.monotonic() + 180
        while time.monotonic() < deadline:
            text = log.read_text(encoding="utf-8", errors="replace")
            if match := re.search(r"local CPU embedding service ready.*port=(\d+)", text):
                self.address = ("127.0.0.1", int(match[1]))
                return
            if "local embedding service unavailable" in text:
                break
            time.sleep(.2)
        self.fail(text)

    def close_and_verify(self):
        self.stop()
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            try:
                with socket.create_connection(self.address, timeout=.5):
                    pass
            except OSError:
                return
            time.sleep(.1)
        self.fail("embedding worker still listening after company shutdown")

    def test_local_embedding(self):
        self.env.update(RUNTIME_EMBEDDING_URL="", RUNTIME_EMBEDDING_MODEL="",
                        AI_COMPANY_EMBEDDING_PYTHON=sys.executable,
                        RUNTIME_MODEL_URL="", RUNTIME_HARNESS="off", NO_COLOR="1",
                        RUST_LOG="warn,ai_company_server::embedding=info")
        root = self.initialize()
        employee = self.hire("林", root, "美术师")["current"]["id"]
        token = self.api(f"employments/{employee}/tokens", {})["token"]

        def knowledge(op, **fields):
            req = urllib.request.Request(self.base + "/employee/v1/knowledge",
                json.dumps(dict(op=op, **fields)).encode(),
                {"Content-Type": "application/json", "Authorization": "Bearer " + token})
            with e2e.HTTP.open(req, timeout=20) as response:
                return json.load(response)

        sign = knowledge("save_knowledge", title="地铁站灯箱",
                         content="湿滑地砖映出广告牌的强光，乘客难以看清台阶边缘。")
        knowledge("save_knowledge", title="任务分工", content="制作音乐与剪辑音频需要确认负责人。")
        query = "雨后街道路灯的反射会妨碍行人辨认路面吗"
        self.assertFalse(knowledge("search", query=query)["items"])
        hits = knowledge("semantic_search", query=query)
        self.assertEqual(hits["items"][0]["id"], sign["id"])
        self.close_and_verify()

        # Restart without access to the model host. A different question
        # still requires real inference even though document vectors persist.
        self.env.update(HTTPS_PROXY="http://127.0.0.1:1", HTTP_PROXY="http://127.0.0.1:1", NO_PROXY="")
        self.start()
        hits = knowledge("semantic_search", query="下雨时强光反射会影响行人辨认台阶吗")
        self.assertEqual(hits["items"][0]["id"], sign["id"])
        self.close_and_verify()


if __name__ == "__main__":
    unittest.main(defaultTest="LocalEmbeddingTest.test_local_embedding")
