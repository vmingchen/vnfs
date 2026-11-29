"""Complete persistent generations retain the native read allocation policy."""

import errno
import gzip
import io

import fsspec
import pytest
from fsspec.core import OpenFile
from vfsi_fsspec._fs import _OwnedStream


def complete_cache(fs, tmp_path, payload=b"abcdefghijk\n"):
    fs.pipe_file("/data", payload)
    cached = fsspec.filesystem(
        "blockcache",
        fs=fs,
        cache_storage=str(tmp_path / "cache"),
        skip_instance_cache=True,
    )
    with cached.open("/data", "rb") as file:
        assert file.read() == payload
    assert cached._metadata.cached_files[-1]["/data"]["blocks"] is True
    return cached


def reader(cached, grouped):
    return (
        cached.open_many([OpenFile(cached, "/data", "rb")])[0]
        if grouped
        else cached.open("/data", "rb")
    )


@pytest.mark.parametrize("grouped", [False, True])
@pytest.mark.parametrize("method", ["read", "read1", "readline", "next", "readlines"])
def test_complete_uncompressed_cache_enforces_returned_byte_cap(
    dummy_fs, tmp_path, grouped, method
):
    cached = complete_cache(dummy_fs, tmp_path)
    dummy_fs.read_all_max_total_bytes = 4
    with reader(cached, grouped) as file:
        assert not dummy_fs._client._fds
        with pytest.raises(OSError) as error:
            if method == "next":
                next(file)
            else:
                getattr(file, method)()
        assert error.value.errno == errno.EFBIG
        assert error.value.filename == "/data"
        assert file.tell() == 0
        assert file.read(4) == b"abcd"
    assert file.closed


@pytest.mark.parametrize("grouped", [False, True])
def test_complete_cache_allows_chunking_and_active_limit_changes(
    dummy_fs, tmp_path, grouped
):
    cached = complete_cache(dummy_fs, tmp_path, b"abcdefghijkl")
    with reader(cached, grouped) as file:
        dummy_fs.read_all_max_total_bytes = 4
        assert file.read(4) == b"abcd"
        assert file.read(4) == b"efgh"
        dummy_fs.read_all_max_total_bytes = 2
        assert file.read(2) == b"ij"
        assert file.read(100) == b"kl"
        dummy_fs.read_all_max_total_bytes = 0
        assert file.read() == b""
        assert file.read(0) == b""
    assert not dummy_fs._client._fds


@pytest.mark.parametrize("grouped", [False, True])
def test_complete_cache_zero_budget_rejects_nonempty_output(
    dummy_fs, tmp_path, grouped
):
    cached = complete_cache(dummy_fs, tmp_path)
    dummy_fs.read_all_max_total_bytes = 0
    with reader(cached, grouped) as file:
        assert file.read(0) == b""
        with pytest.raises(OSError) as error:
            file.read()
        assert error.value.errno == errno.EFBIG


def test_gzip_over_budget_readline_keeps_decoded_position(dummy_fs):
    limit = 1 << 18
    dummy_fs.pipe_file("/data.gz", gzip.compress(b"x" * (limit + 20) + b"\n"))
    dummy_fs.read_all_max_total_bytes = limit
    with dummy_fs.open("/data.gz", "rb", compression="gzip", cache_type="none") as file:
        assert file.read(10) == b"x" * 10
        with pytest.raises(OSError) as error:
            file.readline()
        assert error.value.errno == errno.EFBIG
        assert file.tell() == 10
        assert file.read(4) == b"xxxx"


def test_nonseekable_reader_reports_budget_error(dummy_fs):
    class NonSeekable(io.BytesIO):
        def seekable(self):
            return False

        def seek(self, *args):
            pytest.fail("seek called on a nonseekable stream")

    raw = NonSeekable(b"abcdef")
    dummy_fs.read_all_max_total_bytes = 4
    with _OwnedStream(raw, raw, fs=dummy_fs, path="/data") as file:
        with pytest.raises(OSError) as error:
            file.read()
        assert error.value.errno == errno.EFBIG
        assert error.value.filename == "/data"


@pytest.mark.parametrize("grouped", [False, True])
def test_complete_cache_readlines_budgets_total_bytes(dummy_fs, tmp_path, grouped):
    cached = complete_cache(dummy_fs, tmp_path, b"a\nb\nc\nd")
    dummy_fs.read_all_max_total_bytes = 4
    with reader(cached, grouped) as file:
        with pytest.raises(OSError) as error:
            file.readlines()
        assert error.value.errno == errno.EFBIG
        assert error.value.filename == "/data"
        assert file.tell() == 0

        assert file.readlines(1) == [b"a\n"]
        assert file.readlines(2) == [b"b\n", b"c\n"]
        assert file.readlines(None) == [b"d"]
        assert file.readlines() == []


@pytest.mark.parametrize("grouped", [False, True])
def test_native_binary_readlines_hints_and_budget(dummy_fs, grouped):
    dummy_fs.pipe_file("/data", b"a\nb\nc\nd")
    dummy_fs.read_all_max_total_bytes = 4
    with reader(dummy_fs, grouped) as file:
        with pytest.raises(OSError) as error:
            file.readlines()
        assert error.value.errno == errno.EFBIG
        assert error.value.filename == "/data"
        assert file.tell() == 0

        assert file.readlines(1) == [b"a\n"]
        assert file.readlines(2) == [b"b\n", b"c\n"]
        assert file.readlines(None) == [b"d"]
        assert file.readlines() == []

    dummy_fs.pipe_file("/data", b"a\nlonger\n")
    with reader(dummy_fs, grouped) as file:
        with pytest.raises(OSError) as error:
            file.readlines()
        assert error.value.errno == errno.EFBIG
        assert file.tell() == 0
        assert file.readlines(1) == [b"a\n"]


@pytest.mark.parametrize("cache_type", ["none", "readahead"])
def test_binary_readlines_scans_short_lines_in_chunks(
    dummy_fs, monkeypatch, cache_type
):
    line = b"a\r1234567\n"
    ending = b"ending\r"
    dummy_fs.pipe_file("/data", line * 10_000 + ending)
    with dummy_fs.open("/data", "rb", block_size=4096, cache_type=cache_type) as file:
        calls = []
        original_read = file.read

        def read(size=-1):
            calls.append(size)
            return original_read(size)

        monkeypatch.setattr(file, "read", read)
        assert file.readlines() == [line] * 10_000 + [ending]
        assert calls == [-1]
        assert file.readlines() == []

        file.seek(0)
        calls.clear()
        assert file.readlines(50_000) == [line] * 5001
        assert file.tell() == 50_010
        assert 1 < len(calls) <= 16
        assert file.readline() == line


@pytest.mark.parametrize(
    ("payload", "hint"), [(b"", -1), (b"a\nbb\nz", 1), (b"a\nbb\nz", 2)]
)
def test_binary_readlines_matches_buffered_reader(dummy_fs, payload, hint):
    from io import BufferedReader, BytesIO

    dummy_fs.pipe_file("/text", payload)
    with (
        dummy_fs.open("/text", "rb") as actual,
        BufferedReader(BytesIO(payload)) as expected,
    ):
        assert actual.readlines(hint) == expected.readlines(hint)
        assert actual.tell() == expected.tell()


@pytest.mark.parametrize("grouped", [False, True])
def test_binary_readlines_readahead_respects_the_active_limit(dummy_fs, grouped):
    dummy_fs.pipe_file("/data", b"a\nbb\n" + b"x" * 20)
    dummy_fs.read_all_max_total_bytes = 3
    with reader(dummy_fs, grouped) as file:
        assert file.readlines(1) == [b"a\n"]
        assert file.tell() == 2
        with pytest.raises(OSError) as error:
            file.readlines(4)
        assert error.value.errno == errno.EFBIG
        assert file.tell() == 2


def test_empty_persistent_generation_has_an_offline_backing(
    dummy_fs, tmp_path, monkeypatch
):
    cached = complete_cache(dummy_fs, tmp_path, b"")
    detail = cached._metadata.cached_files[-1]["/data"]
    backing = tmp_path / "cache" / detail["fn"]
    assert backing.read_bytes() == b""

    def unavailable(*args, **kwargs):
        raise AssertionError("complete generation consulted the backend")

    monkeypatch.setattr(dummy_fs, "ukey", unavailable)
    monkeypatch.setattr(dummy_fs, "open", unavailable)
    cached.check_files = False
    with cached.open("/data", "rb") as file:
        assert file.read() == b""
