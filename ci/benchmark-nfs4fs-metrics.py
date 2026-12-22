"""Compare optional metrics on and off for matched vector reads on a scratch export."""

import argparse
import json
import math
import time
import uuid
from contextlib import ExitStack
from statistics import median

from nfs4fs import Nfs4FileSystem


def measure(fs, batch, iterations):
    paths = list(batch)
    times = []
    for _ in range(iterations):
        start = time.perf_counter_ns()
        data = fs.cat(paths)
        times.append(time.perf_counter_ns() - start)
        if data != batch:
            raise ValueError("readback mismatch")
    return times


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", required=True)
    parser.add_argument("--minor", type=int, required=True, choices=(1, 2))
    parser.add_argument("--pairs", type=int, default=12)
    parser.add_argument("--iterations", type=int, default=50)
    args = parser.parse_args()
    if args.pairs < 2 or args.pairs % 2 or args.iterations < 1:
        parser.error("use an even number of pairs and positive iterations")
    root = "metrics-" + uuid.uuid4().hex
    batch = {f"/file-{i}": bytes([i]) * 4096 for i in range(8)}
    samples = [[], []]
    ratios = []
    with ExitStack() as stack:
        clients = [
            stack.enter_context(
                Nfs4FileSystem(
                    host=args.server,
                    auth="auth_sys",
                    minor_version=args.minor,
                    metrics=enabled,
                    root=root,
                    skip_instance_cache=True,
                    cache_type="none",
                    use_listings_cache=False,
                )
            )
            for enabled in (False, True)
        ]
        clients[0].mkdir("/", create_parents=False)
        stack.callback(clients[0].rm, "/", recursive=True)
        clients[0].pipe(batch)
        for fs in clients:
            measure(fs, batch, 10)
        for pair in range(args.pairs):
            for index in (pair % 2, 1 - pair % 2):
                samples[index].extend(measure(clients[index], batch, args.iterations))
            off, on = (median(values[-args.iterations :]) for values in samples)
            ratios.append(on / off)
        if not clients[1].stats()["rpc_calls"] or "rpc_calls" in clients[0].stats():
            raise ValueError("metrics configuration mismatch")
    result = dict(
        minor=args.minor,
        pairs=args.pairs,
        iterations=args.iterations,
        paired_median_percent=100 * (median(ratios) - 1),
        ratios=ratios,
    )
    for label, values in zip(("disabled", "enabled"), samples):
        values.sort()
        result[label] = dict(
            median_us=median(values) / 1000,
            p99_us=values[math.ceil(len(values) * 0.99) - 1] / 1000,
        )
    print(json.dumps(result))


if __name__ == "__main__":
    main()
