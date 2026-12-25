"""Compare the Python and Rust caches against one writable NFS test export."""

import argparse
import json
import os
import statistics
import tempfile
import time
import uuid
from contextlib import ExitStack

import fsspec
from fsspec.core import OpenFile, OpenFiles
from nfs4fs import Nfs4FileSystem, _native


def main():
    adaptive = "adaptive" in fsspec.caching.caches
    cases = [
        ("readahead", "listing"),
        ("readahead", "scan"),
        ("readahead", "group"),
        ("blockcache", "group"),
        ("blockcache", "random"),
        ("blockcache", "scan"),
        ("background", "scan"),
        ("mmap", "random"),
        *([("adaptive", "scan")] if adaptive else []),
        ("first", "header"),
        ("bytes", "scan"),
        ("all", "random"),
        ("all", "group"),
        ("parts", "random"),
        ("persistent", "group-cold"),
        ("persistent", "reopen"),
        ("persistent", "scalar-cold"),
        ("persistent", "scalar-warm"),
        ("persistent", "complete"),
    ]
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", default=os.environ.get("VFSI_NFS_SERVER"))
    parser.add_argument("--root", default=os.environ.get("VFSI_NFS_TEST_ROOT", ""))
    parser.add_argument(
        "--minor", type=int, default=int(os.environ.get("VFSI_NFS_MINOR", 2))
    )
    parser.add_argument("--repeat", type=int, default=30)
    filters = parser.add_mutually_exclusive_group()
    filters.add_argument(
        "--persistent-only",
        action="store_true",
        help="Compare only fsspec persistent block cache workloads",
    )
    filters.add_argument(
        "--case",
        choices=[f"{mode}/{case}" for mode, case in cases],
        action="append",
        help="Run a MODE/CASE pair (repeatable)",
    )
    args = parser.parse_args()
    if not args.host or args.repeat < 1:
        parser.error("provide --host and a positive --repeat")
    cases = [
        (mode, case)
        for mode, case in cases
        if (not args.persistent_only or mode == "persistent")
        and (not args.case or f"{mode}/{case}" in args.case)
    ]
    modes = dict.fromkeys(
        "readahead" if mode == "persistent" else mode for mode, _ in cases
    )
    directory = "/cache-parity-" + uuid.uuid4().hex
    paths = [f"{directory}/file{i}" for i in range(8)]
    data = {p: bytes((j + i) % 251 for j in range(65536)) for i, p in enumerate(paths)}
    with ExitStack() as stack:

        def connect(engine, mode):
            return stack.enter_context(
                Nfs4FileSystem(
                    host=args.host,
                    root=args.root,
                    auth="auth_sys",
                    minor_version=args.minor,
                    cache_engine=engine,
                    cache_type=mode,
                    block_size=4096,
                    use_listings_cache=True,
                    max_paths=16,
                    skip_instance_cache=True,
                )
            )

        systems = {(e, m): connect(e, m) for e in ["python", "native"] for m in modes}
        if any(mode == "persistent" for mode, _ in cases):
            for engine in ("python", "native"):
                systems[engine, "persistent"] = fsspec.filesystem(
                    "blockcache",
                    fs=systems[engine, "readahead"],
                    cache_storage=stack.enter_context(tempfile.TemporaryDirectory()),
                    check_files=True,
                    skip_instance_cache=True,
                )
        writer = systems["python", next(iter(modes))]
        writer.mkdir(directory, create_parents=False)
        stack.callback(writer.rm, directory, recursive=True)
        writer.pipe(data)

        def exercise(fs, mode, case):
            _native.rpc_stats_py()
            if case == "listing":
                for _ in range(100):
                    names = fs.ls(directory, detail=False)
                    if sorted(n.rsplit("/", 1)[-1] for n in names) != [
                        f"file{i}" for i in range(8)
                    ]:
                        raise AssertionError("unexpected directory listing")
            elif case in ("scalar-cold", "scalar-warm", "complete"):
                p = paths[0]
                with fs.open(p, "rb") as f:
                    if case == "complete":
                        if f.read() != data[p]:
                            raise AssertionError(f"unexpected result for {mode}/{case}")
                    else:
                        f.seek(4096)
                        if f.read(128) != data[p][4096:4224]:
                            raise AssertionError(f"unexpected result for {mode}/{case}")
            elif case in ("reopen", "group-cold"):
                entries = [OpenFile(fs, p, mode="rb") for p in paths]
                with OpenFiles(entries, mode="rb", fs=fs) as files:
                    if len(files) != len(paths):
                        raise AssertionError(f"unexpected result for {mode}/{case}")
                    for f, p in zip(files, paths):
                        f.seek(4096)
                        if f.read(128) != data[p][4096:4224]:
                            raise AssertionError(f"unexpected result for {mode}/{case}")
            elif case == "group":
                files = fs.open_many([OpenFile(fs, p, mode="rb") for p in paths])
                try:
                    if len(files) != len(paths):
                        raise AssertionError(f"unexpected result for {mode}/{case}")
                    for f, p in zip(files, paths):
                        if f.read(128) != data[p][:128]:
                            raise AssertionError(f"unexpected result for {mode}/{case}")
                finally:
                    fs.commit_many(files)
            else:
                p = paths[0]
                options = (
                    {"data": {(0, len(data[p])): data[p]}} if mode == "parts" else {}
                )
                with fs.open(p, "rb", cache_options=options) as f:
                    if case == "scan":
                        for off in range(0, 65536, 1024):
                            if f.read(1024) != data[p][off : off + 1024]:
                                raise AssertionError(
                                    f"unexpected result for {mode}/{case}"
                                )
                    else:
                        for i in range(256):
                            off = 0 if case == "header" else ((i * 13) % 8) * 4096 + 83
                            f.seek(off)
                            if f.read(128) != data[p][off : off + 128]:
                                raise AssertionError(
                                    f"unexpected result for {mode}/{case}"
                                )
            return _native.rpc_stats_py()[0]

        for mode, case in cases:
            samples = {"python": [], "native": []}
            for i in range(args.repeat + 2):
                for engine in list(samples)[:: 1 if i % 2 else -1]:
                    fs = systems[engine, mode]
                    if case in ("group-cold", "scalar-cold"):
                        fs.clear_cache()
                    start = time.perf_counter_ns()
                    rpcs = exercise(fs, mode, case)
                    elapsed = (time.perf_counter_ns() - start) / 1e6
                    if i >= 2:
                        samples[engine].append((elapsed, rpcs))
            result = {"mode": mode, "case": case, "samples": args.repeat}
            for engine, rows in samples.items():
                result[engine + "_ms"] = statistics.median(t for t, _ in rows)
                result[engine + "_rpcs"] = statistics.median(r for _, r in rows)
            result["change_pct"] = round(
                100 * (result["native_ms"] / result["python_ms"] - 1), 2
            )
            print(json.dumps(result), flush=True)


if __name__ == "__main__":
    main()
