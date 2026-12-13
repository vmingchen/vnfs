#!/usr/bin/env python3
"""Measure projected PyArrow Parquet scans through nfs4fs and kernel NFS."""

from __future__ import annotations

import argparse
import io
import json
import random
import shutil
import statistics
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager, nullcontext
from functools import partial
from pathlib import Path
from threading import Barrier

import fsspec
import pyarrow as pa
import pyarrow.parquet as pq

PROJECTED_COLUMNS = ("row_id", "score")
EMBEDDING_BYTES = 64


class CountingReader(io.RawIOBase):
    """Count the file bytes returned to Arrow, including repeated reads."""

    def __init__(self, stream, *, fixed_size=None):
        super().__init__()
        self.stream = stream
        self.fixed_size = fixed_size
        self.bytes_read = 0
        self.read_calls = 0

    def readable(self):
        return True

    def seekable(self):
        return True

    def tell(self):
        return self.stream.tell()

    def seek(self, offset, whence=io.SEEK_SET):
        if whence == io.SEEK_END and self.fixed_size is not None:
            return self.stream.seek(self.fixed_size + offset, io.SEEK_SET)
        return self.stream.seek(offset, whence)

    def read(self, size=-1):
        data = self.stream.read(size)
        self.bytes_read += len(data)
        self.read_calls += 1
        return data


def _make_fixture(directory, files, row_groups, rows_per_group, seed):
    rng = random.Random(seed)
    tables = {}
    next_id = 0
    embedding_type = pa.binary(EMBEDDING_BYTES)
    for index in range(files):
        groups = []
        for _ in range(row_groups):
            ids = range(next_id, next_id + rows_per_group)
            groups.append(
                pa.table(
                    {
                        "row_id": pa.array(ids, type=pa.int64()),
                        "score": pa.array(
                            [None if row % 17 == 0 else row % 4093 for row in ids],
                            type=pa.int32(),
                        ),
                        "embedding": pa.Array.from_buffers(
                            embedding_type,
                            rows_per_group,
                            [
                                None,
                                pa.py_buffer(
                                    rng.randbytes(rows_per_group * EMBEDDING_BYTES)
                                ),
                            ],
                        ),
                    }
                )
            )
            next_id += rows_per_group
        name = f"part-{index:04d}.parquet"
        pq.write_table(
            pa.concat_tables(groups),
            directory / name,
            row_group_size=rows_per_group,
            compression="zstd",
            use_dictionary=False,
        )
        tables[name] = groups
    return tables


def _expected(tables, row_groups, columns):
    return {
        name: pa.concat_tables(groups[i] for i in row_groups).select(columns)
        for name, groups in tables.items()
    }


@contextmanager
def _open_group(fs, paths):
    entries = [fsspec.core.OpenFile(fs, path, mode="rb") for path in paths]
    files = fs.open_many(entries, cache_type="none")
    try:
        yield files
    except BaseException as primary:
        try:
            fs.commit_many(files)
        except BaseException as cleanup:
            if cleanup is not primary:
                raise primary from cleanup
        raise
    else:
        fs.commit_many(files)


def _scan(
    open_file,
    paths,
    row_groups,
    columns,
    batch_size,
    *,
    open_group=None,
    fixed_eof=False,
):
    batches = {}
    bytes_read = read_calls = 0
    first_batch_ms = None
    start_unix_ns = time.time_ns()
    start = time.perf_counter_ns()
    group_context = (
        nullcontext(None) if open_group is None else open_group(paths.values())
    )
    with group_context as streams:
        for index, (name, path) in enumerate(paths.items()):
            file_batches = []
            stream_context = (
                open_file(path) if streams is None else nullcontext(streams[index])
            )
            with stream_context as stream:
                # Use the size captured at open on the pinned descriptor.
                # The generated benchmark files are immutable for the scan.
                fixed_size = stream._buffer_size if fixed_eof else None
                if fixed_eof and fixed_size is None:
                    raise RuntimeError("grouped Parquet open returned no file size")
                reader = CountingReader(stream, fixed_size=fixed_size)
                with pa.PythonFile(reader, mode="r") as source:
                    parquet = pq.ParquetFile(source, pre_buffer=False, buffer_size=0)
                    for batch in parquet.iter_batches(
                        batch_size=batch_size,
                        row_groups=row_groups,
                        columns=columns,
                        use_threads=False,
                    ):
                        if first_batch_ms is None:
                            first_batch_ms = (time.perf_counter_ns() - start) / 1e6
                        file_batches.append(batch)
                bytes_read += reader.bytes_read
                read_calls += reader.read_calls
            batches[name] = file_batches
    elapsed_s = (time.perf_counter_ns() - start) / 1e9
    end_unix_ns = time.time_ns()
    return batches, {
        "elapsed_s": elapsed_s,
        "first_batch_ms": first_batch_ms,
        "arrow_read_bytes": bytes_read,
        "arrow_read_calls": read_calls,
        "start_unix_ns": start_unix_ns,
        "end_unix_ns": end_unix_ns,
    }


def _verify(batches, expected):
    if batches.keys() != expected.keys():
        raise ValueError("Parquet scan returned a different set of files")
    for name, target in expected.items():
        if not batches[name] or not pa.Table.from_batches(batches[name]).equals(target):
            raise ValueError(f"Parquet row parity failed for {name}")
    return sum(table.num_rows for table in expected.values())


def _summarize(samples):
    fields = ("rows_per_s", "first_batch_ms", "arrow_read_bytes", "client_rpcs")
    return {field: statistics.median(row[field] for row in samples) for field in fields}


def _warm_workers(pool, workers):
    ready = Barrier(workers + 1)
    try:
        started = [pool.submit(ready.wait) for _ in range(workers)]
        ready.wait()
        for worker in started:
            worker.result()
    except BaseException:
        # A failed thread start must release previously submitted waiters
        # before ThreadPoolExecutor.__exit__ joins them.
        ready.abort()
        raise


def main():
    from parquet_pipeline import scan_pipelined
    from training_batches import _mount_transmissions

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", default="127.0.0.1:2049")
    parser.add_argument(
        "--fixture-root", type=Path, required=True, help="server-local export path"
    )
    parser.add_argument("--mount-root", type=Path, default=Path("/mnt/nfs"))
    parser.add_argument("--remote-root", default="", help="prefix within the export")
    parser.add_argument("--files", type=int, default=4)
    parser.add_argument("--row-groups", type=int, default=8)
    parser.add_argument("--rows-per-group", type=int, default=4096)
    parser.add_argument("--batch-size", type=int, default=2048)
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--seed", type=int, default=1729)
    defaults = ("kernel", "nfs4fs", "nfs4fs-grouped", "nfs4fs-grouped-fixed-eof")
    parser.add_argument(
        "--cases", nargs="+", choices=(*defaults, "nfs4fs-pipelined"), default=defaults
    )
    parser.add_argument("--pipeline-workers", type=int, default=4)

    args = parser.parse_args()
    if min(args.files, args.rows_per_group, args.batch_size, args.rounds) < 1:
        parser.error("files, rows per group, batch size, and rounds must be positive")
    if args.pipeline_workers < 1 or len(set(args.cases)) != len(args.cases):
        parser.error("pipeline workers must be positive and cases must be distinct")
    if args.row_groups < 2:
        parser.error("at least two row groups are required for projection")

    mount = args.mount_root.absolute()
    _mount_transmissions(mount)
    root = args.fixture_root.resolve()
    prefix = args.remote_root.strip("/")
    if ".." in Path(prefix).parts:
        parser.error("--remote-root cannot contain '..'")
    if root == mount or mount in root.parents:
        parser.error("--fixture-root must be a server-local path outside --mount-root")

    modes = {
        "selective": (list(range(1, args.row_groups, 4)), list(PROJECTED_COLUMNS)),
        "full": (list(range(args.row_groups)), [*PROJECTED_COLUMNS, "embedding"]),
    }
    fs_cases = tuple(args.cases)
    rows = {mode: {case: [] for case in fs_cases} for mode in modes}

    with (
        tempfile.TemporaryDirectory(prefix="nfs4fs-parquet-", dir=root / prefix) as tmp,
        ExitStack() as stack,
        fsspec.filesystem(
            "nfs4",
            host=args.host,
            root=prefix,
            auth="auth_sys",
            skip_instance_cache=True,
        ) as direct,
    ):
        fixture = Path(tmp)
        fixture.chmod(0o755)
        mounted = mount / prefix / fixture.name
        remote = f"/{fixture.name}"
        probe = fixture.name.encode()
        (fixture / "probe").write_bytes(probe)
        if (
            direct.cat_file(f"{remote}/probe") != probe
            or (mounted / "probe").read_bytes() != probe
        ):
            raise RuntimeError("the two clients do not see the same fixture export")

        if "nfs4fs-pipelined" in fs_cases:
            workers = min(args.files, args.pipeline_workers)
            sessions = [
                stack.enter_context(
                    fsspec.filesystem(
                        "nfs4",
                        host=args.host,
                        root=prefix,
                        auth="auth_sys",
                        skip_instance_cache=True,
                    )
                )
                for _ in range(workers)
            ]
            pool = stack.enter_context(ThreadPoolExecutor(max_workers=workers))
            _warm_workers(pool, workers)

        source = fixture / "source"
        source.mkdir()
        tables = _make_fixture(
            source, args.files, args.row_groups, args.rows_per_group, args.seed
        )
        file_bytes = sum(path.stat().st_size for path in source.iterdir())
        expected = {
            mode: _expected(tables, *selection) for mode, selection in modes.items()
        }
        for round_index in range(args.rounds):
            mode_order = (
                tuple(modes) if round_index % 2 == 0 else tuple(reversed(modes))
            )
            for mode in mode_order:
                run_name = f"{round_index}-{mode}"
                directory = fixture / run_name
                directory.mkdir()
                # Keep the full scan and projection on distinct, fresh inodes.
                for name in tables:
                    shutil.copyfile(source / name, directory / name)

                first = round_index % len(fs_cases)
                order = fs_cases[first:] + fs_cases[:first]
                for case in order:
                    open_group = None
                    if case == "kernel":
                        base = str(mounted / run_name)
                        open_file = _open_kernel
                        before = _mount_transmissions(mount)
                    else:
                        base = f"{remote}/{run_name}"
                        open_file = partial(direct.open, mode="rb", cache_type="none")
                        if case in ("nfs4fs-grouped", "nfs4fs-grouped-fixed-eof"):
                            open_group = partial(_open_group, direct)
                        direct._client.rpc_stats()

                    paths = {name: f"{base}/{name}" for name in tables}
                    if case == "nfs4fs-pipelined":
                        batches, sample = scan_pipelined(
                            sessions,
                            pool,
                            paths,
                            *modes[mode],
                            args.batch_size,
                            CountingReader,
                        )
                    else:
                        batches, sample = _scan(
                            open_file,
                            paths,
                            *modes[mode],
                            args.batch_size,
                            open_group=open_group,
                            fixed_eof=case == "nfs4fs-grouped-fixed-eof",
                        )
                    if case == "kernel":
                        client_rpcs = _mount_transmissions(mount) - before
                    else:
                        client_rpcs = direct._client.rpc_stats()[0]
                    if client_rpcs <= 0:
                        raise RuntimeError(
                            f"{case} did not issue NFS RPCs on fresh Parquet paths"
                        )
                    delivered = _verify(batches, expected[mode])
                    sample.update(
                        rows=delivered,
                        rows_per_s=delivered / sample["elapsed_s"],
                        client_rpcs=client_rpcs,
                        round=round_index + 1,
                    )
                    rows[mode][case].append(sample)
                shutil.rmtree(directory)

    print(
        json.dumps(
            {
                "parameters": vars(args)
                | {"fixture_root": str(root), "mount_root": str(mount)},
                "pyarrow": pa.__version__,
                "nfs4fs_cache": "none (pipelined uses scan-local planned ranges)",
                "row_parity": True,
                "dataset_file_bytes": file_bytes,
                "selections": {
                    mode: {"row_groups": groups, "columns": columns}
                    for mode, (groups, columns) in modes.items()
                },
                "rpc_sources": {
                    "kernel": "mountstats transmissions",
                    **{
                        case: "native client RPCs"
                        for case in fs_cases
                        if case != "kernel"
                    },
                },
                "summary": {
                    mode: {
                        case: _summarize(samples) for case, samples in results.items()
                    }
                    for mode, results in rows.items()
                },
                "samples": rows,
            },
            indent=2,
        )
    )


def _open_kernel(path):
    return open(path, "rb", buffering=0)


if __name__ == "__main__":
    main()
