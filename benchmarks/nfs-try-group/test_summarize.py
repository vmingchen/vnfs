"""Exercise the CSV contract of the TRY_GROUP benchmark summarizer."""
import subprocess
import sys
import unittest
from pathlib import Path


class SummaryTests(unittest.TestCase):
    def summarize(self, mode, samples, *, valid):
        header = "paths,missing,size,pattern,seed,delay_ms,arm,pair,ns,calls,request_bytes"
        lines = [header + (",mode" if mode else "")]
        for arm, pair in samples:
            lines.append(f"8,4,4096,random,1,0,{arm},{pair},1000,1,128"
                         + (f",{mode}" if mode else ""))
        result = subprocess.run(
            [sys.executable, str(Path(__file__).with_name("summarize.py"))],
            input="\n".join(lines), capture_output=True, text=True, check=False,
        )
        if valid:
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("paired speedup 1.00x", result.stdout)
        else:
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("missing arm or unmatched samples", result.stderr)

    def test_read_requires_phased_even_for_legacy_csv(self):
        for mode in ("read", None):
            with self.subTest(mode=mode):
                samples = [("standard", 0), ("group", 0)]
                self.summarize(mode, samples, valid=False)
                self.summarize(mode, samples + [("phased", 0)], valid=True)
                self.summarize(mode, samples + [("phased", 1)], valid=False)

    def test_metadata_requires_two_matching_arms(self):
        self.summarize("stat", [("standard", 0), ("group", 0)], valid=True)
        self.summarize("stat", [("standard", 0)], valid=False)
        self.summarize("stat", [("group", 0)], valid=False)
        self.summarize("stat", [("standard", 0), ("group", 1)], valid=False)


if __name__ == "__main__":
    unittest.main()
