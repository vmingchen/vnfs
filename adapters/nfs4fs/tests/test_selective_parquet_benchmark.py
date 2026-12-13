"""Check the Parquet workload without a live NFS server."""

import runpy
from pathlib import Path

import pytest

pytest.importorskip("pyarrow")
BENCHMARK = Path(__file__).resolve().parents[1] / "benchmarks" / "selective_parquet.py"
benchmark = runpy.run_path(str(BENCHMARK))


def test_parquet_projection_matches_expected_rows_and_reads_less(tmp_path):
    tables = benchmark["_make_fixture"](tmp_path, 2, 4, 1024, 1729)
    paths = {name: tmp_path / name for name in tables}
    projected, small = benchmark["_scan"](
        benchmark["_open_kernel"], paths, [1, 3], ["row_id", "score"], 512
    )
    expected = benchmark["_expected"](tables, [1, 3], ["row_id", "score"])
    assert benchmark["_verify"](projected, expected) == 4096
    assert [batch.column(0)[0].as_py() for batch in projected["part-0000.parquet"]] == [
        1024,
        1536,
        3072,
        3584,
    ]
    full, large = benchmark["_scan"](
        benchmark["_open_kernel"],
        paths,
        [0, 1, 2, 3],
        ["row_id", "score", "embedding"],
        512,
    )
    assert (
        benchmark["_verify"](
            full,
            benchmark["_expected"](
                tables, [0, 1, 2, 3], ["row_id", "score", "embedding"]
            ),
        )
        == 8192
    )
    assert 0 < small["arrow_read_bytes"] < large["arrow_read_bytes"]
    assert small["first_batch_ms"] > 0

    projected["part-0000.parquet"].reverse()
    with pytest.raises(ValueError, match="row parity failed"):
        benchmark["_verify"](projected, expected)


def test_grouped_fixed_eof_uses_open_size_without_changing_reads(tmp_path, monkeypatch):
    from functools import partial
    from io import SEEK_END

    import fsspec

    tables = benchmark["_make_fixture"](tmp_path, 2, 4, 1024, 1729)
    paths = {name: f"/{name}" for name in tables}
    seeks = []
    groups = []

    with fsspec.filesystem(
        "nfs4", backend="dummy", dummy_root=str(tmp_path), skip_instance_cache=True
    ) as fs:
        open_group = partial(benchmark["_open_group"], fs)
        open_many = fs.open_many

        def record_group(*args, **kwargs):
            files = open_many(*args, **kwargs)
            groups.append(files)
            for stream in files:
                seek = stream.seek

                def record_seek(offset, whence=0, *, seek=seek):
                    seeks.append(whence)
                    return seek(offset, whence)

                monkeypatch.setattr(stream, "seek", record_seek)
            return files

        monkeypatch.setattr(fs, "open_many", record_group)
        results = []
        expected = benchmark["_expected"](tables, [1, 3], ["row_id", "score"])
        for fixed_eof in (False, True):
            seeks.clear()
            batches, sample = benchmark["_scan"](
                None,
                paths,
                [1, 3],
                ["row_id", "score"],
                512,
                open_group=open_group,
                fixed_eof=fixed_eof,
            )
            assert benchmark["_verify"](batches, expected) == 4096
            assert (SEEK_END in seeks) is not fixed_eof
            assert all(stream.closed for stream in groups[-1])
            results.append((sample["arrow_read_calls"], sample["arrow_read_bytes"]))
        assert results[0] == results[1]


def test_pipelined_prefetch_replays_arrow_reads(tmp_path):
    from concurrent.futures import ThreadPoolExecutor
    from contextlib import ExitStack

    import fsspec

    pipeline = runpy.run_path(str(BENCHMARK.with_name("parquet_pipeline.py")))
    pipeline["_prepare"].__globals__["MAX_COMPOUND_BYTES"] = 32 * 1024
    tables = benchmark["_make_fixture"](tmp_path, 2, 4, 1024, 1729)
    paths = {name: f"/{name}" for name in tables}
    columns = ["row_id", "score", "embedding"]
    expected = benchmark["_expected"](tables, [1, 3], columns)

    with ExitStack() as stack:
        sessions = [
            stack.enter_context(
                fsspec.filesystem(
                    "nfs4",
                    backend="dummy",
                    dummy_root=str(tmp_path),
                    skip_instance_cache=True,
                )
            )
            for _ in paths
        ]
        executor = stack.enter_context(ThreadPoolExecutor(max_workers=len(sessions)))
        batches, sample = pipeline["scan_pipelined"](
            sessions, executor, paths, [1, 3], columns, 512, benchmark["CountingReader"]
        )
        assert benchmark["_verify"](batches, expected) == 4096
        assert sample["nfs_read_bytes"] == sample["arrow_read_bytes"]
        assert all(not fs._client._fds for fs in sessions)

    sparse = pipeline["PrefetchedFile"](9, [(0, b"ab"), (2, b"cd"), (7, b"hi")])
    assert sparse.read(4) == b"abcd"
    with pytest.raises(ValueError, match="unplanned Parquet read"):
        sparse.read(1)


def test_pipeline_submission_failure_releases_waiters_and_pending_work():
    from concurrent.futures import Future
    from unittest.mock import Mock

    # No real waiting threads, so this also fails promptly on a regression.
    pending = Future()
    pool = Mock()
    pool.submit.side_effect = [pending, RuntimeError("thread start failed")]
    with pytest.raises(RuntimeError, match="thread start failed"):
        benchmark["_warm_workers"](pool, 2)
    assert pool.submit.call_args_list[0].args[0].__self__.broken

    pipeline = runpy.run_path(str(BENCHMARK.with_name("parquet_pipeline.py")))
    pool.submit.side_effect = [pending, RuntimeError("thread start failed")]
    with pytest.raises(RuntimeError, match="thread start failed"):
        pipeline["scan_pipelined"](
            [object(), object()], pool, {"a": "/a", "b": "/b"}, [0], ["x"], 1, None
        )
    assert pending.cancelled()


def test_open_group_preserves_scan_error_if_cleanup_fails():
    from unittest.mock import Mock

    fs = Mock()
    fs.commit_many.side_effect = OSError("cleanup failed")
    with pytest.raises(ValueError, match="scan failed") as error:
        with benchmark["_open_group"](fs, ["data.parquet"]):
            raise ValueError("scan failed")
    assert error.value.__cause__ is fs.commit_many.side_effect
    fs.commit_many.assert_called_once_with(fs.open_many.return_value)
