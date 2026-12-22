"""Summarize paired.py JSONL with paired bootstrap intervals and sparse-tail labels."""

import json
import math
import random
import sys
from statistics import median

from paired import CASES, KEYS

CLIENTS = ("kernel", "local", "release", "candidate")


def summary(stream):
    rows = [json.loads(line) for line in stream]
    if [r["client"] for r in rows[:4]] != list(CLIENTS) or any(
        r["case"] != "setup" for r in rows[:4]
    ):
        raise ValueError("missing setup measurements")
    setup = {r["client"]: r["setup_ns"] for r in rows[:4]}
    data = rows[4:]
    count, remainder = divmod(len(data), len(CASES) * 4)
    if remainder or count < 31:
        raise ValueError("incomplete run")
    samples = iter(data)
    rng = random.Random(1729)
    for case in CASES:
        groups = {k: [] for k in CLIENTS}
        for i in range(count):
            for k in (reversed(CLIENTS) if i % 2 else CLIENTS):
                row = next(samples)
                if (row["case"], row["client"], row["trial"]) != (case, k, i):
                    raise ValueError("unpaired trials")
                groups[k].append(row)
        times = {k: [r["ns"] for r in a[1:]] for k, a in groups.items()}
        ratios = [a / b for a, b in zip(times["candidate"], times["release"])]
        boot = sorted(median(rng.choices(ratios, k=len(ratios))) for _ in range(2000))
        print(f"\n### {case}\n")
        print(
            f"Candidate / release paired latency ratio {median(ratios):.3f} (95% interval {boot[49]:.3f}–{boot[1949]:.3f}).\n"
        )
        print(
            "| Client | p50 ms | p95 ms | p99 ms | jobs/s | CPU ms | RSS MiB | RPC/file | Setup + first ms |"
        )
        print("|---|---|---|---|---|---|---|---|---|")
        files = {
            "small": 16,
            "training": 16,
            "write": 16,
            "mixed": 17,
            "list": len(KEYS),
        }.get(case, 1)
        for k, a in groups.items():
            t = sorted(times[k])
            tail = (
                f"{t[math.ceil(.99*len(t))-1]/1e6:.3f}"
                if len(t) >= 10000
                else "inconclusive"
            )
            cpu = median(r["cpu_ns"] for r in a[1:]) / 1e6
            rss = max(r["rss_kib"] for r in a) / 1024
            calls = median(r["calls"] for r in a[1:]) / files
            short = (setup[k] + a[0]["ns"]) / 1e6
            print(
                f"| {k} | {median(t)/1e6:.3f} | {t[math.ceil(.95*len(t))-1]/1e6:.3f} | {tail} | {1e9/median(t):.1f} | {cpu:.3f} | {rss:.1f} | {calls:.2f} | {short:.3f} |"
            )


if __name__ == "__main__":
    summary(sys.stdin)
