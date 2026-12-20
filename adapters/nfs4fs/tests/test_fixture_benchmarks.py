"""Check the benchmark validators independently of the timed clients."""

import runpy
from pathlib import Path

import pytest

BENCHMARKS = Path(__file__).resolve().parents[1] / "benchmarks"


def test_directory_benchmark_checks_individual_files():
    check = runpy.run_path(str(BENCHMARKS / "directories.py"))["_check_tree"]
    directory = "/root/dir-00000"
    entries = {
        directory: {"type": "directory"},
        f"{directory}/file-00000": {"type": "file", "size": 3},
        f"{directory}/file-00001": {"type": "file", "size": 5},
    }
    with pytest.raises(RuntimeError):
        check(entries, "/root", 1, 2, 4)
    for index in range(2):
        entries[f"{directory}/file-{index:05d}"]["size"] = 4
    check(entries, "/root", 1, 2, 4)
    entries["/root"] = {"type": "directory"}
    check(entries, "/root", 1, 2, 4)
    entries["/root/extra"] = {"type": "directory"}
    with pytest.raises(RuntimeError):
        check(entries, "/root", 1, 2, 4)


def test_small_file_benchmark_verifies_each_write(tmp_path):
    check = runpy.run_path(str(BENCHMARKS / "small_files.py"))["_check_writes"]
    (tmp_path / "file-0000").write_bytes(b"abc")
    (tmp_path / "file-0001").write_bytes(b"bad")
    with pytest.raises(RuntimeError, match="file-0001"):
        check(tmp_path, 2, b"abc")
    (tmp_path / "file-0001").write_bytes(b"abc")
    check(tmp_path, 2, b"abc")


@pytest.mark.parametrize("payload", [b"\x00", b"\x00abc"])
def test_reused_write_cannot_pass_with_stale_contents(tmp_path, payload):
    driver = runpy.run_path(str(BENCHMARKS / "small_files.py"))
    previous = payload
    for index in (0, 1, 255, 256):
        current = driver["_write_payload"](payload, index)
        assert len(current) == len(payload)
        (tmp_path / "file-0000").write_bytes(previous)
        with pytest.raises(RuntimeError, match="file-0000"):
            driver["_check_writes"](tmp_path, 1, current)
        previous = current


@pytest.mark.parametrize(
    "driver", ["directories", "large_file", "small_files", "facade"]
)
def test_remote_root_cannot_escape_fixture(driver, monkeypatch, capsys):
    main = runpy.run_path(str(BENCHMARKS / f"{driver}.py"))["main"]
    monkeypatch.setattr("sys.argv", [driver, "--remote-root", "nested/../../other"])
    with pytest.raises(SystemExit) as exc:
        main()
    assert exc.value.code == 2
    assert "--remote-root must not contain" in capsys.readouterr().err
