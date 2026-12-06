"""Check shuffled benchmark measurements without a live NFS mount."""

import runpy
from pathlib import Path
from unittest.mock import Mock

import pytest

BENCHMARK = Path(__file__).resolve().parents[1] / "benchmarks" / "training_batches.py"
benchmark = runpy.run_path(str(BENCHMARK))


def test_shuffled_batches_deliver_every_sample_once(tmp_path):
    samples = benchmark["_make_fixture"](tmp_path, 9, 100, 200, 1729)
    batches = benchmark["_batches"](samples, 4, 1729)
    assert [len(batch) for batch in batches] == [4, 4, 1]
    shuffled = [sample for batch in batches for sample in batch]
    assert sorted(shuffled) == samples
    assert shuffled != samples
    assert benchmark["_batches"](samples, 4, 1729) == batches

    reader = benchmark["Reader"]("kernel", "", "", "", tmp_path, 4, 200)
    epoch = benchmark["_run_epoch"](batches, reader, None, 0, None)
    assert len(epoch["wait_ms"]) == len(epoch["read_ms"]) == 3
    assert epoch["read_rpcs"] == 0

    (tmp_path / samples[0][0]).write_bytes(b"\0" * samples[0][2])
    with pytest.raises(ValueError, match="payload mismatch"):
        reader.read(samples[:1])


def test_rpc_counts_use_transmissions_for_selected_mount():
    lines = r"""
device host:/ mounted on /mnt/other with fstype nfs4 statvers=1.1
	per-op statistics
		READ: 700 800 0
device host:/ mounted on /mnt/nfs\040fixture with fstype nfs4 statvers=1.1
	per-op statistics
		READ: 3 5 0
		OPEN: 2 4 0
device tmpfs mounted on /tmp with fstype tmpfs
""".splitlines()
    parse = benchmark["_parse_mount_transmissions"]
    assert parse(lines, Path("/mnt/nfs fixture")) == 9
    with pytest.raises(ValueError, match="no NFS RPC statistics"):
        parse(lines, Path("/tmp"))


def test_throughput_and_rpc_rate_cover_all_epochs():
    epochs = [
        {"elapsed_s": seconds, "read_ms": [1, 2], "wait_ms": [3, 4], "read_rpcs": rpcs}
        for seconds, rpcs in [(1, 12), (3, 8)]
    ]
    summary = benchmark["_summary"](epochs, 10, 1024**2)
    assert summary["samples_per_s"] == 5
    assert summary["mib_per_s"] == 0.5
    assert summary["read_rpcs_per_epoch"] == [12, 8]
    assert summary["read_rpcs_per_1000_samples"] == 1000


@pytest.mark.parametrize("batch_api, expected_mib", [("open-many", 17), ("cat", 26)])
def test_read_budget_covers_every_batch_in_every_epoch(batch_api, expected_mib):
    samples = [("first", b"", 17 << 20), ("second", b"", 9 << 20)]
    epochs = [[[samples[0]], [samples[1]]], [samples]]
    assert benchmark["_read_budget"](epochs, batch_api) == expected_mib << 20


def test_open_many_benchmark_keeps_read_error_when_close_fails():
    cls = benchmark["Reader"]
    reader = cls.__new__(cls)
    reader.case = "nfs4fs-open-many"
    reader.directory = "/data"
    file = Mock()
    primary = OSError("read failed")
    cleanup = OSError("close failed")
    file.read.side_effect = primary
    reader.fs = Mock()
    reader.fs.open_many.return_value = [file]
    reader.fs.commit_many.side_effect = cleanup

    with pytest.raises(OSError) as caught:
        reader.read([("sample", b"", 1)])
    assert caught.value is primary
    assert primary.__cause__ is cleanup
    reader.fs.commit_many.assert_called_once_with([file])
