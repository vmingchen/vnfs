"""Summarize a run.py CSV, bootstrapping ratios of paired latencies."""
import csv
import math
import random
import statistics
import sys
from collections import defaultdict


def quantile(sorted_values, q):
    return sorted_values[math.ceil(q * len(sorted_values)) - 1]


def interval(ratios):
    rng = random.Random(63)
    estimates = [statistics.median(rng.choices(ratios, k=len(ratios))) for _ in range(2000)]
    estimates.sort()
    return quantile(estimates, .025), quantile(estimates, .975)


groups = defaultdict(lambda: defaultdict(dict))
for row in csv.DictReader(sys.stdin):
    key = tuple(row[k] for k in ("paths", "missing", "size", "pattern", "seed", "delay_ms"))
    mode = row.get("mode", "read")
    if mode not in ("read", "stat", "type", "size", "full"):
        raise ValueError("unsupported benchmark mode")
    if not row["pair"] or int(row["ns"]) <= 0:
        raise ValueError("expected a sample pair and positive latency")
    key += ("state_dir=" + row.get("state_dir", "0"), mode, row.get("depth", "1"))
    arm = groups[key][row["arm"]]
    if row["pair"] in arm:
        raise ValueError("duplicate pair")
    arm[row["pair"]] = row

if not groups:
    raise ValueError("no benchmark samples")

for case, arms in groups.items():
    expected = ("standard", "phased", "group") if case[-2] == "read" else ("standard", "group")
    if arms.keys() != set(expected) or any(
        rows.keys() != arms["standard"].keys() for rows in arms.values()
    ):
        raise ValueError("missing arm or unmatched samples")
    print(" ".join(case))
    pairs = arms["standard"]
    for name in expected:
        rows = arms[name]
        latencies = sorted(int(r["ns"]) / 1e6 for r in rows.values())
        median = statistics.median(latencies)
        p99 = f"{quantile(latencies, .99):.3f}" if len(rows) >= 1000 else "-"
        calls = statistics.median(int(r["calls"]) for r in rows.values())
        request = statistics.median(int(r["request_bytes"]) for r in rows.values())
        paths, misses, size = map(int, case[:3])
        cpu = [float(r["client_cpu_ns"]) / 1e6 for r in rows.values() if r.get("client_cpu_ns")]
        tcp = [int(r["tcp_bytes"]) for r in rows.values() if r.get("tcp_bytes")]
        server = [float(r["server_cpu_ns"]) / 1e6 for r in rows.values() if r.get("server_cpu_ns")]
        print(f"  {name}: n={len(rows)} p50/p95/p99_ms={median:.3f}/{quantile(latencies, .95):.3f}/{p99}"
              f" compounds={calls:g} request_bytes={request:g} paths/s={paths * 1000 / median:.0f}"
              + (f" MiB/s={(paths - misses) * size * 1000 / median / 2**20:.2f}" if case[-2] == "read" else "")
              + (f" tcp_bytes={statistics.median(tcp):g}" if tcp else "")
              + (f" server_cpu_ms={statistics.median(server):.3f}" if server else "")
              + (f" client_cpu_ms={statistics.median(cpu):.3f}" if cpu else ""))
    ratios = [int(pairs[i]["ns"]) / int(arms["group"][i]["ns"]) for i in pairs]
    low, high = interval(ratios)
    print(f"  paired speedup {statistics.median(ratios):.2f}x (95% CI {low:.2f}–{high:.2f})")
