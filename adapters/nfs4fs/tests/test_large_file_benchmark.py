"""Exercise benchmark input and stream validation without creating files or sessions."""

import hashlib
import runpy
import sys
from pathlib import Path

import pytest


@pytest.mark.parametrize("workers, valid", [(2, True), (17, False)])
def test_pipeline_budget_uses_effective_worker_count(
    monkeypatch, tmp_path, workers, valid
):
    benchmark = Path(__file__).resolve().parents[1] / "benchmarks" / "large_file.py"

    class SetupReached(Exception):
        pass

    def stop_before_mkdir(*args, **kwargs):
        raise SetupReached

    monkeypatch.setattr(
        sys,
        "argv",
        [
            str(benchmark),
            "--fixture-root",
            str(tmp_path),
            "--pipeline-workers",
            str(workers),
            "--in-flight",
            "32",
            "--chunk-kib",
            "1024",
        ],
    )
    monkeypatch.setattr(Path, "mkdir", stop_before_mkdir)
    if valid:
        with pytest.raises(SetupReached):
            runpy.run_path(str(benchmark), run_name="__main__")
    else:
        with pytest.raises(SystemExit) as error:
            runpy.run_path(str(benchmark), run_name="__main__")
        assert error.value.code == 2


def test_pipeline_rejects_duplicate_reordered_and_misreported_chunks():
    benchmark = Path(__file__).resolve().parents[1] / "benchmarks" / "large_file.py"
    module = runpy.run_path(str(benchmark))
    block = module["_fixture_block"]
    first, second = block(0), block(1)
    assert first == block(0) and first != second

    class Reader:
        def __init__(self, chunks):
            self.chunks = chunks

        def read_stream_pipelined(self, path, callback, **kwargs):
            for offset, data in self.chunks:
                callback(offset, data)
            return 2 * len(first)

    def read(chunks):
        return module["_read_pipelined"](Reader(chunks), "/file", len(first), 2, 2)

    chunks = [(0, first), (len(first), second)]
    assert read(chunks) == (2 * len(first), hashlib.blake2b(first + second).hexdigest())
    chunks = [(0, first), (len(first), first)]
    assert read(chunks)[1] != hashlib.blake2b(first + second).hexdigest()
    for chunks in ([(0, first)] * 2, [(len(first), second), (0, first)], [(0, first)]):
        with pytest.raises(RuntimeError, match="pipeline"):
            read(chunks)
