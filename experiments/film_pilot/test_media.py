"""Run with python -B -m unittest test_media from this directory. Needs the pilot image."""

import collections
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile
import unittest

from PIL import Image

if __package__:
    from . import media
else:
    import media


class MediaTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        workspace = tempfile.TemporaryDirectory()
        cls.addClassCleanup(workspace.cleanup)
        cls.root = Path(workspace.name).resolve()
        # Synthetic test patterns, white noise and silence. No pilot files or model access.
        subprocess.run(
            [
                "docker",
                "run",
                "--rm",
                "--network=none",
                "--pull=never",
                "--read-only",
                "--cap-drop=ALL",
                "--security-opt=no-new-privileges",
                "-v",
                f"{cls.root}:/t",
                media.IMAGE,
                "ffmpeg",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=192x108:rate=6:duration=25",
                "-f",
                "lavfi",
                "-i",
                "anoisesrc=amplitude=0.02:sample_rate=16000:duration=25:seed=9",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=channel_layout=mono:sample_rate=16000:duration=25",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-c:v",
                "libx264",
                "-c:a",
                "aac",
                "-threads",
                "1",
                "-metadata",
                "title=SECRET_A",
                "-metadata:s:v",
                "title=SECRET_A",
                "/t/a.mp4",
                "-map",
                "0:v",
                "-map",
                "2:a",
                "-c:v",
                "libx264",
                "-c:a",
                "aac",
                "-threads",
                "1",
                "-metadata",
                "title=SECRET_B",
                "/t/b.mp4",
                "-map",
                "0:v",
                "-c:v",
                "libx264",
                "-threads",
                "1",
                "/t/visual.mp4",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-t",
                "2",
                "-c:v",
                "libx264",
                "-threads",
                "1",
                "-c:a",
                "aac",
                "/t/short.mp4",
            ],
            check=True,
            timeout=60,
        )

    def check_media(self, filename, **kwargs):
        target = self.root / self._testMethodName / filename
        data = media.inspect_video(self.root / filename, target, image=media.IMAGE, **kwargs)
        self.assertEqual(data, json.loads((target / "report.json").read_text(encoding="utf-8")))
        return data

    def test_decode_including_last_frame_and_levels(self):
        report = self.check_media("a.mp4")
        self.assertTrue(report["ok"], report)
        self.assertEqual(report["duration"], 25)
        self.assertEqual(report["frame_count"], 150)
        self.assertLess(report["audio"]["rms_dbfs"], report["audio"]["peak_dbfs"])
        self.assertFalse(report["audio"]["silent"])
        self.assertEqual(len(report["sample_frames"]), 12)
        self.assertTrue({0, 75, 149}.issubset(report["sample_frames"]))
        sheet = Path(report["contact"])
        for name in ("first.jpg", "middle.jpg", "last.jpg", "contact.jpg"):
            with Image.open(sheet.parent / name) as frame:
                frame.verify()

    def test_silence_and_missing_track_are_distinct(self):
        silent = self.check_media("b.mp4")
        self.assertTrue(silent["ok"], silent)
        self.assertTrue(silent["audio"]["silent"])
        self.assertIsNone(silent["audio"]["peak_dbfs"])
        self.assertTrue(silent["warnings"])
        missing = self.check_media("visual.mp4")
        self.assertFalse(missing["ok"])
        self.assertIsNone(missing["audio"])
        self.assertTrue(self.check_media("visual.mp4", require_audio=False)["ok"])

    def test_invalid_or_short_does_not_pass(self):
        (self.root / "bad.mp4").write_bytes(b"invalid")
        for name in ["bad.mp4", "short.mp4", "missing.mp4"]:
            report = self.check_media(name)
            self.assertFalse(report["ok"])
            self.assertTrue(report["errors"])

    def test_balanced_blinding_and_originals_unchanged(self):
        originals = {"SECRET_A": self.root / "a.mp4", "SECRET_B": self.root / "b.mp4"}
        saved = {
            name: hashlib.sha256(path.read_bytes()).hexdigest() for name, path in originals.items()
        }
        out = self.root / "ratings"
        key = media.build_blind_review(originals, out, image=media.IMAGE)
        self.assertEqual(json.loads((out / "key.json").read_text(encoding="utf-8")), key)
        self.assertTrue(key["remux_only"])
        self.assertEqual(
            collections.Counter(key["assignments"].values()), {video: 5 for video in key["versions"]}
        )
        public = out / "blind"
        self.assertEqual(len(list(public.iterdir())), 3)
        page = (public / "index.html").read_text(encoding="utf-8")
        self.assertNotIn("SECRET", page)
        for video, data in key["versions"].items():
            raw = (public / (video + ".mp4")).read_bytes()
            self.assertNotIn(b"SECRET", raw)
            self.assertEqual(hashlib.sha256(raw).hexdigest(), data["blind_sha256"])
            self.assertIn(data["blind_sha256"], page)
            self.assertEqual(saved[data["label"]], data["sha256"])
            self.assertEqual(media._hash(originals[data["label"]]), data["sha256"])
        with self.assertRaises(FileExistsError):
            media.build_blind_review(originals, out, image=media.IMAGE)


if __name__ == "__main__":
    unittest.main()
