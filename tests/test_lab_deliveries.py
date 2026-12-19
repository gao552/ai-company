"""Synthetic submissions and a loopback room. No real worker, company or model."""
import hashlib
import io
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest
from http.client import HTTPConnection
from http.server import ThreadingHTTPServer
from unittest.mock import patch
from uuid import uuid4
import zipfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from apps.lab import monitor, recheck, room

delivery = room.deliveries


class SnapshotTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        (self.root / "cache/tmp").mkdir(parents=True)
        (self.root / "artifacts/manifests").mkdir(parents=True)
        self.task = str(uuid4())

    def file(self, name, content):
        sha = hashlib.sha256(content).hexdigest()
        path = self.root / "artifacts/blobs" / sha[:2] / sha
        path.parent.mkdir(exist_ok=True, parents=True)
        path.write_bytes(content)
        return dict(path=name, sha256=sha, size_bytes=len(content))

    def project(self, version, entries):
        digest = delivery.directory_digest(entries)
        key = "mf_" + digest[:24]
        snap = dict(ref_type="manifest", manifest_id=key, root_sha256=digest,
                    total_bytes=sum(v["size_bytes"] for v in entries), file_count=len(entries))
        (self.root / "artifacts/manifests" / (key + ".json")).write_text(
            json.dumps(dict(**snap, entries=entries)), encoding="utf-8")
        return dict(task_id=self.task, version=version, sha256="e" * 64, checks=[],
                    outputs={"package": dict(ref_type="git_ref", commit="a" * 40)},
                    snapshots={"package": snap})

    def test_binary_manifest_diff_checkout_and_tamper(self):
        binary = b"\x00\xff\x80\x10"
        blob = self.file("bin/程序.exe", binary)
        old = self.project(1, [self.file("log.txt", b"old"), self.file("before", b"")])
        row = self.project(2, [self.file("log.txt", b"new"), blob])
        current = delivery.Delivery(self.root, row)
        delta = current.index(delivery.Delivery(self.root, old))
        self.assertEqual(delta["changes"], {"before":"deleted", "log.txt":"modified", "bin/程序.exe":"added"})
        self.assertEqual(delta["groups"][0]["commit"], "a" * 40)
        with current.download() as data, zipfile.ZipFile(data) as z:
            self.assertEqual(z.read(blob["path"]), binary)
            self.assertEqual(z.read("log.txt"), b"new")
        a, b = [Path(current.checkout()["path"]) for _ in range(2)]
        (a / "log.txt").write_text("edited", encoding="utf-8")
        self.assertEqual((b / "log.txt").read_bytes(), b"new")
        sha = blob["sha256"]
        (self.root / "artifacts/blobs" / sha[:2] / sha).write_bytes(b"bad!")
        with self.assertRaisesRegex(ValueError, "校验"):
            current.download()
        with self.assertRaises(ValueError):
            current.checkout()
        self.assertEqual(len(list(a.parent.iterdir())), 2)
        row["snapshots"]["package"]["root_sha256"] = "b" * 64
        with self.assertRaises(ValueError):
            delivery.Delivery(self.root, row)

    def test_paths_are_selected_from_this_version_only(self):
        row = self.project(1, [])
        row["outputs"] = {"data": {"ref_type": "artifact"}, "说明": "事项", "数量": 3}
        row["snapshots"] = {"data": dict(ref_type="artifact", **self.file("nested/附件", b"\xff"))}
        current = delivery.Delivery(self.root, row)
        with current.download("data/nested/附件") as data:
            self.assertEqual(data.read(), b"\xff")
        with current.download("数量") as data:
            self.assertEqual(data.read(), b"3")
        for path in ["not-listed", "../state/secret", "data/../说明"]:
            with self.assertRaises(ValueError):
                current.download(path)
        for path in ["/outside", "a:b", "..", "a\\..\\b", "file.", "NUL.txt", "", "a//b"]:
            row["snapshots"]["data"]["path"] = path
            with self.assertRaises(ValueError):
                delivery.Delivery(self.root, row)
        row["snapshots"].clear()
        with self.assertRaisesRegex(ValueError, "缺少"):
            delivery.Delivery(self.root, row)

    def test_http_binary_and_explicit_local_recheck(self):
        row = self.project(9, [self.file("input.bin", b"\x00\xff")])
        lab = room.Lab()
        lab.phase, lab.project_dir, lab.root = "running", self.root, self.task
        lab.project_id, lab.project_lead = "synthetic", str(uuid4())
        lab.query = lambda sql: row if self.task in sql and "s.version=9" in sql else None
        records = []

        def record(path, data):
            records.append(data)
            return {"id": str(uuid4())}

        lab.api = record
        with patch.object(room, "lab", lab), ThreadingHTTPServer(("127.0.0.1", 0), room.Handler) as server:
            port = server.server_port
            server.address = f"127.0.0.1:{port}"
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                ref = dict(task=self.task, version=9)
                index = monitor.request(port, "/delivery", ref)
                self.assertEqual(index["files"][0]["path"], "input.bin")
                def download(url, key, status, **extra):
                    conn = HTTPConnection("127.0.0.1", port, timeout=5)
                    try:
                        conn.request("POST", url, json.dumps(dict(ref, **extra)),
                                     {"X-Room": key, "Origin": "http://" + server.address})
                        with conn.getresponse() as r:
                            self.assertEqual(r.status, status)
                            return r.read()
                    finally:
                        conn.close()
                download("/delivery-file", "", 403, path="input.bin")
                download("/delivery-file", room.SESSION, 400, version=8, path="input.bin")
                self.assertEqual(download("/delivery-file", room.SESSION, 200, path="input.bin"), b"\x00\xff")
                with zipfile.ZipFile(io.BytesIO(download("/delivery-zip", room.SESSION, 200))) as archive:
                    self.assertEqual(archive.read("input.bin"), b"\x00\xff")
                args = [sys.executable, "-B", "-X", "utf8", recheck.__file__, "--port", str(port),
                        "--method", "检查字节", self.task, "9", "--", sys.executable, "-c"]
                verify = "assert open('input.bin','rb').read()==bytes([0,255]);print('local-only')"
                for cmd, code in [(verify, 0), ("raise SystemExit(7)", 7)]:
                    result = subprocess.run([*args, cmd], capture_output=True, timeout=15)
                    self.assertEqual(result.returncode, code, result.stderr)
                self.assertEqual([r["report"]["outcome"] for r in records], ["passed", "failed"])
                self.assertTrue(all(r["task_id"] == self.task and r["version"] == 9 for r in records))
                self.assertNotIn("local-only", str(records))
            finally:
                server.shutdown()

    def test_watch_survives_disconnection_and_deduplicates(self):
        state = {"pending": [], "alerts": [{"kind": "failed"}]}
        values = [OSError(), OSError(), state, state, KeyboardInterrupt()]
        with patch.object(monitor, "request", side_effect=values), patch.object(monitor.time, "sleep"), \
                patch("sys.stdout", new_callable=io.StringIO) as log:
            with self.assertRaises(KeyboardInterrupt):
                monitor.observe(8765, True)
            rows = [json.loads(s) for s in log.getvalue().splitlines()]
            self.assertEqual(len(rows), 2)
            self.assertTrue(rows[0]["unreachable"])
            self.assertEqual(rows[1], state)
