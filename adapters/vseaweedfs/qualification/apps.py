"""Read-only application qualification against the exact prepared dataset."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
from importlib.metadata import version
import json
import math
import multiprocessing
from pathlib import Path
import platform
import subprocess
import threading
import time

PARTITIONS = 4
ROWS = 1024
FILES = [f"part{i}.parquet" for i in range(PARTITIONS)]


def prepare(root):
    import pyarrow as pa
    import pyarrow.parquet as pq

    root.mkdir(mode=0o700)
    for i, name in enumerate(FILES):
        ids = list(range(i * ROWS, (i + 1) * ROWS))
        table = pa.table({"id": ids, "value": [n * 7 for n in ids], "other": ids})
        pq.write_table(table, root / name, row_group_size=128)


def check(actual, expected, label):
    if actual != expected:
        raise RuntimeError(f"{label} mismatch")


def reader(config):
    from vseaweedfs import SeaweedFileSystem

    return SeaweedFileSystem(**config)


def partition(config, index):
    # A process must construct its own connection after spawn.
    with reader(config) as fs:
        return hashlib.sha256(fs.cat_file("/" + FILES[index])).hexdigest()


class Samples:
    def __init__(self, config):
        self.config = config

    def __getitem__(self, index):
        return partition(self.config, index)

    def __len__(self):
        return PARTITIONS


def dask_partitions(config, digests):
    from distributed import Client, LocalCluster, Event, wait

    with (
        LocalCluster(
            n_workers=2, threads_per_worker=1, processes=True, dashboard_address=None
        ) as cluster,
        Client(cluster) as client,
    ):

        def run():
            futures = client.map(
                partition, [config] * PARTITIONS, range(PARTITIONS), pure=False
            )
            results = client.gather(futures)
            check(results, digests, "Dask partitions")

        run()
        # Hold a real worker, cancel the dependent read before dispatch,
        # then restart both worker processes and verify a fresh read.
        release = Event()
        blocked = client.submit(release.wait, timeout=30, pure=False)
        pending = client.submit(
            lambda _, cfg: partition(cfg, 0), blocked, config, pure=False
        )
        try:
            client.cancel(pending)
            check(pending.cancelled(), True, "Dask cancellation")
        finally:
            release.set()
        wait(blocked, timeout=30)
        client.restart(timeout=60)
        run()


def tables(fs):
    import pandas as pd
    import polars as pl
    import pyarrow.parquet as pq

    for i, name in enumerate(FILES):
        ids = range(i * ROWS, (i + 1) * ROWS)
        expected = [n * 7 for n in ids]
        cutoff = i * ROWS + ROWS // 2
        with fs.open("/" + name, "rb") as f:
            frame = pd.read_parquet(f, columns=["id", "value"], engine="pyarrow")
            check(frame.id.to_list(), list(ids), "Pandas ids")
            check(frame.value.to_list(), expected, "Pandas values")
        with fs.open("/" + name, "rb") as f:
            projected = pq.read_table(
                f, columns=["value"], filters=[("id", ">=", cutoff)]
            )
            check(
                projected.column("value").to_pylist(),
                expected[ROWS // 2 :],
                "Arrow filter",
            )
        with fs.open("/" + name, "rb") as f:
            lazy = pl.scan_parquet(f).filter(pl.col("id") >= cutoff).select("value")
            check(
                lazy.collect().get_column("value").to_list(),
                expected[ROWS // 2 :],
                "Polars filter",
            )


def rust(args, config):
    options = ["--plaintext"]
    if "ca_file" in config:
        options = [
            "--mtls",
            *[
                config[key]
                for key in ("ca_file", "cert_file", "key_file", "token_file")
            ],
        ]
        for endpoint in config.get("volume_endpoints", ()):
            options.extend(["--volume", endpoint])
    cmd = [args.rust, *options, config["host"], config["root"], args.verify, *FILES]
    # Two independent native readers of the same immutable generation.
    workers = []
    try:
        for _ in range(2):
            workers.append(subprocess.Popen(cmd, stdout=subprocess.DEVNULL))
        for worker in workers:
            check(worker.wait(timeout=90), 0, "Rust verifier")
    finally:
        for worker in workers:
            if worker.poll() is None:
                worker.kill()
            worker.wait()


def verify(args, config):
    import torch

    paths = ["/" + n for n in FILES]
    expected = {p: (args.verify / n).read_bytes() for p, n in zip(paths, FILES)}
    digests = [hashlib.sha256(data).hexdigest() for data in expected.values()]
    with reader(config) as fs:
        check(sorted(fs.glob("/part*.parquet")), paths, "glob")
        for _ in range(2):
            check(fs.cat(paths), expected, "bulk reuse")
        result = fs.cat([paths[0], "/missing"], on_error="return")
        check(result[paths[0]], expected[paths[0]], "mixed success")
        check(isinstance(result["/missing"], FileNotFoundError), True, "mixed failure")
        for path, data in expected.items():
            with fs.open(path, "rb") as stream:
                stream.seek(-32, 2)
                check(stream.read(), data[-32:], "seek")
                check(stream.read(), b"", "EOF")
        tables(fs)
        loader = torch.utils.data.DataLoader(
            Samples(config),
            num_workers=2,
            batch_size=None,
            multiprocessing_context="spawn",
            timeout=60,
        )
        check(list(loader), digests, "PyTorch samples")
        dask_partitions(config, digests)
        rust(args, config)
        check(fs.cat(paths), expected, "connection after worker restart")
    return digests


def measure(args, config):
    import psutil

    parent = psutil.Process()
    stop = threading.Event()
    peak = 0

    def sample():
        nonlocal peak
        while not stop.is_set():
            rss = parent.memory_info().rss
            for child in parent.children(recursive=True):
                try:
                    rss += child.memory_info().rss
                except psutil.NoSuchProcess:
                    continue
            peak = max(peak, rss)
            stop.wait(0.1)

    with ThreadPoolExecutor(max_workers=1) as executor:
        collector = executor.submit(sample)
        start = time.monotonic()
        try:
            hashes = verify(args, config)
        finally:
            stop.set()
            collector.result()
    elapsed = time.monotonic() - start
    if not peak:
        raise RuntimeError("missing memory samples")
    if multiprocessing.active_children():
        raise RuntimeError("application worker still alive")
    report = {
        "python": platform.python_version(),
        "architecture": platform.machine(),
        "versions": {
            n: version(n)
            for n in [
                "vseaweedfs",
                "vfsi-fsspec",
                "fsspec",
                "pandas",
                "polars",
                "pyarrow",
                "dask",
                "distributed",
                "torch",
            ]
        },
        "seconds": elapsed,
        "peak_process_tree_rss": peak,
        "sha256": hashes,
        "rows": ROWS * PARTITIONS,
        "max_seconds": args.max_seconds,
        "max_bytes": args.max_mib << 20,
    }
    report["passed"] = elapsed <= args.max_seconds and peak <= report["max_bytes"]
    print(json.dumps(report, sort_keys=True))
    return report["passed"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--prepare", type=Path)
    mode.add_argument("--verify", type=Path)
    parser.add_argument("--host")
    parser.add_argument("--root")
    security = parser.add_mutually_exclusive_group()
    security.add_argument("--plaintext", action="store_true")
    security.add_argument(
        "--mtls", type=Path, nargs=4, metavar=("CA", "CERT", "KEY", "TOKEN")
    )
    parser.add_argument("--volume", action="append", metavar="HOST:PORT")
    parser.add_argument("--rust", type=Path)
    parser.add_argument("--max-seconds", type=float)
    parser.add_argument("--max-mib", type=int)
    args = parser.parse_args()
    if args.volume and not args.mtls:
        parser.error("--volume requires --mtls")
    if args.prepare:
        prepare(args.prepare)
        return
    if not (
        args.host
        and args.root
        and args.rust
        and args.max_seconds
        and math.isfinite(args.max_seconds)
        and args.max_seconds > 0
        and args.max_mib
        and args.max_mib > 0
        and (args.plaintext or args.mtls)
    ):
        parser.error(
            "verification requires host, root, Rust verifier, transport and positive resource budgets"
        )
    config = {"host": args.host, "root": args.root}
    if args.mtls:
        if args.volume:
            config["volume_endpoints"] = args.volume
        config.update(
            zip(
                ("ca_file", "cert_file", "key_file", "token_file"),
                [str(path.resolve(strict=True)) for path in args.mtls],
            )
        )
    if not measure(args, config):
        raise SystemExit(1)


if __name__ == "__main__":
    main()
