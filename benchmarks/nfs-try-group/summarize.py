"""Summarize a run.py CSV, bootstrapping ratios of paired latencies."""
import csv
import math
import random
import statistics
import sys
from collections import defaultdict


def quantile(values, q):
    return sorted(values)[math.ceil(q * len(values)) - 1]


def interval(ratios):
    rng = random.Random(63)
    estimates = [statistics.median(rng.choices(ratios, k=len(ratios))) for _ in range(2000)]
    return quantile(estimates, .025), quantile(estimates, .975)


groups = defaultdict(lambda: defaultdict(dict))
for row in csv.DictReader(sys.stdin):
    key = tuple(row[k] for k in ("paths", "missing", "size", "pattern", "seed", "delay_ms"))
    key += ("state_dir=" + row.get("state_dir", "0"),)
    arm = groups[key][row["arm"]]
    if row["pair"] in arm:
        raise ValueError("duplicate pair")
    arm[row["pair"]] = row

for case, arms in groups.items():
    print(" ".join(case))
    pairs = arms["standard"]
    for name in ("standard", "phased", "group"):
        rows = arms[name]
        if not rows or rows.keys() != pairs.keys():
            raise ValueError("missing arm or unmatched samples")
        latencies = [int(r["ns"]) / 1e6 for r in rows.values()]
        median = statistics.median(latencies)
        p99 = f"{quantile(latencies, .99):.3f}" if len(rows) >= 1000 else "-"
        calls = statistics.median(int(r["calls"]) for r in rows.values())
        request = statistics.median(int(r["request_bytes"]) for r in rows.values())
        paths, misses, size = map(int, case[:3])
        cpu = [float(r["client_cpu_ns"]) / 1e6 for r in rows.values() if r.get("client_cpu_ns")]
        print(f"  {name}: n={len(rows)} p50/p95/p99_ms={median:.3f}/{quantile(latencies, .95):.3f}/{p99}"
              f" compounds={calls:g} request_bytes={request:g} paths/s={paths * 1000 / median:.0f}"
              f" MiB/s={(paths - misses) * size * 1000 / median / 2**20:.2f}"
              + (f" client_cpu_ms={statistics.median(cpu):.3f}" if cpu else ""))
    ratios = [int(pairs[i]["ns"]) / int(arms["group"][i]["ns"]) for i in pairs]
    low, high = interval(ratios)
    print(f"  paired speedup {statistics.median(ratios):.2f}x (95% CI {low:.2f}–{high:.2f})")
