"""Deterministic checks for prompt routing and the shared-prefix ledger. No model calls."""

import unittest
from unittest.mock import patch
import tempfile
from pathlib import Path

import pilot
from transport import save
from summarize import calls, account
import score


class BlockTests(unittest.TestCase):
    def test_edits_are_exact_and_atomic(self):
        original = "a=1\nb=2\n"
        self.assertEqual(pilot.patch_script(original, "KEEP"), original)
        self.assertEqual(pilot.patch_script(original, "<<<OLD\na=1\n===\na=3\n>>>NEW"), "a=3\nb=2\n")
        for reply in ["", "<<<OLD\na=1\n===\na=3", "<<<OLD\nnonsense\n===\n\n>>>NEW"]:
            with self.assertRaises(ValueError):
                pilot.patch_script(original, reply)
        with self.assertRaises(ValueError):
            pilot.patch_script(original * 2, "<<<OLD\na=1\n===\na=3\n>>>NEW")

    def test_public_log_is_not_a_handoff(self):
        with patch("pilot.plan", return_value=("timeline", "timeline【过程记录】draft")):
            for g in "ABCDE":
                text = pilot.story(None, g)
                self.assertIn("timeline", text)
                self.assertEqual("draft" in text, g in "AC")

    def test_cross_talk(self):
        with patch("pilot.opinion", side_effect=lambda r, g, d: d), patch(
            "pilot.story", return_value="timeline"
        ), patch("pilot.ask", side_effect=lambda *args: args[4]):
            for g in "ABCDE":
                text = pilot.follow(None, g, "visual")
                self.assertIn("visual", text)
                self.assertEqual("audio" in text, g == "E")

    def test_shared_calls_charged_once_per_route(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            for tag in (
                "shared/idea",
                "DE/script",
                "D/position_script",
                "D/response_visual",
                "E/response_visual",
                "post/E/review",
                "post/R2/review",
            ):
                save(
                    root / "calls" / tag / "attempt-1.json",
                    {
                        "usage": {
                            "inputTokens": 8,
                            "outputTokens": 2,
                            "totalTokens": 10,
                            "cachedInputTokens": 2,
                            "reasoningOutputTokens": 1,
                        },
                        "ok": True,
                    },
                )
            for g, expected in [("A", 10), ("D", 40), ("E", 50), ("R2", 50)]:
                row = account(calls(root, g))
                self.assertEqual(row["total"], expected)
                self.assertEqual(row["total"], row["input"] + row["output"])

    def test_blind_summary(self):
        groups = {v: [] for v in score.VERSIONS}
        empty = score.summarize({}, groups, 5)
        self.assertTrue(all(v is None for v in empty["contrasts"].values()))
        for v, n in zip(score.VERSIONS, [2, 4, 3, 6, 7, 6, 5]):
            groups[v] = [dict.fromkeys(score.METRICS, n) for _ in range(5)]
        result = score.summarize({}, groups, 5)["contrasts"]
        self.assertEqual(result["(D − C) − (B − A)"]["overall"], 1)
        self.assertEqual(result["R2 − R1"]["overall"], -1)
        self.assertEqual(result["E − D"]["overall"], 1)
