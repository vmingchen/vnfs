"""Compare two installed clients and two mounted paths on a disposable export."""

import argparse
import hashlib
import json
import math
import os
import random
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from pathlib import Path
from statistics import median

import fsspec
import nfs4fs
import pyarrow as pa
import pyarrow.parquet as pq
import vfsi_fsspec._fs
from training_batches import _mount_transmissions

CASES = ("small", "write", "stream", "ranges", "list", "parquet", "training", "mixed")
KEYS = [f"f{i}" for i in range(16)]
DATA = {k: bytes([i]) * 4096 for i, k in enumerate(KEYS)}
ORDER = random.Random(1729).sample(KEYS, len(KEYS))
BIG = bytes(range(251)) * 4096
OFFSETS = [503, 11003, 3209, 894501]


def worker(kind, directory, server, minor):
    native = kind in ("candidate", "release")
    if native and hasattr(nfs4fs.Nfs4FileSystem, "stats") != (kind == "candidate"):
        raise RuntimeError("wrong wheel environment")
    mount = Path(directory)
    start = time.perf_counter_ns()
    fs = None
    if native:
        fs = nfs4fs.Nfs4FileSystem(
            server,
            root=mount.name,
            auth="auth_sys",
            minor_version=int(minor),
            connection_pool_size=2,
            skip_instance_cache=True,
        )
    elif kind == "local":
        fs = fsspec.filesystem("file", skip_instance_cache=True)
    setup = time.perf_counter_ns() - start

    def path(k):
        return "/" + k if native else str(mount / k)

    def opened(k, mode):
        return open(path(k), mode) if fs is None else fs.open(path(k), mode)

    def read(k):
        with opened(k, "rb") as f:
            return f.read()

    def many(keys):
        if fs is None:
            return [read(k) for k in keys]
        values = fs.cat([path(k) for k in keys])
        return [values[path(k)] for k in keys]

    def run(case, iteration):
        if case == "write":
            payload = {
                path("out" + k): iteration.to_bytes(4, "big") + v[4:]
                for k, v in DATA.items()
            }
            if native:
                fs.pipe(payload)
            else:
                for k, data in payload.items():
                    with fs.open(k, "wb") if fs else open(k, "wb") as f:
                        f.write(data)
                        f.flush()
                        os.fsync(f.fileno())
            return payload
        if case == "stream":
            return read("big")
        if case == "ranges":
            with (
                fs.open(path("big"), "rb", cache_type="none")
                if native
                else opened("big", "rb")
            ) as f:
                chunks = []
                for i in OFFSETS:
                    f.seek(i)
                    chunks.append(f.read(1024))
                return chunks
        if case == "list":
            entries = (
                fs.find(path("tree"))
                if fs
                else [p for p in (mount / "tree").rglob("*") if p.is_file()]
            )
            return sorted(Path(k).name for k in entries)
        if case == "parquet":
            with opened("table", "rb") as f:
                return pq.read_table(
                    f, columns=["id"], filters=[("id", ">=", 60)], use_threads=False
                ).to_pydict()
        if case == "mixed":
            with ThreadPoolExecutor(2) as pool:
                task = pool.submit(many, KEYS)
                other = read("big")
                return task.result(), other
        if case == "training":
            return many(ORDER[:8]) + many(ORDER[8:])
        return many(KEYS)

    try:
        print(
            json.dumps(
                dict(
                    setup_ns=setup,
                    hashes=(
                        [
                            hashlib.sha256(Path(m.__file__).read_bytes()).hexdigest()
                            for m in (nfs4fs._native, vfsi_fsspec._fs)
                        ]
                        if native
                        else []
                    ),
                )
            ),
            flush=True,
        )

        if read("identity") != mount.name.encode():
            raise ValueError("wrong export")
        expected = dict(
            small=list(DATA.values()),
            training=[DATA[k] for k in ORDER],
            stream=BIG,
            ranges=[BIG[i : i + 1024] for i in OFFSETS],
            parquet={"id": list(range(60, 64))},
            mixed=(list(DATA.values()), BIG),
        )
        for line in sys.stdin:
            case, i = json.loads(line)
            if native:
                fs._client.rpc_stats()
            else:
                baseline = _mount_transmissions(mount.parent)
            cpu = time.process_time_ns()
            start = time.perf_counter_ns()
            result = run(case, i)
            elapsed = time.perf_counter_ns() - start
            cpu = time.process_time_ns() - cpu
            calls = (
                fs._client.rpc_stats()[0]
                if native
                else _mount_transmissions(mount.parent) - baseline
            )
            if case == "write":
                ok = all(
                    (mount / Path(k).name).read_bytes() == v for k, v in result.items()
                )
            elif case == "list":
                ok = result == sorted(KEYS)
            else:
                ok = result == expected[case]
            if not ok:
                raise ValueError("content mismatch in " + case)
            print(
                json.dumps(
                    dict(
                        ns=elapsed,
                        cpu_ns=cpu,
                        calls=calls,
                        rss_kib=next(
                            int(line.split()[1])
                            for line in Path("/proc/self/status")
                            .read_text()
                            .splitlines()
                            if line.startswith("VmHWM:")
                        ),
                    )
                ),
                flush=True,
            )
    finally:
        if native:
            fs.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mount", type=Path, required=True)
    parser.add_argument("--server", required=True)
    parser.add_argument("--release-python", required=True)
    parser.add_argument("--minor", type=int, choices=[1, 2], default=2)
    parser.add_argument("--rounds", type=int, default=30)
    args = parser.parse_args()
    if args.rounds < 30 or not args.mount.is_mount():
        parser.error("require a dedicated export root mount and 30 rounds")
    args.mount = args.mount.resolve()
    info = subprocess.check_output(
        ["findmnt", "-n", "-M", str(args.mount), "-o", "FSTYPE,OPTIONS"], text=True
    )
    fstype, opts = info.strip().split(None, 1)
    if fstype not in ("nfs", "nfs4") or not {"sec=sys", f"vers=4.{args.minor}"} <= set(
        opts.split(",")
    ):
        parser.error("mount must match the NFS minor and AUTH_SYS")
    with (
        tempfile.TemporaryDirectory(dir=args.mount, prefix="paired-") as tmp,
        ExitStack() as stack,
    ):
        root = Path(tmp)
        (root / "identity").write_bytes(root.name.encode())
        for index, k in enumerate(KEYS):
            folder = root / "tree" / str(index % 4)
            folder.mkdir(parents=True, exist_ok=True)
            (folder / k).touch()
        for k, v in DATA.items():
            (root / k).write_bytes(v)
        (root / "big").write_bytes(BIG)
        pq.write_table(
            pa.table({"id": range(64), "v": range(64)}),
            root / "table",
            row_group_size=8,
        )
        clients = {}
        for kind in ("kernel", "local", "release", "candidate"):
            python = args.release_python if kind == "release" else sys.executable
            proc = stack.enter_context(
                subprocess.Popen(
                    [
                        python,
                        __file__,
                        "worker",
                        kind,
                        tmp,
                        args.server,
                        str(args.minor),
                    ],
                    stdin=subprocess.PIPE,
                    stdout=subprocess.PIPE,
                    text=True,
                )
            )
            # On exceptional exit (including a shutdown timeout), stop
            # live workers before Popen.__exit__ waits for them.
            stack.callback(proc.kill)
            print(
                json.dumps(
                    dict(
                        client=kind, case="setup", **json.loads(proc.stdout.readline())
                    )
                ),
                flush=True,
            )
            clients[kind] = proc
        for case in CASES:
            samples = {k: [] for k in clients}
            for i in range(args.rounds + 1):
                for j, k in enumerate(reversed(clients) if i % 2 else clients):
                    p = clients[k]
                    p.stdin.write(json.dumps([case, 4 * i + j]) + "\n")
                    p.stdin.flush()
                    row = json.loads(p.stdout.readline())
                    print(
                        json.dumps(dict(case=case, client=k, trial=i, **row)),
                        flush=True,
                    )
                    if i:
                        samples[k].append(row["ns"])
            for k, a in samples.items():
                a.sort()
                print(
                    case,
                    k,
                    round(median(a) / 1e6, 3),
                    round(a[math.ceil(len(a) * 0.95) - 1] / 1e6, 3),
                    (
                        round(a[math.ceil(len(a) * 0.99) - 1] / 1e6, 3)
                        if len(a) >= 10000
                        else "inconclusive"
                    ),
                    round(1e9 / median(a), 2),
                    file=sys.stderr,
                )
        for p in clients.values():
            p.stdin.close()
            if p.wait(timeout=30):
                raise RuntimeError("worker shutdown failed")


if __name__ == "__main__":
    if sys.argv[1:2] == ["worker"]:
        worker(*sys.argv[2:])
    else:
        main()
