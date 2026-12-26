"""Validate the frozen matrix and report coverage. Never authorizes deployment."""

import argparse
import hashlib
import json
from pathlib import Path

DEPENDENCIES = {
    "transport": (),
    "rust": (),
    "rust-cache": ("rust",),
    "python": ("rust",),
    "python-cache": ("rust-cache", "python"),
    "writes": (),
    "tree": ("writes",),
}
FIELDS = [
    "id",
    "os",
    "architecture",
    "client",
    "runtime",
    "server",
    "store",
    "topology",
    "transport",
    "identity",
    "layout",
    "cache",
]


def unique(pairs):
    values = dict(pairs)
    if len(values) != len(pairs):
        raise ValueError("duplicate JSON key")
    return values


def fingerprint(data):
    return hashlib.sha256(
        json.dumps(
            data, sort_keys=True, separators=(",", ":"), allow_nan=False
        ).encode()
    ).hexdigest()


def validate(matrix):
    if (
        type(matrix.get("schema")) is not int
        or matrix.get("schema") != 1
        or not matrix.get("configurations")
    ):
        raise ValueError("empty or invalid support matrix")
    seen = set()
    for row in matrix["configurations"]:
        if any(
            not isinstance(row.get(key), str) or not row[key].strip() for key in FIELDS
        ):
            raise ValueError("configuration field missing")
        if (
            row["id"] in seen
            or type(row.get("replicas")) is not int
            or row["replicas"] < 1
        ):
            raise ValueError("duplicate ID or invalid replication")
        seen.add(row["id"])
        if row["cache"] not in ("disabled", "ttl", "watched", "block"):
            raise ValueError("unknown cache policy")
        caps = row["capabilities"]
        if not caps or set(caps) - DEPENDENCIES.keys():
            raise ValueError("invalid capabilities")
        if row["transport"] not in ("plaintext", "tls", "mtls"):
            raise ValueError("invalid transport")
        for cap, status in caps.items():
            if status not in ("supported", "experimental", "unsupported"):
                raise ValueError("unknown intended status")
            if status == "unsupported":
                continue
            deps = DEPENDENCIES[cap]
            if cap != "transport" and row["transport"] != "plaintext":
                deps += ("transport",)
            if any(
                caps.get(d) not in ("experimental", "supported")
                or (status == "supported" and caps[d] != "supported")
                for d in deps
            ):
                raise ValueError("missing required capability")
            if cap in ("writes", "tree") and (
                row["transport"] != "plaintext"
                or row["topology"] != "isolated-loopback"
                or status == "supported"
            ):
                raise ValueError("writable transport has no production approval")
            if cap == "transport" and row["transport"] == "plaintext":
                raise ValueError("plaintext cannot qualify authenticated transport")
            if cap.endswith("-cache") and row["cache"] == "disabled":
                raise ValueError("cache policy missing")
    return fingerprint(matrix)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("matrix", type=Path)
    parser.add_argument("--expect", help="frozen matrix digest")
    args = parser.parse_args()
    matrix = json.loads(args.matrix.read_bytes(), object_pairs_hook=unique)
    sha = validate(matrix)
    if args.expect is not None and sha != args.expect:
        parser.error("configuration changed after freeze")
    print(
        json.dumps(
            {
                "matrix_sha256": sha,
                "results": [
                    {
                        "id": r["id"],
                        "capability": k,
                        "intended": v,
                        "result": "untested",
                    }
                    for r in matrix["configurations"]
                    for k, v in r["capabilities"].items()
                ],
            },
            indent=2,
        )
    )


if __name__ == "__main__":
    main()
