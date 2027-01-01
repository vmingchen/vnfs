"""Regression tests for the delayed RPC benchmark relay."""
import io
from pathlib import Path
import runpy
import struct
import subprocess
import sys
import unittest


RUNNER = Path(__file__).with_name("run.py")
record = runpy.run_path(str(RUNNER))["record"]


class RelayTests(unittest.TestCase):
    def test_fragment_boundaries_and_clean_eof(self):
        first = struct.pack("!I", 2) + b"ab" + struct.pack("!I", 0x80000001) + b"c"
        second = struct.pack("!I", 0x80000000)
        stream = io.BytesIO(first + second)
        self.assertEqual(record(stream), first)
        self.assertEqual(record(stream), second)
        self.assertIsNone(record(stream))

    def test_truncated_record_is_not_forwarded(self):
        rpc = struct.pack("!I", 2) + b"ab" + struct.pack("!I", 0x80000002) + b"cd"
        for length in range(1, len(rpc)):
            with self.subTest(length=length), self.assertRaises(EOFError):
                record(io.BytesIO(rpc[:length]))

    def test_rejects_nonfinite_delay_before_emitting_csv(self):
        for delay in ("nan", "inf"):
            with self.subTest(delay=delay):
                result = subprocess.run(
                    [sys.executable, str(RUNNER), "--delay", delay, "--bin", __file__],
                    capture_output=True, text=True, timeout=5,
                )
                self.assertEqual(result.returncode, 2)
                self.assertIn("finite nonnegative delay", result.stderr)
                self.assertEqual(result.stdout, "")


if __name__ == "__main__":
    unittest.main()
