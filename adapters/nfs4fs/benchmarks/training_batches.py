#!/usr/bin/env python3
"""Measure ordered consumption of shuffled batches of independent NFS files."""

from __future__ import annotations

import argparse
import hashlib
import json
import multiprocessing
import random
import statistics
import tempfile
import time
from collections import deque
from concurrent.futures import ProcessPoolExecutor
from contextlib import ExitStack
from itertools import islice
from multiprocessing.util import Finalize
from pathlib import Path

import fsspec

SCALAR_CASES = ("kernel", "nfs4fs-scalar")
_reader = None


def _mount_transmissions(mount_root: Path) -> int:
    """Sum per-operation RPC transmissions for the selected Linux NFS mount."""
    with open("/proc/self/mountstats", encoding="utf-8") as stats:
        return _parse_mount_transmissions(stats, mount_root)


def _parse_mount_transmissions(lines, mount_root: Path) -> int:
    # mountstats escapes whitespace and backslashes like /proc/mounts.
    mount = str(mount_root).replace("\\", r"\134").replace(" ", r"\040")
    mount = mount.replace("\t", r"\011").replace("\n", r"\012")
    selected = False
    per_op = False
    total = 0
    for line in lines:
        if line.startswith("device "):
            if per_op:
                return total
            selected = f" mounted on {mount} with fstype nfs" in line
        elif selected and line.strip() == "per-op statistics":
            per_op = True
        elif per_op:
            fields = line.split()
            if len(fields) >= 3 and fields[0].endswith(":"):
                total += int(fields[2])
    if per_op:
        return total
    raise ValueError(f"no NFS RPC statistics found for mount {mount_root}")


def _make_fixture(
    directory: Path, files: int, min_bytes: int, max_bytes: int, seed: int
):
    rng = random.Random(seed)
    samples = []
    for index in range(files):
        name = f"{index:08d}.bin"
        payload = rng.randbytes(rng.randint(min_bytes, max_bytes))
        (directory / name).write_bytes(payload)
        samples.append((name, hashlib.sha256(payload).digest(), len(payload)))
    return samples


def _batches(samples, batch_size: int, seed: int):
    ordered = list(samples)
    random.Random(seed).shuffle(ordered)
    return [ordered[i : i + batch_size] for i in range(0, len(ordered), batch_size)]


def _read_budget(epochs, batch_api):
    if batch_api == "cat":
        return max(
            sum(size for _, _, size in batch) for epoch in epochs for batch in epoch
        )
    return max(size for epoch in epochs for batch in epoch for _, _, size in batch)


class Reader:
    def __init__(
        self, case, host, remote_root, prefix, kernel_directory, batch_size, read_budget
    ):
        self.case = case
        if case == "kernel":
            self.fs = fsspec.filesystem("file", skip_instance_cache=True)
            self.directory = str(kernel_directory)
        else:
            self.directory = f"/{prefix}"
            with ExitStack() as setup:
                self.fs = setup.enter_context(
                    fsspec.filesystem(
                        "nfs4",
                        host=host,
                        root=remote_root,
                        auth="auth_sys",
                        batch_size=batch_size,
                        read_all_max_total_bytes=read_budget,
                        skip_instance_cache=True,
                    )
                )
                # Only spawned workers connect during the first-batch wait.
                # Both execution modes exclude setup from read RPC counts.
                self.fs._client.rpc_stats()
                setup.pop_all()

    def read(self, batch):
        paths = [f"{self.directory}/{name}" for name, _, _ in batch]
        started = time.perf_counter_ns()
        if self.case == "nfs4fs-cat":
            by_path = self.fs.cat(paths)
            payloads = [by_path[path] for path in paths]
        elif self.case == "nfs4fs-open-many":
            opens = [fsspec.core.OpenFile(self.fs, path, mode="rb") for path in paths]
            files = self.fs.open_many(opens, cache_type="none")
            try:
                payloads = [file.read() for file in files]
            except BaseException as primary:
                try:
                    self.fs.commit_many(files)
                except BaseException as cleanup:
                    if cleanup is not primary:
                        raise primary from cleanup
                raise
            else:
                self.fs.commit_many(files)
        else:
            payloads = []
            for path in paths:
                kwargs = {} if self.case == "kernel" else {"cache_type": "none"}
                with self.fs.open(path, "rb", **kwargs) as stream:
                    payloads.append(stream.read())
        read_ns = time.perf_counter_ns() - started
        rpcs = 0 if self.case == "kernel" else self.fs._client.rpc_stats()[0]
        if len(payloads) != len(batch):
            raise ValueError(f"{self.case} returned the wrong number of payloads")
        for path, payload, (_, expected, size) in zip(paths, payloads, batch):
            if len(payload) != size or hashlib.sha256(payload).digest() != expected:
                raise ValueError(f"{self.case} payload mismatch for {path}")
        return read_ns, rpcs


def _init_worker(*args):
    global _reader
    _reader = Reader(*args)
    if _reader.case != "kernel":
        Finalize(None, _reader.fs.close, exitpriority=0)


def _read_worker(batch):
    return _reader.read(batch)


def _run_epoch(batches, reader, pool, prefetch, mount_root):
    before = _mount_transmissions(mount_root) if mount_root is not None else 0
    started = time.perf_counter_ns()
    start_unix_ns = time.time_ns()
    next_batch = started
    reads_ms, waits_ms = [], []
    rpcs = 0

    def record(result):
        nonlocal rpcs, next_batch
        delivered = time.perf_counter_ns()
        read_ns, batch_rpcs = result
        waits_ms.append((delivered - next_batch) / 1e6)
        reads_ms.append(read_ns / 1e6)
        rpcs += batch_rpcs
        next_batch = delivered

    if pool is None:
        for batch in batches:
            record(reader.read(batch))
    else:
        queued = iter(batches)
        pending = deque(
            pool.submit(_read_worker, batch) for batch in islice(queued, prefetch)
        )
        while pending:
            record(pending.popleft().result())
            batch = next(queued, None)
            if batch is not None:
                pending.append(pool.submit(_read_worker, batch))

    end_unix_ns = time.time_ns()
    elapsed_s = (time.perf_counter_ns() - started) / 1e9
    if mount_root is not None:
        rpcs = _mount_transmissions(mount_root) - before
        if rpcs < 0:
            raise RuntimeError("kernel NFS counters reset during measurement")
    return {
        "elapsed_s": elapsed_s,
        "read_ms": reads_ms,
        "wait_ms": waits_ms,
        "read_rpcs": rpcs,
        "start_unix_ns": start_unix_ns,
        "end_unix_ns": end_unix_ns,
    }


def _summary(epochs, files, payload_bytes):
    def p95(values):
        if len(values) == 1:
            return values[0]
        return statistics.quantiles(values, n=20, method="inclusive")[18]

    total_seconds = sum(e["elapsed_s"] for e in epochs)
    return {
        "samples_per_s": files * len(epochs) / total_seconds,
        "mib_per_s": payload_bytes * len(epochs) / (1024**2 * total_seconds),
        "first_batch_ms_median": statistics.median(e["wait_ms"][0] for e in epochs),
        "batch_wait_ms_p50": statistics.median(
            ms for e in epochs for ms in e["wait_ms"]
        ),
        "batch_wait_ms_p95": p95([ms for e in epochs for ms in e["wait_ms"]]),
        "batch_read_ms_p95": p95([ms for e in epochs for ms in e["read_ms"]]),
        "read_rpcs_per_epoch": [e["read_rpcs"] for e in epochs],
        "read_rpcs_per_1000_samples": sum(e["read_rpcs"] for e in epochs)
        * 1000
        / files
        / len(epochs),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", default="127.0.0.1:2049")
    parser.add_argument(
        "--fixture-root", type=Path, required=True, help="server-local export path"
    )
    parser.add_argument("--mount-root", type=Path, default=Path("/mnt/nfs"))
    parser.add_argument("--remote-root", default="", help="prefix within the export")
    parser.add_argument("--files", type=int, default=512)
    parser.add_argument("--min-kib", type=int, default=16)
    parser.add_argument("--max-kib", type=int, default=64)
    parser.add_argument("--batch-size", type=int, default=32)
    parser.add_argument(
        "--batch-api", choices=("open-many", "cat"), default="open-many"
    )
    parser.add_argument("--workers", type=int, default=0)
    parser.add_argument(
        "--prefetch", type=int, default=2, help="queued batches per worker"
    )
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--epochs", type=int, default=2)
    parser.add_argument("--seed", type=int, default=1729)
    args = parser.parse_args()
    if (
        min(
            args.files,
            args.min_kib,
            args.batch_size,
            args.prefetch,
            args.rounds,
            args.epochs,
        )
        <= 0
    ):
        parser.error(
            "file, size, batch, prefetch, round, and epoch counts must be positive"
        )
    if args.max_kib < args.min_kib or args.workers < 0:
        parser.error(
            "maximum size must be at least minimum size and workers must be nonnegative"
        )
    mount_root = args.mount_root.absolute()
    _mount_transmissions(mount_root)
    fixture_root = args.fixture_root.resolve()
    prefix = args.remote_root.strip("/")
    if ".." in Path(prefix).parts:
        parser.error("--remote-root cannot contain '..'")
    if fixture_root == mount_root or mount_root in fixture_root.parents:
        parser.error("--fixture-root must be a server-local path outside --mount-root")

    batch_case = f"nfs4fs-{args.batch_api}"
    cases = (*SCALAR_CASES, batch_case)
    report = {case: [] for case in cases}
    with tempfile.TemporaryDirectory(
        prefix="nfs4fs-training-", dir=fixture_root / prefix
    ) as scratch:
        fixture = Path(scratch)
        # temp directories default to 0700, which prevents access through an
        # export that maps the client's UID or GID.
        fixture.chmod(0o755)
        mounted = mount_root / prefix / fixture.name
        probe = fixture / "mapping-probe"
        probe.write_bytes(fixture.name.encode())
        with fsspec.filesystem(
            "nfs4",
            host=args.host,
            root=prefix,
            auth="auth_sys",
            skip_instance_cache=True,
        ) as fs:
            expected_probe = probe.read_bytes()
            if (
                fs.cat_file(f"/{fixture.name}/{probe.name}") != expected_probe
                or (mounted / probe.name).read_bytes() != expected_probe
            ):
                raise RuntimeError("the two clients do not see the same fixture export")

        for round_index in range(args.rounds):
            directory = fixture / str(round_index)
            directory.mkdir()
            samples = _make_fixture(
                directory,
                args.files,
                args.min_kib * 1024,
                args.max_kib * 1024,
                args.seed,
            )
            epochs = [
                _batches(
                    samples, args.batch_size, args.seed + round_index * args.epochs + i
                )
                for i in range(args.epochs)
            ]
            read_budget = _read_budget(epochs, args.batch_api)
            first = round_index % len(cases)
            order = cases[first:] + cases[:first]
            for case in order:
                kernel_mount = mount_root if case == "kernel" else None
                reader_args = (
                    case,
                    args.host,
                    prefix,
                    f"{fixture.name}/{directory.name}",
                    mounted / directory.name,
                    args.batch_size,
                    read_budget,
                )
                if args.workers:
                    with ProcessPoolExecutor(
                        max_workers=args.workers,
                        mp_context=multiprocessing.get_context("spawn"),
                        initializer=_init_worker,
                        initargs=reader_args,
                    ) as pool:
                        report[case].append(
                            [
                                _run_epoch(
                                    batches,
                                    None,
                                    pool,
                                    args.workers * args.prefetch,
                                    kernel_mount,
                                )
                                for batches in epochs
                            ]
                        )
                else:
                    reader = Reader(*reader_args)
                    with ExitStack() as cleanup:
                        if case != "kernel":
                            cleanup.enter_context(reader.fs)
                        report[case].append(
                            [
                                _run_epoch(batches, reader, None, 0, kernel_mount)
                                for batches in epochs
                            ]
                        )
                if report[case][-1][0]["read_rpcs"] <= 0:
                    raise RuntimeError(
                        f"no NFS read RPCs observed for {case} on fresh paths"
                    )
            # Every timed read above must match the same seeded fixture manifest.
            for path in directory.iterdir():
                path.unlink()
            directory.rmdir()

    payload_bytes = sum(size for _, _, size in samples)
    config = vars(args).copy()
    config["fixture_root"] = str(fixture_root)
    config["mount_root"] = str(mount_root)
    print(
        json.dumps(
            {
                "parameters": config,
                "payload_bytes_per_epoch": payload_bytes,
                "payload_parity": True,
                "rpc_sources": {
                    "kernel": "mountstats transmissions",
                    "nfs4fs-scalar": "native client RPCs",
                    batch_case: "native client RPCs",
                },
                "summary": {
                    case: {
                        "first_epoch": _summary(
                            [epochs[0] for epochs in rounds], args.files, payload_bytes
                        ),
                        **(
                            {
                                "repeat_epochs": _summary(
                                    [
                                        epoch
                                        for epochs in rounds
                                        for epoch in epochs[1:]
                                    ],
                                    args.files,
                                    payload_bytes,
                                )
                            }
                            if args.epochs > 1
                            else {}
                        ),
                    }
                    for case, rounds in report.items()
                },
                "rounds": report,
            },
            indent=2,
        )
    )


if __name__ == "__main__":
    main()
