"""Audit a previously signed read-only rollout record. Never touches traffic."""

import argparse
import hashlib
import json
import math
import re
import time
from pathlib import Path

from support import DEPENDENCIES, unique, validate

PHASES = (
    ("shadow", 0, 24),
    ("canary", 1, 24),
    ("limited", 10, 48),
    ("expanded", 50, 72),
    ("general", 100, 0),
)
METRICS = {"p99_ms", "error_fraction", "retries_per_request", "freshness_ms", "rss_mib"}
GATES = set("GHIJKLM")


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def digest(value):
    require(
        isinstance(value, str) and re.fullmatch("[0-9a-f]{64}", value),
        "invalid evidence digest",
    )
    return value


def number(x):
    return type(x) in (int, float) and math.isfinite(x) and x >= 0


def dependencies(cap):
    result = {cap}
    for parent in DEPENDENCIES[cap]:
        result.update(dependencies(parent))
    return result


def configuration(row):
    return {k: v for k, v in row.items() if k not in ("id", "capabilities", "cache")}


def audit(matrix, record, candidate, now):
    require(validate(matrix) == record["matrix_sha256"], "changed matrix")
    require(digest(candidate) == record["candidate_sha256"], "different candidate")
    row = next(
        (row for row in matrix["configurations"] if row["id"] == record["id"]), None
    )
    require(
        row and row["topology"] == "multi-host" and row["transport"] in ("tls", "mtls"),
        "deployment needs secure multi-host evidence",
    )
    require(row["identity"].strip().casefold() != "disposable", "test identity")
    capability = record["capability"]
    require(
        capability in {"rust", "rust-cache", "python", "python-cache"},
        "only read paths are eligible",
    )
    require(
        (row["cache"] != "disabled") == capability.endswith("-cache"),
        "wrong cache policy",
    )
    for key in ("owner", "on_call", "rollback_authority"):
        require(isinstance(record[key], str) and record[key].strip(), "missing owner")
    require(record["immutable"] is True, "start with immutable data")
    digest(record["rollback_drill"])
    for cap in dependencies(capability) | {"transport"}:
        require(
            row["capabilities"].get(cap) == "supported",
            "unsupported or experimental dependency",
        )
        decision = record["decisions"][cap]
        require(decision["approved_by"] == record["owner"], "missing owner decision")
        require(set(decision["gates"]) == GATES, "incomplete gate inventory")
        for result in decision["gates"].values():
            require(result["status"] == "pass", "failed or untested gate")
            digest(result["sha256"])
        if cap != capability and cap != "transport":
            prior = decision["prior_rollout"]
            digest(prior["sha256"])
            require(
                prior["candidate_sha256"] == candidate and prior["capability"] == cap,
                "different predecessor candidate or capability",
            )
            predecessor = next(
                (
                    item
                    for item in matrix["configurations"]
                    if item["id"] == prior["id"]
                ),
                None,
            )
            policy = row["cache"] if cap.endswith("-cache") else "disabled"
            require(
                predecessor
                and predecessor["capabilities"].get(cap) == "supported"
                and predecessor["cache"] == policy
                and configuration(row) == configuration(predecessor),
                "predecessor configuration missing or changed",
            )
    budgets = record["budgets"]
    require(
        set(budgets) == METRICS
        and all(number(v) for v in budgets.values())
        and budgets["error_fraction"] <= 1,
        "incomplete service limits",
    )
    phases = record["observations"]
    require(
        isinstance(phases, list) and len(phases) <= len(PHASES), "invalid phase list"
    )
    end = None
    for entry, (name, percent, hours) in zip(phases, PHASES):
        require(
            entry["phase"] == name
            and type(entry["percent"]) is int
            and entry["percent"] == percent,
            "unexpected traffic phase",
        )
        require(entry["approved_by"] == record["owner"], "phase lacks owner signoff")
        digest(entry["dashboard_sha256"])
        start, stop = entry["start"], entry["stop"]
        require(
            type(start) is int
            and type(stop) is int
            and 0 <= start < stop <= now
            and (end is None or start == end)
            and stop - start >= 3600 * hours,
            "invalid observation window",
        )
        end = stop
        require(
            type(entry["requests"]) is int
            and entry["requests"] > 0
            and entry["continuous"] is True,
            "missing traffic or telemetry",
        )
        for key in ("mismatches", "unauthorized", "sustained_growth", "breaches"):
            require(
                type(entry[key]) is int and entry[key] == 0, "rollback due to " + key
            )
        maxima = entry["maxima"]
        require(
            set(maxima) == METRICS
            and all(number(x) and x <= budgets[key] for key, x in maxima.items()),
            "service limit exceeded",
        )
    return PHASES[len(phases)][0] if len(phases) < len(PHASES) else "monitor"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("matrix", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("record", type=Path)
    parser.add_argument(
        "--reviewed-sha256",
        required=True,
        help="digest from independently verified owner signoff",
    )
    args = parser.parse_args()
    try:
        raw = args.record.read_bytes()
        require(
            hashlib.sha256(raw).hexdigest() == args.reviewed_sha256, "unreviewed record"
        )
        result = audit(
            json.loads(args.matrix.read_bytes(), object_pairs_hook=unique),
            json.loads(raw, object_pairs_hook=unique),
            hashlib.sha256(args.candidate.read_bytes()).hexdigest(),
            time.time(),
        )
    except (KeyError, ValueError, TypeError, OSError, OverflowError, AttributeError):
        parser.error(
            "hold or roll back to incumbent. Check evidence, approvals and service budgets."
        )
    print("Next phase for owner review:", result)


if __name__ == "__main__":
    main()
