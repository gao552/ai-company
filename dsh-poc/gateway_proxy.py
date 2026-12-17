"""Minimal loopback gateway proxy for DSH PoC.

Keeps the real H800 HHH_API_KEY out of the DeepSeekHarness subprocess environment,
logs LLM round-trips, and validates a per-employee proxy bearer token.
"""
from __future__ import annotations

import http.client
import json
import os
import re
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit


def load_hhh_key() -> str:
    env_key = os.environ.get("HHH_API_KEY", "").strip()
    if env_key:
        return env_key
    cred_path = Path(os.environ["APPDATA"]) / "dsh-desktop" / "harness" / ".credentials.yaml"
    text = cred_path.read_text(encoding="utf-8")
    m = re.search(r'HHH_API_KEY:\s*["\']?([^"\'\r\n]+)', text)
    if not m:
        raise RuntimeError(f"HHH_API_KEY not found in {cred_path}")
    return m.group(1).strip()


def start_proxy(
    expected_token: str,
    log_path: Path,
    upstream: str = "http://10.216.40.117:18000",
    inject_thinking_false: bool = False,
) -> tuple[ThreadingHTTPServer, int]:
    real_key = load_hhh_key()
    up = urlsplit(upstream)
    lock = threading.Lock()
    counter = {"n": 0}

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format: str, *args) -> None:
            pass

        def _handle(self, method: str) -> None:
            auth = self.headers.get("Authorization", "")
            if auth != f"Bearer {expected_token}":
                self.send_error(401, "Invalid proxy token")
                return

            length = int(self.headers.get("Content-Length", "0") or "0")
            raw_body = self.rfile.read(length) if length > 0 else b""

            req_summary: dict = {"method": method, "path": self.path}
            if raw_body:
                try:
                    payload = json.loads(raw_body)
                    if inject_thinking_false and "chat_template_kwargs" not in payload:
                        payload["chat_template_kwargs"] = {"thinking": False}
                        raw_body = json.dumps(payload).encode("utf-8")
                    req_summary["model"] = payload.get("model")
                    req_summary["stream"] = payload.get("stream")
                    req_summary["reasoning_effort"] = payload.get("reasoning_effort")
                    req_summary["messages_count"] = len(payload.get("messages", []))
                    req_summary["tools_count"] = len(payload.get("tools", []))
                except Exception:
                    pass

            target_path = up.path.rstrip("/") + self.path
            headers = {
                "Content-Type": self.headers.get("Content-Type", "application/json"),
                "Authorization": f"Bearer {real_key}",
                "Accept-Encoding": "identity",
            }
            conn = http.client.HTTPConnection(up.hostname, up.port or 80, timeout=180)
            try:
                conn.request(method, target_path, body=raw_body if raw_body else None, headers=headers)
                resp = conn.getresponse()
                resp_headers = dict(resp.getheaders())
                self.send_response(resp.status)
                for k, v in resp_headers.items():
                    kl = k.lower()
                    if kl in ("transfer-encoding", "connection", "content-encoding"):
                        continue
                    self.send_header(k, v)
                self.end_headers()

                chunks: list[bytes] = []
                while True:
                    chunk = resp.read(4096)
                    if not chunk:
                        break
                    chunks.append(chunk)
                    self.wfile.write(chunk)
                    self.wfile.flush()

                body_text = b"".join(chunks).decode("utf-8", errors="replace")
                with lock:
                    counter["n"] += 1
                    entry = {
                        "seq": counter["n"],
                        "status": resp.status,
                        **req_summary,
                        "response_preview": body_text[:400],
                    }
                    with log_path.open("a", encoding="utf-8") as f:
                        f.write(json.dumps(entry, ensure_ascii=False) + "\n")
            finally:
                conn.close()

        def do_POST(self) -> None:
            self._handle("POST")

        def do_GET(self) -> None:
            self._handle("GET")

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, server.server_port
