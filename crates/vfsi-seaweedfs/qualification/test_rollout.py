"""Synthetic rehearsal. No owner decisions or deployment credentials."""

import json
import unittest
from copy import deepcopy
from pathlib import Path

from rollout import GATES, METRICS, PHASES, audit
from support import unique, validate

SHA = "a" * 64


class Rehearsal(unittest.TestCase):
    def setUp(self):
        self.matrix = json.loads(Path(__file__).with_name("matrix.json").read_text())
        row = self.matrix["configurations"][0]
        caps = ("transport", "rust", "python", "rust-cache", "python-cache")
        row.update(
            topology="multi-host",
            identity="synthetic-deployment",
            transport="mtls",
            capabilities=dict.fromkeys(caps, "supported"),
        )
        self.matrix["configurations"].append(
            dict(
                row,
                id="base",
                cache="disabled",
                capabilities=dict.fromkeys(
                    ("transport", "rust", "python"), "supported"
                ),
            )
        )
        self.record = {
            "id": row["id"],
            "capability": "python-cache",
            "immutable": True,
            "owner": "fixture",
            "on_call": "operator",
            "rollback_authority": "operator",
            "rollback_drill": SHA,
            "matrix_sha256": validate(self.matrix),
            "candidate_sha256": SHA,
            "budgets": dict.fromkeys(METRICS, 1),
            "observations": [],
            "decisions": {
                cap: {
                    "approved_by": "fixture",
                    "prior_rollout": {
                        "id": row["id"] if cap.endswith("-cache") else "base",
                        "sha256": SHA,
                        "candidate_sha256": SHA,
                        "capability": cap,
                    },
                    "gates": {k: {"status": "pass", "sha256": SHA} for k in GATES},
                }
                for cap in caps
            },
        }
        self.now = 1
        for phase, percent, hours in PHASES:
            stop = self.now + max(1, hours * 3600)
            self.record["observations"].append(
                {
                    "phase": phase,
                    "percent": percent,
                    "start": self.now,
                    "stop": stop,
                    "approved_by": "fixture",
                    "dashboard_sha256": SHA,
                    "requests": 100,
                    "continuous": True,
                    "mismatches": 0,
                    "unauthorized": 0,
                    "sustained_growth": 0,
                    "breaches": 0,
                    "maxima": dict.fromkeys(METRICS, 0),
                }
            )
            self.now = stop

    def test_disposable_identity(self):
        for row in self.matrix["configurations"]:
            row["identity"] = "disposable"
        self.record["matrix_sha256"] = validate(self.matrix)
        with self.assertRaisesRegex(ValueError, "test identity"):
            audit(self.matrix, self.record, SHA, self.now)

    def test_missing_observation_day(self):
        for phase in self.record["observations"][1:]:
            phase["start"] += 86400
            phase["stop"] += 86400
        with self.assertRaisesRegex(ValueError, "invalid observation"):
            audit(self.matrix, self.record, SHA, self.now + 86400)

    def test_progression(self):
        for index, expected in enumerate([p[0] for p in PHASES] + ["monitor"]):
            record = deepcopy(self.record)
            del record["observations"][index:]
            self.assertEqual(audit(self.matrix, record, SHA, self.now), expected)

    def test_rollback(self):
        for field, value in (
            ("mismatches", 1),
            ("unauthorized", 1),
            ("sustained_growth", 1),
            ("breaches", 1),
            ("requests", 0),
            ("continuous", False),
            ("approved_by", ""),
            ("start", 2),
            ("percent", 100),
            ("phase", "general"),
        ):
            record = deepcopy(self.record)
            record["observations"][0][field] = value
            with self.subTest(field=field), self.assertRaises(ValueError):
                audit(self.matrix, record, SHA, self.now)
        for metric in METRICS:
            for value in [True, float("nan"), 2]:
                record = deepcopy(self.record)
                record["observations"][1]["maxima"][metric] = value
                with self.assertRaises(ValueError):
                    audit(self.matrix, record, SHA, self.now)

    def test_dependencies(self):
        for cap in self.record["decisions"]:
            for gate in GATES:
                record = deepcopy(self.record)
                record["decisions"][cap]["gates"][gate]["status"] = "untested"
                with self.assertRaises(ValueError):
                    audit(self.matrix, record, SHA, self.now)

    def test_uncached_predecessor_must_match(self):
        self.matrix["configurations"][-1]["server"] = "different"
        self.record["matrix_sha256"] = validate(self.matrix)
        with self.assertRaisesRegex(ValueError, "predecessor"):
            audit(self.matrix, self.record, SHA, self.now)

    def test_freeze(self):
        with self.assertRaises(ValueError):
            unique([("id", "a"), ("id", "b")])
        with self.assertRaises(ValueError):
            audit(self.matrix, self.record, "b" * 64, self.now)
        self.matrix["configurations"][0]["cache"] = "ttl"
        with self.assertRaises(ValueError):
            audit(self.matrix, self.record, SHA, self.now)

    def test_no_writes_or_loopback(self):
        self.record["capability"] = "writes"
        with self.assertRaises(ValueError):
            audit(self.matrix, self.record, SHA, self.now)
        self.record["capability"] = "python-cache"
        self.matrix["configurations"][0]["topology"] = "isolated-loopback"
        self.record["matrix_sha256"] = validate(self.matrix)
        with self.assertRaises(ValueError):
            audit(self.matrix, self.record, SHA, self.now)
