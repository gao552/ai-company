"""Offline paging checks using disposable fixtures only. Never invoke shell or DSH."""
import importlib.util
from pathlib import Path
import tempfile
import unittest


ADAPTER = Path(__file__).resolve().parents[1] / "crates/harness/src/dsh/isolated_tool.py"


class IsolatedToolPages(unittest.TestCase):
    def setUp(self):
        spec = importlib.util.spec_from_file_location("isolated_tool", ADAPTER)
        adapter = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(adapter)
        workspace = tempfile.TemporaryDirectory()
        self.addCleanup(workspace.cleanup)
        self.root = adapter.ROOT = Path(workspace.name).resolve()
        self.call = adapter.process

    def test_read_default_preserves_unicode_and_exact_final_page(self):
        body = "数据📖\n" * 3000
        source = self.root / "dataset.txt"
        source.write_bytes(body.replace("\n", "\r\n").encode("utf-8-sig"))
        first = self.call({"tool": "read", "path": source.name})
        self.assertEqual(first["next_offset"], 6000)
        last = self.call({"tool": "read", "path": source.name, "offset": first["next_offset"]})
        self.assertIsNone(last["next_offset"])
        self.assertEqual(first["text"] + last["text"], body)
        self.assertEqual(self.call({"tool": "read", "path": source.name, "offset": 50000}),
                         {"text": "", "next_offset": None})

    def test_read_can_zoom_in_or_use_old_maximum_without_losing_remainder(self):
        body = "甲🙂z" * 16001
        (self.root / "log.txt").write_bytes(body.encode())
        read = {"tool": "read", "path": "log.txt"}
        self.assertEqual(self.call(dict(read, offset=1, limit=1)), {"text": "🙂", "next_offset": 2})
        first = self.call(dict(read, limit=99999))
        self.assertEqual(first, {"text": body[:48000], "next_offset": 48000})
        last = self.call(dict(read, offset=first["next_offset"]))
        self.assertEqual(last, {"text": body[48000:], "next_offset": None})

    def test_sorted_directory_offsets_are_entries_not_characters(self):
        names = [f"文件-{n:03d}" for n in range(165)]
        for name in reversed(names):
            (self.root / name).touch()
        (self.root / "_inputs").mkdir()
        expected = ["_inputs/"] + names
        first = self.call({"tool": "list"})
        self.assertEqual(first, {"entries": expected[:60], "total": 166, "next_offset": 60})
        middle = self.call({"tool": "list", "offset": first["next_offset"], "limit": 3})
        last = self.call({"tool": "list", "offset": middle["next_offset"], "limit": 103})
        self.assertEqual(first["entries"] + middle["entries"] + last["entries"], expected)
        self.assertIsNone(last["next_offset"])
        self.assertEqual(self.call({"tool": "list", "limit": 1000})["next_offset"], 160)
        self.assertEqual(self.call({"tool": "list", "path": "_inputs"}),
                         {"entries": [], "total": 0, "next_offset": None})

    def test_paging_preserves_workspace_boundary_and_rejects_invalid_limits(self):
        (self.root / "_shared").mkdir()
        file = self.root / "_shared" / "sample"
        file.write_bytes(b"read-only")
        self.assertEqual(self.call({"tool": "read", "path": "_shared/sample", "limit": 4}),
                         {"text": "read", "next_offset": 4})
        with self.assertRaises(ValueError):
            self.call({"tool": "write", "path": "_shared/sample", "content": "changed"})
        self.assertEqual(file.read_bytes(), b"read-only")
        for tool in ("list", "read"):
            with self.assertRaises(ValueError):
                self.call({"tool": tool, "path": "..", "offset": 1, "limit": 1})
            for limit in (0, -1, 1.5, True, "x"):
                with self.subTest(tool=tool, limit=limit), self.assertRaisesRegex(ValueError, "limit"):
                    self.call({"tool": tool, "path": "." if tool == "list" else "_shared/sample",
                               "limit": limit})


if __name__ == "__main__":
    unittest.main()
