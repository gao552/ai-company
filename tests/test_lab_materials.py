"""Local fixtures only. Never open the operator's reference media or call a model."""
import base64
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from apps.lab import materials


class Materials(unittest.TestCase):
    def test_video_default_and_specific_frames(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            ffmpeg = materials.decoder(root)
            # Silent fragmented AV1 fixture with initialization metadata.
            raw = subprocess.check_output([
                ffmpeg, "-hide_banner", "-loglevel", "error", "-nostdin", "-f", "lavfi",
                "-i", "testsrc2=size=160x90:rate=8", "-t", "3", "-an", "-c:v", "libaom-av1",
                "-cpu-used", "8", "-movflags", "frag_keyframe+empty_moov", "-f", "mp4", "pipe:1"],
                timeout=30, creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
            doc = materials.prepare("片段.m4s", raw, root)
            self.assertEqual(doc["kind"], "video")
            self.assertEqual(base64.b64decode(doc["content"]), raw)
            self.assertEqual(len(doc["previews"]), 3)
            selected = materials.prepare("片段.m4s", raw, root, "0.5，2")
            self.assertEqual(len(selected["previews"]), 2)
            self.assertIn("0.500 秒", selected["previews"][0]["label"])
            self.assertNotEqual(*[p["jpeg"] for p in selected["previews"]])
            for t in ("-1", "3", "inf", "nan", ",".join(["0"]*13)):
                with self.assertRaises(ValueError):
                    materials.prepare("片段.m4s", raw, root, t)
            self.assertEqual(list(root.iterdir()), [])

    def test_bounds_and_file_types(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for name, raw in [("c:/x", b"1"), ("..\\x", b"1"), ("空文件.txt", b""),
                              ("照片.png", b"fake"), ("会议.md", b"\xff"), ("bad.txt", b"\0")]:
                with self.assertRaises(ValueError):
                    materials.prepare(name, raw, root)
            item = materials.prepare("a.md", ("列"*18000).encode(), root)
            self.assertEqual(item["excerpt"], "列"*16000)
            self.assertEqual(materials.prepare("record.wav", b"mock", root)["previews"], [])
            self.assertEqual(materials.prepare("unknown.zip", b"mock", root)["kind"], "file")
            files = [dict(id=str(i), chars=10, labels=["图"]*7) for i in range(9)]
            self.assertEqual(materials.select_materials(["1"], files), [files[1]])
            for group in (["missing"], ["0", "0"], ["0", "1"], [f["id"] for f in files]):
                with self.assertRaises(ValueError):
                    materials.select_materials(group, files)
            files[0].update(labels=[], chars=16000)
            with self.assertRaises(ValueError):
                materials.select_materials(["0", "1"], files)


if __name__ == "__main__":
    unittest.main()
