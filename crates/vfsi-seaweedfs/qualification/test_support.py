import json
import unittest
from pathlib import Path

from support import validate


class MatrixTests(unittest.TestCase):
    def setUp(self):
        self.m = json.loads(Path(__file__).with_name("matrix.json").read_text())
        self.row = self.m["configurations"][0]

    def test_config_change(self):
        digest = validate(self.m)
        self.row["server"] = "other"
        self.assertNotEqual(digest, validate(self.m))

    def test_cache_requires_base(self):
        self.row["capabilities"]["rust"] = "unsupported"
        with self.assertRaises(ValueError):
            validate(self.m)

    def test_secure_writes_blocked(self):
        self.row["transport"] = "mtls"
        self.row["capabilities"]["transport"] = "experimental"
        with self.assertRaisesRegex(ValueError, "writable"):
            validate(self.m)

    def test_reject_typo_and_boolean_schema(self):
        self.row["cache"] = "disbaled"
        with self.assertRaises(ValueError):
            validate(self.m)
        self.row["cache"] = "watched"
        self.m["schema"] = True
        with self.assertRaises(ValueError):
            validate(self.m)

    def test_duplicate(self):
        self.m["configurations"].append(self.row)
        with self.assertRaises(ValueError):
            validate(self.m)
