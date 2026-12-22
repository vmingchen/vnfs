"""Mixed-operation check for a disposable writable Linux NFS export.

Run with an external job timeout. Emit one JSON record per checkpoint. The
worker and control processes start before constructing any filesystem.
"""

import argparse
import ctypes
import gc
import json
import math
import multiprocessing
import os
import random
import tempfile
import time
import tracemalloc
import uuid
from pathlib import Path

import fsspec


def emit(**fields):
    os.write(1, (json.dumps(fields, sort_keys=True) + "\n").encode())


class Heap(ctypes.Structure):
    # glibc mallinfo2, available since glibc 2.33.
    _fields_ = [
        (key, ctypes.c_size_t)
        for key in "arena ordblks smblks hblks hblkhd usmblks fsmblks uordblks fordblks keepcost".split()
    ]


def resources(spool):
    gc.collect()
    links = []
    for path in Path("/proc/self/fd").iterdir():
        try:
            links.append(os.readlink(path))
        except FileNotFoundError:
            continue
    libc = ctypes.CDLL(None)
    native = None
    if hasattr(libc, "mallinfo2"):
        libc.mallinfo2.restype = Heap
        heap = libc.mallinfo2()
        native = heap.uordblks + heap.hblkhd
    tcp = {
        line.split()[9]
        for table in ("tcp", "tcp6")
        if Path("/proc/net", table).exists()
        for line in Path("/proc/net", table).read_text().splitlines()[1:]
    }
    return dict(
        tcp=sum(x.startswith("socket:[") and x[8:-1] in tcp for x in links),
        rss=int(Path("/proc/self/statm").read_text().split()[1])
        * os.sysconf("SC_PAGE_SIZE"),
        python_bytes=tracemalloc.get_traced_memory()[0],
        allocator_bytes=native,
        fds=len(links),
        threads=len(os.listdir("/proc/self/task")),
        sockets=sum(x.startswith("socket:") for x in links),
        spool_files=sum(x.startswith(spool + "/") for x in links)
        + len(os.listdir(spool)),
    )


def exercise(fs, rng, payloads):
    choice = rng.randrange(6)
    if choice in (0, 3):
        if choice == 0:
            fs.invalidate_cache("/")
        names = sorted(Path(name).name for name in fs.ls("/", detail=False))
        if names != ["a", "b"]:
            raise AssertionError("wrong listing")
    elif choice == 1:
        marker = rng.getrandbits(64).to_bytes(8, "big")
        for path, data in payloads.items():
            payloads[path] = marker + data[8:]
        with fs.transaction:
            fs.pipe(payloads)
        if fs.cat(list(payloads)) != payloads:
            raise AssertionError("transaction readback mismatch")
    elif choice == 2:
        with fs.open("/a", "rb") as reader:
            if reader.read() != payloads["/a"]:
                raise AssertionError("wrong stream")
    elif fs.cat(list(payloads)) != payloads:
        raise AssertionError("wrong contents")


def worker(args, index):
    tracemalloc.start()
    rng = random.Random(args.seed + index)
    failures = set()
    with tempfile.TemporaryDirectory() as spool:
        tempfile.tempdir = spool
        # Warm the process-wide RPC event loop, including its socket pair.
        # Track live TCP sockets separately so a leak during warmup also fails.
        if index:
            with fsspec.filesystem(
                "nfs4",
                host=args.server,
                minor_version=args.minor,
                auth="auth_sys",
                skip_instance_cache=True,
            ):
                pass
            time.sleep(1)
        baseline = resources(spool)
        emit(worker=index, phase="start", **baseline)
        fs = None
        if index:
            fs = fsspec.filesystem(
                "nfs4",
                host=args.server,
                minor_version=args.minor,
                root="soak-" + uuid.uuid4().hex,
                connection_pool_size=args.pool,
                auth="auth_sys",
                skip_instance_cache=True,
                metrics=True,
                use_listings_cache=True,
                transaction_spool_threshold=1024,
            )
        payloads = {"/a": b"A" * 8192, "/b": b"B" * 4096}
        created = False
        try:
            if fs is not None:
                fs.mkdir("/", create_parents=False)
                created = True
                fs.pipe(payloads)
            warm = None
            for interval in range(args.seconds // args.interval + 1):
                timings = []
                start = time.monotonic()
                if fs is not None and interval:
                    fs._client.reconnect()
                while time.monotonic() - start < args.interval:
                    if fs is None:
                        time.sleep(0.1)
                        continue
                    before = time.monotonic()
                    exercise(fs, rng, payloads)
                    timings.append((time.monotonic() - before) * 1000)
                    time.sleep(0.025)
                elapsed = time.monotonic() - start
                timings.sort()
                p99 = timings[math.ceil(len(timings) * 0.99) - 1] if timings else None
                if fs is not None and (not timings or p99 > args.p99_ms):
                    failures.add("latency")
                if fs is not None and fs.cat(list(payloads)) != payloads:
                    raise AssertionError("readback mismatch")
                stats = fs.stats() if fs is not None else {}
                if stats.get("open_handles") or stats.get("uncertain_mutations"):
                    failures.add("handle or mutation")
                if stats.get("sessions", 0) != (args.pool if index else 0):
                    failures.add("sessions")
                n = len(timings)
                del timings
                current = resources(spool)
                if (
                    current["tcp"] != (args.pool if index else 0)
                    or current["spool_files"]
                ):
                    failures.add("connection or spool count")
                if warm is None:
                    warm = current
                if (
                    current["rss"] > args.rss_mib * 2**20
                    or current["rss"] - warm["rss"] > args.growth_mib * 2**20
                ):
                    failures.add("memory")
                for key in ("fds", "sockets", "threads", "spool_files"):
                    if current[key] > warm[key] + (
                        args.retained_threads if key == "threads" else 0
                    ):
                        failures.add(key)
                emit(
                    worker=index,
                    phase="sample" if interval else "warmup",
                    interval=interval,
                    elapsed=elapsed,
                    operations=n,
                    ops_per_second=n / elapsed,
                    p99_ms=p99,
                    **current,
                    stats=stats
                )
        finally:
            if fs is not None:
                try:
                    if created:
                        fs.rm("/", recursive=True)
                finally:
                    fs.close()
                if fs.stats()["sessions"]:
                    failures.add("shutdown")
        time.sleep(1)
        final = resources(spool)
        if final["tcp"] or baseline["tcp"]:
            failures.add("retained TCP connection")
        for key in ("sockets", "fds", "threads", "spool_files"):
            if final[key] > baseline[key] + (
                args.retained_threads if key == "threads" else 0
            ):
                failures.add("retained " + key)
        emit(worker=index, phase="closed", failures=sorted(failures), **final)
        if failures:
            raise SystemExit(1)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", required=True)
    parser.add_argument("--minor", type=int, choices=(1, 2), required=True)
    for flag, value in [
        ("workers", 2),
        ("pool", 2),
        ("seconds", 900),
        ("interval", 30),
        ("seed", 1729),
        ("rss-mib", None),
        ("growth-mib", None),
        ("p99-ms", None),
        ("retained-threads", 0),
    ]:
        parser.add_argument(
            "--" + flag, default=value, type=int, required=value is None
        )
    args = parser.parse_args()
    if (
        min(
            args.workers,
            args.pool,
            args.seconds,
            args.interval,
            args.rss_mib,
            args.growth_mib,
            args.p99_ms,
        )
        < 1
        or args.seconds % args.interval
        or args.retained_threads < 0
    ):
        parser.error("use positive budgets and whole sampling intervals")
    emit(phase="plan", **{k: v for k, v in vars(args).items() if k != "server"})
    ctx = multiprocessing.get_context("spawn")
    workers = [
        ctx.Process(target=worker, args=(args, i)) for i in range(args.workers + 1)
    ]
    for proc in workers:
        proc.start()
    for proc in workers:
        proc.join()
    failed = any(proc.exitcode != 0 for proc in workers)
    emit(phase="result", passed=not failed)
    return int(failed)


if __name__ == "__main__":
    raise SystemExit(main())
