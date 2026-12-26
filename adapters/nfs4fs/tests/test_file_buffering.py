"""File-buffering and vectorized OpenFiles coverage."""

import errno
import io
import multiprocessing
import os
import tempfile
import threading
from concurrent.futures import ThreadPoolExecutor

import fsspec
import pytest
from fsspec.core import OpenFile, OpenFiles
from fsspec.spec import AbstractBufferedFile

from ._servers import read_waves_for


def _open_files(fs, paths, mode):
    entries = [OpenFile(fs, path, mode=mode) for path in paths]
    return OpenFiles(entries, mode=mode, fs=fs)


def _record_calls(monkeypatch, target, name):
    calls = []
    original = getattr(target, name)

    def recording(*args, **kwargs):
        calls.append((args, kwargs))
        return original(*args, **kwargs)

    monkeypatch.setattr(target, name, recording)
    return calls


@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires fork")
def test_grouped_reader_recovers_after_fork_while_parent_prefetches(
    dummy_fs, monkeypatch
):
    fs = dummy_fs
    fs.block_size = 2
    paths = ["/first", "/second"]
    fs.pipe(dict(zip(paths, (b"abcdef", b"fedcba"))))
    parent = os.getpid()
    entered = threading.Event()
    release = threading.Event()
    observed = []
    preadv = fs._client.preadv

    def hold_parent_fetch(*args, **kwargs):
        if os.getpid() == parent:
            entered.set()
            if not release.wait(10):
                raise TimeoutError("parent read was not released")
        return preadv(*args, **kwargs)

    monkeypatch.setattr(fs._client, "preadv", hold_parent_fetch)
    with _open_files(fs, paths, "rb") as files:

        def read_and_close_in_child():
            assert files[1].read(1) == b"f"
            fs.commit_many(files)
            assert not fs._client._fds

        child = multiprocessing.get_context("fork").Process(
            target=read_and_close_in_child
        )
        worker = threading.Thread(target=lambda: observed.append(files[0].read(1)))
        worker.start()
        try:
            assert entered.wait(5)
            child.start()
            child.join(5)
            assert child.exitcode == 0
        finally:
            release.set()
            worker.join(5)
            if child.is_alive():
                child.kill()
                child.join(5)
        assert observed == [b"a"]
        assert files[0].read() == b"bcdef"
        assert files[1].read() == b"fedcba"


@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires fork")
@pytest.mark.parametrize("compression", [None, "gzip"])
def test_forked_buffered_writer_does_not_touch_parent_spool(dummy_fs, compression):
    import gzip

    fs = dummy_fs
    fs.block_size = 2
    fs.write_buffering = True
    path = "/group-writer"
    files = fs.open_many([OpenFile(fs, path, mode="wb", compression=compression)])
    file = files[0]
    raw = file._buffer_group.files[0]
    payload = b"abcdefgh"
    assert file.write(payload) == len(payload)
    assert raw._write_spool._rolled

    def reject_inherited_writer():
        with pytest.raises(ConnectionError, match="after fork"):
            file.write(b"ZZZZ")
        with pytest.raises(ConnectionError, match="after fork"):
            file.flush()
        with pytest.raises(ConnectionError, match="after fork"):
            fs.commit_many(files)
        assert file.closed
        assert raw._write_spool is None
        assert not fs._client._fds

    child = multiprocessing.get_context("fork").Process(target=reject_inherited_writer)
    child.start()
    try:
        child.join(5)
        assert child.exitcode == 0
        assert fs.cat_file(path) == b""
    finally:
        if child.is_alive():
            child.kill()
            child.join(5)
        fs.commit_many(files)
    output = fs.cat_file(path)
    assert (gzip.decompress(output) if compression else output) == payload


def test_grouped_spool_rollover_completes_short_disk_write(dummy_fs, monkeypatch):
    fs = dummy_fs
    fs.block_size = 4
    fs.write_buffering = True
    make_temporary_file = tempfile.TemporaryFile
    attempts = []

    def short_temporary_file(**kwargs):
        rolled = make_temporary_file(**kwargs)
        write = rolled.write

        def short_write(data):
            attempts.append(bytes(data))
            return write(data if len(attempts) > 1 else data[:2])

        rolled.write = short_write
        return rolled

    monkeypatch.setattr(tempfile, "TemporaryFile", short_temporary_file)
    with _open_files(fs, ["/rollover"], "wb") as (file,):
        assert file.write(b"abcdefgh") == 8
    # Roll the first block to disk before accepting the next one. Finish
    # its short write first so the second block cannot overwrite the tail.
    assert attempts == [b"abcd", b"cd", b"efgh"]
    assert fs.cat_file("/rollover") == b"abcdefgh"


def test_default_read_buffer_reuses_remote_range(dummy_fs, monkeypatch):
    dummy_fs.pipe_file("/buffered", b"abcdefghijklmnopqrstuvwxyz")
    with dummy_fs.open("/buffered", "rb", block_size=8) as file:
        assert isinstance(file, AbstractBufferedFile)
        calls = _record_calls(monkeypatch, file._raw, "_pread_at")
        assert file.read(3) == b"abc"
        assert file.read(3) == b"def"
        assert len(calls) == 1
        assert calls[0][0][0] == 0
        assert calls[0][0][1] >= 8


def test_group_whole_file_read_obeys_allocation_limit(tmp_path):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "group-read-limit"),
        read_all_max_total_bytes=4,
        block_size=2,
        skip_instance_cache=True,
    ) as fs:
        paths = ["/first", "/second"]
        fs.pipe({path: b"123456" for path in paths})
        with _open_files(fs, paths, "rb") as files:
            with pytest.raises(OSError) as error:
                files[0].read()
            assert error.value.errno == errno.EFBIG


@pytest.mark.parametrize(
    "cache_type", ["mmap", "bytes", "blockcache", "first", "background"]
)
def test_per_open_cache_obeys_read_limit_without_rejecting_small_reads(
    dummy_fs, cache_type
):
    fs = dummy_fs
    fs.pipe_file("/data", b"abcdefghijklmnop")
    fs.read_all_max_total_bytes = 2
    with fs.open("/data", "rb", block_size=8, cache_type=cache_type) as reader:
        reader.seek(1)
        with pytest.raises(OSError) as rejected:
            reader.read(3)
        assert rejected.value.errno == errno.EFBIG
        assert reader.tell() == 1
        assert reader.read(2) == b"bc"
        reader.seek(7)
        assert reader.read(2) == b"hi"
        reader.seek(0)
        assert reader.read(2) == b"ab"
        reader.seek(15)
        buffer = bytearray(2)
        assert reader.readinto(buffer) == 1
        assert buffer[:1] == b"p"
        assert reader.read(1) == b""


def test_buffered_readinto_overlap_alignment_and_close(dummy_fs, monkeypatch):
    dummy_fs.pipe_file("/aligned", b"0123456789abcdef")
    file = dummy_fs.open("/aligned", "rb", block_size=4, cache_type="blockcache")
    calls = _record_calls(monkeypatch, file._raw, "_pread_at")
    file.seek(5)
    target = bytearray(2)
    assert file.readinto(target) == 2
    assert target == b"56"
    assert calls[0][0] == (4, 4)
    file.seek(4)
    assert file.read(3) == b"456"
    assert len(calls) == 1
    file.close()
    with pytest.raises(ValueError, match="closed"):
        file.read(1)


def test_none_cache_reads_directly(dummy_fs, monkeypatch):
    dummy_fs.pipe_file("/unbuffered", b"01234567")
    with dummy_fs.open("/unbuffered", "rb", cache_type="none") as file:
        calls = _record_calls(monkeypatch, file._raw, "_pread_at")
        assert file.read(2) == b"01"
        assert file.read(2) == b"23"
    assert len(calls) == 2


@pytest.mark.parametrize(
    "cache_type",
    [
        None,
        "none",
        "readahead",
        "bytes",
        "blockcache",
        "first",
        "all",
        "mmap",
        "background",
    ],
)
def test_registered_read_cache_types(dummy_fs, cache_type):
    dummy_fs.pipe_file("/cache-types", b"0123456789abcdef")
    with dummy_fs.open(
        "/cache-types", "rb", block_size=4, cache_type=cache_type
    ) as file:
        assert file.read(3) == b"012"
        assert file.seek(8) == 8
        assert file.read(4) == b"89ab"
        assert file.seek(-2, 2) == 14
        assert file.read() == b"ef"


@pytest.mark.parametrize("cache_type", ["blockcache", "background", "bytes"])
@pytest.mark.parametrize("grouped", [False, True])
def test_shrink_cannot_shift_cached_tail_into_missing_range(
    dummy_fs, cache_type, grouped
):
    fs = dummy_fs
    fs.block_size = 4
    fs.cache_type = cache_type
    fs.pipe({"/data": b"abcdefghijkl", "/sibling": b"unchanged"})
    context = (
        _open_files(fs, ["/data", "/sibling"], "rb")
        if grouped
        else fs.open("/data", "rb")
    )
    with context as opened:
        reader = opened[0] if grouped else opened
        reader.seek(8)
        assert reader.read(4) == b"ijkl"
        with fs.open("/data", "r+b") as writer:
            writer.truncate(2)
        reader.seek(0)
        with pytest.raises(OSError) as caught:
            reader.read(12)
        assert caught.value.errno == errno.EIO
        assert caught.value.filename == "/data"
        assert reader.tell() == 0
        if grouped:
            assert opened[1].read() == b"unchanged"
    assert not fs._client._fds


@pytest.mark.parametrize("grouped", [False, True])
def test_first_chunk_retries_short_header_after_regrowth(dummy_fs, grouped):
    fs = dummy_fs
    fs.block_size = 4
    fs.cache_type = "first"
    payload = b"abcdefghijkl"
    fs.pipe({"/data": payload, "/sibling": b"unchanged"})
    context = (
        _open_files(fs, ["/data", "/sibling"], "rb")
        if grouped
        else fs.open("/data", "rb")
    )
    with context as opened:
        reader = opened[0] if grouped else opened
        with fs.open("/data", "r+b") as writer:
            writer.truncate(2)
            with pytest.raises(OSError) as caught:
                reader.read(2)
            assert caught.value.errno == errno.EIO
            assert caught.value.filename == "/data"
            assert reader.tell() == 0
            assert reader.cache.cache is None
            writer.seek(2)
            writer.write(payload[2:])
        assert reader.read(len(payload)) == payload
    assert not fs._client._fds


@pytest.mark.skipif("adaptive" not in fsspec.caching.caches, reason="no adaptive cache")
def test_adaptive_short_fill_does_not_stall_prefetch(tmp_path):
    import subprocess
    import sys
    import textwrap

    # A short task can strand the consumer waiting for bytes the producer
    # has already counted. Bound the wait even if the regression returns.
    script = textwrap.dedent("""
        import errno
        import fsspec
        import nfs4fs
        import sys

        with fsspec.filesystem(
            "nfs4", backend="dummy", dummy_root=sys.argv[1], skip_instance_cache=True
        ) as fs:
            fs.pipe_file("/data", b"abcdefghijkl")
            with fs.open("/data", "rb", block_size=4, cache_type="adaptive") as reader:
                with fs.open("/data", "r+b") as writer:
                    writer.truncate(2)
                try:
                    reader.read(4)
                except OSError as error:
                    assert error.errno == errno.EIO
                    assert reader.tell() == 0
                else:
                    raise AssertionError("accepted a short adaptive fill")
        """)
    subprocess.run(
        [sys.executable, "-c", script, str(tmp_path)], check=True, timeout=10
    )


@pytest.mark.parametrize("cancel_close", [False, True])
def test_background_reader_close_keeps_descriptor_until_prefetch_stops(
    dummy_fs, monkeypatch, cancel_close
):
    fs = dummy_fs
    fs.pipe_file("/background", b"0123456789abcdef")
    reader = fs.open("/background", "rb", block_size=4, cache_type="background")
    cache = reader.cache
    main = threading.get_ident()
    prefetch_entered = threading.Event()
    release_prefetch = threading.Event()
    shutdown_entered = threading.Event()
    original_fetch = cache.fetcher
    shutdown = cache._thread_executor.shutdown
    cancelled = KeyboardInterrupt("interrupted background shutdown")

    def pause_prefetch(start, end):
        if threading.get_ident() != main:
            prefetch_entered.set()
            assert release_prefetch.wait(5)
        return original_fetch(start, end)

    def record_shutdown(*args, **kwargs):
        shutdown_entered.set()
        if cancel_close and not release_prefetch.is_set():
            raise cancelled
        return shutdown(*args, **kwargs)

    monkeypatch.setattr(cache, "fetcher", pause_prefetch)
    monkeypatch.setattr(cache._thread_executor, "shutdown", record_shutdown)
    try:
        assert reader.read(1) == b"0"
        assert prefetch_entered.wait(5)
        token = reader._fd
        if cancel_close:
            with pytest.raises(KeyboardInterrupt) as failure:
                reader.__exit__(None, None, None)
            assert failure.value is cancelled
            assert fs._client._deferred_close == {token}
            fs.info("/background")
            assert not fs._client._fds
        else:
            with ThreadPoolExecutor(max_workers=1) as executor:
                closing = executor.submit(reader.close)
                try:
                    assert shutdown_entered.wait(5)
                    assert fs._client.descriptor_valid(token)
                    assert not reader._raw.closed
                finally:
                    release_prefetch.set()
                closing.result(timeout=5)
    finally:
        release_prefetch.set()
        reader.close()
    assert reader.closed
    assert not fs._client._fds and not fs._client._deferred_close


@pytest.mark.parametrize("error_type", [OSError, NotImplementedError])
def test_background_aligned_read_does_not_require_the_next_block(
    dummy_fs, monkeypatch, error_type
):
    fs = dummy_fs
    fs.pipe_file("/data", b"abcdefghijkl")
    original = fs._client.pread

    def fail_next_block(token, length, offset):
        if offset == 4:
            raise error_type("unreadable next block")
        return original(token, length, offset)

    monkeypatch.setattr(fs._client, "pread", fail_next_block)
    with fs.open("/data", "rb", block_size=4, cache_type="background") as reader:
        assert reader.read(4) == b"abcd"
        assert reader.cache._fetch_future.exception(timeout=5) is not None
        reader.seek(8)
        assert reader.read(4) == b"ijkl"
        reader.seek(4)
        with pytest.raises(error_type, match="unreadable next block"):
            reader.read(4)
        assert reader.tell() == 4


def test_background_demand_reads_each_block_once_when_lru_is_smaller(
    dummy_fs, monkeypatch
):
    fs = dummy_fs
    fs.pipe_file("/data", b"abcdefgh")
    reads = _record_calls(monkeypatch, fs._client, "pread")
    with fs.open(
        "/data",
        "rb",
        block_size=4,
        cache_type="background",
        cache_options={"maxblocks": 1},
    ) as reader:
        assert reader.read(8) == b"abcdefgh"
        assert [(args[2], args[1]) for args, _ in reads] == [(0, 4), (4, 4)]
        assert reader.cache._fetch_future is None


def test_background_cache_keeps_grouped_foreground_reads(dummy_fs, monkeypatch):
    fs = dummy_fs
    paths = ["/first", "/second"]
    fs.pipe(dict(zip(paths, [b"0123456789abc", b"abcdefghijklm"])))
    vectors = _record_calls(monkeypatch, fs._client, "preadv")
    files = fs.open_many(
        [OpenFile(fs, path, "rb") for path in paths],
        block_size=4,
        cache_type="background",
    )
    try:
        assert files[0].read(1) == b"0"
        assert files[1].read(1) == b"a"
        assert len(vectors) == 1
        assert vectors[0][0][2] == [4, 4]
    finally:
        fs.commit_many(files)
    assert not fs._client._fds


def test_background_prefetch_reconnect_leaves_reopen_to_grouped_reader(
    dummy_fs, monkeypatch
):
    fs = dummy_fs
    paths = ["/first", "/second"]
    fs.pipe(dict(zip(paths, [b"0123456789abcdef", b"abcdefghijklmnop"])))
    files = fs.open_many(
        [OpenFile(fs, path, "rb") for path in paths],
        block_size=4,
        cache_type="background",
    )
    reader = files[0]
    entered = threading.Event()
    release = threading.Event()
    pread = fs._client.pread
    main = threading.get_ident()

    def pause_prefetch(token, length, offset):
        if threading.get_ident() != main and not release.is_set():
            entered.set()
            assert release.wait(5)
        return pread(token, length, offset)

    monkeypatch.setattr(fs._client, "pread", pause_prefetch)
    try:
        assert reader.read(1) == b"0"
        assert entered.wait(5)
        future = reader.cache._fetch_future
        original = reader._fd
        fs._client.reconnect()
        reader.seek(8)
        assert reader.read(1) == b"8"
        reopened = reader._fd
        assert reopened != original
        release.set()
        assert future.exception(timeout=5) is not None

        reader.seek(4)
        assert reader.read(1) == b"4"
        assert reader._fd == reopened
        assert fs._client.descriptor_valid(reopened)
        assert set(fs._client._fds) <= {file._fd for file in files}
    finally:
        release.set()
        fs.commit_many(files)
    assert not fs._client._fds


def test_known_parts_cache_type(dummy_fs, monkeypatch):
    dummy_fs.pipe_file("/known-parts", b"0123456789abcdef")
    with dummy_fs.open(
        "/known-parts",
        "rb",
        block_size=4,
        cache_type="parts",
        cache_options={
            "data": {(0, 4): b"0123", (4, 16): b"456789abcdef"},
            "strict": True,
        },
    ) as file:
        calls = _record_calls(monkeypatch, file._raw, "_pread_at")
        assert file.read(4) == b"0123"
        assert calls == []
        assert file.read(4) == b"4567"
        assert calls == []


def test_scalar_whole_file_read_keeps_open_descriptor(dummy_fs):
    dummy_fs.pipe_file("/whole", b"whole file")
    with dummy_fs.open("/whole", "rb") as file:
        # Whole-file reads on a scalar handle use its pinned descriptor.
        descriptor = file._fd
        assert descriptor is not None
        assert file.read() == b"whole file"
        assert file._fd == descriptor


def test_update_modes_remain_raw(dummy_fs):
    dummy_fs.pipe_file("/update", b"abcd")
    with dummy_fs.open("/update", "r+b", block_size=2) as file:
        assert not file._using_buffer
        file.seek(1)
        file.write(b"XY")
        file.seek(0)
        assert file.read() == b"aXYd"


def test_open_files_batches_buffer_misses(dummy_fs, monkeypatch):
    paths = [f"/read-{index}" for index in range(4)]
    dummy_fs.pipe({path: bytes([65 + index]) * 16 for index, path in enumerate(paths)})
    calls = _record_calls(monkeypatch, dummy_fs._client, "preadv")
    with _open_files(dummy_fs, paths, "rb") as files:
        for index, file in enumerate(files):
            assert file.read(4) == bytes([65 + index]) * 4
    assert len(calls) == 1
    assert len(calls[0][0][0]) == len(paths)


def test_open_files_batches_open_stat_and_close(dummy_fs, monkeypatch):
    paths = [f"/lifecycle-{index}" for index in range(4)]
    dummy_fs.pipe({path: b"data" for path in paths})
    opens = _record_calls(monkeypatch, dummy_fs._client, "open_many")
    stats = _record_calls(monkeypatch, dummy_fs._client, "fstat_many")
    closes = _record_calls(monkeypatch, dummy_fs._client, "close_many")
    with _open_files(dummy_fs, paths, "rb") as files:
        assert files[0].read(1) == b"d"
    assert [len(call[0][0]) for call in opens] == [4]
    assert [len(call[0][0]) for call in stats] == [4]
    assert [len(call[0][0]) for call in closes] == [4]


def test_group_handles_mixed_sizes_and_seek_patterns(dummy_fs, monkeypatch):
    contents = {
        "/mixed-a": b"ab",
        "/mixed-b": b"0123456789",
        "/mixed-c": b"ABCDEFGHIJKLMNO",
    }
    dummy_fs.pipe(contents)
    calls = _record_calls(monkeypatch, dummy_fs._client, "preadv")
    with _open_files(dummy_fs, list(contents), "rb") as files:
        assert files[0].read(4) == b"ab"
        files[1].seek(8)
        assert files[1].read(4) == b"89"
        files[2].seek(4)
        assert files[2].read(3) == b"EFG"
    assert calls


def test_open_files_whole_reads_are_vectorized(dummy_fs, monkeypatch):
    paths = [f"/whole-{index}" for index in range(4)]
    expected = {path: bytes([65 + index]) * 16 for index, path in enumerate(paths)}
    dummy_fs.pipe(expected)
    calls = _record_calls(monkeypatch, dummy_fs._client, "preadv")
    with _open_files(dummy_fs, paths, "rb") as files:
        assert [file.read() for file in files] == [expected[path] for path in paths]
    assert len(calls) == 1


def test_open_files_respects_vector_byte_cap(tmp_path, monkeypatch):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "cap"),
        block_size=4,
        max_batch_bytes=12,
        skip_instance_cache=True,
    ) as fs:
        paths = [f"/cap-{index}" for index in range(4)]
        fs.pipe({path: bytes([65 + index]) * 16 for index, path in enumerate(paths)})
        calls = _record_calls(monkeypatch, fs._client, "preadv")
        with _open_files(fs, paths, "rb") as files:
            assert [file.read(2) for file in files] == [
                bytes([65 + index]) * 2 for index in range(4)
            ]
        assert len(calls) == 2
        assert all(sum(call[0][2]) <= 12 for call in calls)


def test_group_retains_at_most_one_speculative_block_per_sibling(tmp_path, monkeypatch):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "one-block"),
        block_size=4,
        cache_type="blockcache",
        skip_instance_cache=True,
    ) as fs:
        paths = [f"/one-block-{index}" for index in range(3)]
        fs.pipe({path: bytes([65 + index]) * 20 for index, path in enumerate(paths)})
        calls = _record_calls(monkeypatch, fs._client, "preadv")
        with _open_files(fs, paths, "rb") as files:
            assert files[0].read(12) == b"A" * 12
            sibling_ranges = [
                key
                for key in files[0]._buffer_group._ranges
                if key[0] in {id(files[1]), id(files[2])}
            ]
            assert len(sibling_ranges) == 2
            assert all(end - start <= 4 for _, start, end in sibling_ranges)
        # Older fsspec blockcache versions fetch one extra boundary block.
        # Only the first miss may fan out; all later misses stay on the file
        # being consumed because each sibling already owns one speculative
        # block.
        assert len(calls) >= 3
        assert len(calls[0][0][0]) == 3
        assert all(len(call[0][0]) == 1 for call in calls[1:])


@pytest.mark.parametrize("size", [-1, 2])
@pytest.mark.parametrize(
    "limit", ["batch_size", "max_batch_bytes", "read_all_max_total_bytes"]
)
def test_group_stops_scanning_siblings_when_batch_is_full(
    dummy_fs, monkeypatch, size, limit
):
    paths = [f"/bounded-{i}" for i in range(4)]
    dummy_fs.pipe({path: b"data" for path in paths})
    with _open_files(dummy_fs, paths, "rb") as files:
        monkeypatch.setattr(dummy_fs, limit, 2 if limit == "batch_size" else 8)
        checked = []
        for file in files:
            monkeypatch.setattr(
                file, "_has_read_cache", lambda f=file: checked.append(f.path) or True
            )
        assert files[0].read(size) == (b"data" if size < 0 else b"da")
        assert files[1].path in checked
        assert files[2].path not in checked
        assert files[3].path not in checked


def test_group_whole_read_only_prefetches_one_sibling_block(tmp_path, monkeypatch):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "whole-cap"),
        block_size=4,
        skip_instance_cache=True,
    ) as fs:
        paths = [f"/whole-cap-{index}" for index in range(3)]
        fs.pipe({path: bytes([65 + index]) * 20 for index, path in enumerate(paths)})
        calls = _record_calls(monkeypatch, fs._client, "preadv")
        with _open_files(fs, paths, "rb") as files:
            assert files[0].read() == b"A" * 20
        assert calls[0][0][2] == [20, 4, 4]


def test_vectorized_buffering_can_be_disabled(tmp_path, monkeypatch):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "disabled"),
        block_size=4,
        vectorized_buffering=False,
        skip_instance_cache=True,
    ) as fs:
        paths = [f"/disabled-{index}" for index in range(3)]
        fs.pipe({path: b"data" for path in paths})
        calls = _record_calls(monkeypatch, fs._client, "pread")
        with _open_files(fs, paths, "rb") as files:
            assert [file.read(2) for file in files] == [b"da"] * 3
        assert len(calls) == 3


def test_concurrent_group_reads_share_one_vector_fetch(dummy_fs, monkeypatch):
    paths = [f"/thread-{index}" for index in range(4)]
    dummy_fs.pipe({path: bytes([65 + index]) * 16 for index, path in enumerate(paths)})
    calls = _record_calls(monkeypatch, dummy_fs._client, "preadv")
    with _open_files(dummy_fs, paths, "rb") as files:
        barrier = threading.Barrier(len(files))
        results = [None] * len(files)

        def read_one(index):
            barrier.wait()
            results[index] = files[index].read(4)

        threads = [
            threading.Thread(target=read_one, args=(index,))
            for index in range(len(files))
        ]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
    assert results == [bytes([65 + index]) * 4 for index in range(4)]
    assert len(calls) == 1


def test_group_read_reconnects_and_reopens_once(dummy_fs, monkeypatch):
    paths = ["/retry-a", "/retry-b"]
    dummy_fs.pipe({path: b"retry-data" for path in paths})
    original = dummy_fs._client.preadv
    attempts = 0

    def flaky(*args, **kwargs):
        nonlocal attempts
        attempts += 1
        if attempts == 1:
            raise ConnectionError("injected read failure")
        return original(*args, **kwargs)

    monkeypatch.setattr(dummy_fs._client, "preadv", flaky)
    with _open_files(dummy_fs, paths, "rb") as files:
        assert [file.read(2) for file in files] == [b"re", b"re"]
    assert attempts == 2


@pytest.mark.parametrize(
    "cache_type", ["first", "blockcache", "background", "mmap", "bytes", "readahead"]
)
def test_group_read_after_short_speculation(dummy_fs, monkeypatch, cache_type):
    fs = dummy_fs
    fs.cache_type = cache_type
    fs.block_size = 4
    payload = b"abcdefghij"
    fs.pipe({"/short": b"xy", "/long": payload})
    calls = _record_calls(monkeypatch, fs._client, "preadv")

    with _open_files(fs, ["/short", "/long"], "rb") as (short, long):
        assert short.read(1) == b"x"
        before = len(calls)
        assert long.read(1) == b"a"
        if cache_type in ("bytes", "readahead"):
            assert len(calls) == before
        assert [long.read(1) for _ in payload[1:]] == [
            bytes((value,)) for value in payload[1:]
        ]
        assert long.tell() == len(payload)
        assert long.read(1) == b""
    assert not fs._client._fds


def test_group_bytes_cache_keeps_offsets_when_prepending(dummy_fs):
    fs = dummy_fs
    fs.cache_type = "bytes"
    fs.block_size = 4
    paths = ["/end-primer", "/start-primer", "/long"]
    fs.pipe(dict(zip(paths, (b"ABCDEF", b"ABC", b"abcdefghij"))))

    with _open_files(fs, paths, "rb") as (end_primer, start_primer, long):
        end_primer.seek(4)
        long.seek(4)
        assert end_primer.read(1) == b"E"
        assert long.read(1) == b"e"

        start_primer.seek(2)
        long.seek(2)
        assert start_primer.read(1) == b"C"
        assert long.read(1) == b"c"
        assert long.read(1) == b"d"
        assert long.read() == b"efghij"


def test_group_read_to_eof_after_speculative_prefix(dummy_fs):
    contents = {
        "/tail-primer": b"A" * 20,
        "/tail-reader": b"0123456789abcdefghij",
    }
    dummy_fs.block_size = 4
    dummy_fs.pipe(contents)
    with _open_files(dummy_fs, list(contents), "rb") as files:
        assert files[0].read(2) == b"AA"
        assert files[1].seek(2) == 2
        assert files[1].read() == contents["/tail-reader"][2:]


@pytest.mark.parametrize("grouped", [False, True])
def test_force_flushed_writer_refuses_more_bytes_and_closes(dummy_fs, grouped):
    fs = dummy_fs
    fs.write_buffering = True
    fs.block_size = 16
    if grouped:
        files = fs.open_many([OpenFile(fs, "/target", mode="wb")])
        file = files[0]
    else:
        file = fs.open("/target", "wb")
    try:
        file.write(b"kept")
        file.flush(force=True)
        with pytest.raises(ValueError, match="force-flushed"):
            file.write(b"extra")
        with pytest.raises(ValueError, match="force-flushed"):
            file.truncate(0)
    finally:
        file.close()
        if grouped:
            fs.commit_many(files)
    assert fs.cat_file("/target") == b"kept"
    assert not fs._client._fds


def test_direct_write_buffer_flushes_explicitly(tmp_path):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "direct-write"),
        write_buffering=True,
        block_size=8,
        skip_instance_cache=True,
    ) as fs:
        with fs.open("/buffered", "wb") as file:
            file.write(b"small")
            assert fs.cat_file("/buffered") == b""
            file.flush()
            assert fs.cat_file("/buffered") == b"small"
        assert fs.cat_file("/buffered") == b"small"


@pytest.mark.parametrize("force", [False, True])
def test_scalar_explicit_flush_can_retry_after_cache_preflight(
    tmp_path, monkeypatch, force
):
    class Cache:
        pass

    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "scalar-preflight"),
        write_buffering=True,
        block_size=8,
        skip_instance_cache=True,
    ) as fs:
        calls = _record_calls(monkeypatch, fs._client, "pwrite")
        with fs.open("/output", "wb") as file:
            file.write(b"data")
            cache = Cache()
            invalidations = 0

            def invalidate(_cache, _paths, **_kwargs):
                nonlocal invalidations
                invalidations += 1
                if invalidations == 1:
                    raise TimeoutError("cache preflight")

            fs._register_persistent_cache(cache, invalidate)
            with pytest.raises(TimeoutError, match="cache preflight"):
                file.flush(force=force)
            assert not calls
            file.flush(force=force)
            assert len(calls) == 1
        assert fs.cat_file("/output") == b"data"


def test_direct_write_automatically_flushes_only_complete_blocks(tmp_path):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "direct-blocks"),
        write_buffering=True,
        block_size=4,
        skip_instance_cache=True,
    ) as fs:
        with fs.open("/buffered", "wb") as file:
            assert file.write(b"123456789") == 9
            assert fs.cat_file("/buffered") == b"12345678"
        assert fs.cat_file("/buffered") == b"123456789"


def test_direct_write_preserves_partial_block_across_calls(tmp_path):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "direct-remainder"),
        write_buffering=True,
        block_size=4,
        skip_instance_cache=True,
    ) as fs:
        with fs.open("/buffered", "wb") as file:
            file.write(b"12345")
            file.write(b"67")
        assert fs.cat_file("/buffered") == b"1234567"


def test_direct_buffered_append_starts_at_end(tmp_path):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "direct-append"),
        write_buffering=True,
        block_size=4,
        skip_instance_cache=True,
    ) as fs:
        fs.pipe_file("/buffered", b"old")
        with fs.open("/buffered", "ab") as file:
            assert file.tell() == 3
            file.write(b"-new")
            assert file.tell() == 7
        assert fs.cat_file("/buffered") == b"old-new"


def test_direct_buffered_write_is_unusable_after_transport_failure(
    tmp_path, monkeypatch
):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "direct-failure"),
        write_buffering=True,
        block_size=8,
        skip_instance_cache=True,
    ) as fs:
        attempts = 0

        def ambiguous_failure(*args, **kwargs):
            nonlocal attempts
            attempts += 1
            raise ConnectionError("injected ambiguous direct write")

        monkeypatch.setattr(fs._client, "pwrite", ambiguous_failure)
        file = fs.open("/buffered", "wb")
        file.write(b"small")
        with pytest.raises(ConnectionError, match="injected ambiguous direct write"):
            file.flush()
        with pytest.raises(ConnectionError, match="unusable"):
            file.write(b"more")
        with pytest.raises(ConnectionError, match="unusable"):
            file.close()
        assert file.closed
        assert attempts == 1


def test_open_many_closes_descriptors_when_size_discovery_fails(dummy_fs, monkeypatch):
    paths = ["/stat-failure-a", "/stat-failure-b"]
    dummy_fs.pipe({path: b"data" for path in paths})
    closes = _record_calls(monkeypatch, dummy_fs._client, "close_many")

    def fail_fstat(*args, **kwargs):
        raise OSError("injected fstat failure")

    monkeypatch.setattr(dummy_fs._client, "fstat_many", fail_fstat)
    with pytest.raises(OSError, match="injected fstat failure"):
        with _open_files(dummy_fs, paths, "rb"):
            pass
    assert len(closes) == 1
    assert len(closes[0][0][0]) == 2


def test_open_many_retains_cleanup_ownership_when_close_also_fails(
    dummy_fs, monkeypatch
):
    paths = ["/cleanup-a", "/cleanup-b"]
    dummy_fs.pipe({path: b"data" for path in paths})
    original_close = dummy_fs._client.close_many

    def fail_fstat(*args, **kwargs):
        raise OSError("injected setup failure")

    def fail_close(*args, **kwargs):
        raise ConnectionError("injected cleanup failure")

    monkeypatch.setattr(dummy_fs._client, "fstat_many", fail_fstat)
    monkeypatch.setattr(dummy_fs._client, "close_many", fail_close)
    with pytest.raises(OSError, match="injected setup failure") as exc_info:
        with _open_files(dummy_fs, paths, "rb"):
            pass
    assert isinstance(exc_info.value.__cause__, ConnectionError)
    deferred = set(dummy_fs._client._deferred_close)
    assert len(deferred) == 2
    assert deferred <= set(dummy_fs._client._fds)

    monkeypatch.setattr(dummy_fs._client, "close_many", original_close)
    assert dummy_fs.exists("/cleanup-a")
    assert not dummy_fs._client._deferred_close
    assert deferred.isdisjoint(dummy_fs._client._fds)


def test_group_close_failure_keeps_descriptors_armed_for_retry(dummy_fs, monkeypatch):
    paths = ["/close-retry-a", "/close-retry-b"]
    dummy_fs.pipe({path: b"data" for path in paths})
    opened = _open_files(dummy_fs, paths, "rb").__enter__()
    descriptors = [file._fd for file in opened]
    original = dummy_fs._client.close_many
    attempts = 0

    def fail_once(fds):
        nonlocal attempts
        attempts += 1
        if attempts == 1:
            raise ConnectionError("injected grouped close failure")
        return original(fds)

    monkeypatch.setattr(dummy_fs._client, "close_many", fail_once)
    opened[0].close()
    assert opened[0].closed
    with pytest.raises(ConnectionError, match="injected grouped close failure"):
        opened[1].close()
    assert not opened[1].closed
    assert [file._fd for file in opened] == descriptors
    opened[1].close()
    assert all(file.closed for file in opened)
    assert attempts == 2


def test_group_close_failure_retries_only_uncompleted_suffix(dummy_fs, monkeypatch):
    paths = ["/close-prefix-a", "/close-prefix-b", "/close-prefix-c"]
    dummy_fs.pipe({path: b"data" for path in paths})
    opened = _open_files(dummy_fs, paths, "rb").__enter__()
    original = dummy_fs._client.close_many
    calls = []

    def fail_after_prefix(fds):
        calls.append(list(fds))
        if len(calls) == 1:
            original(fds[:1])
            error = OSError("injected indexed close failure")
            error.index = 1
            raise error
        return original(fds)

    monkeypatch.setattr(dummy_fs._client, "close_many", fail_after_prefix)
    opened[0].close()
    opened[1].close()
    with pytest.raises(OSError, match="indexed close failure"):
        opened[2].close()
    assert opened[0]._fd is None
    assert opened[1]._fd is not None
    opened[2].close()
    assert len(calls[0]) == 3
    assert len(calls[1]) == 2
    assert all(file.closed for file in opened)


def test_open_files_flushes_writes_in_vector_waves(tmp_path, monkeypatch):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "group-write"),
        write_buffering=True,
        block_size=4,
        skip_instance_cache=True,
    ) as fs:
        paths = [f"/part-{index}" for index in range(3)]
        calls = _record_calls(monkeypatch, fs._client, "pwritev")
        with _open_files(fs, paths, "wb") as files:
            for index, file in enumerate(files):
                file.write(bytes([65 + index]) * 9)
            assert [fs.cat_file(path) for path in paths] == [b""] * 3
        assert [fs.cat_file(path) for path in paths] == [
            bytes([65 + index]) * 9 for index in range(3)
        ]
        assert len(calls) == 3
        assert all(len(call[0][0]) == 3 for call in calls)


@pytest.mark.parametrize("force", [False, True])
def test_grouped_explicit_flush_can_retry_after_cache_preflight(
    tmp_path, monkeypatch, force
):
    class Cache:
        pass

    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "preflight"),
        write_buffering=True,
        block_size=8,
        skip_instance_cache=True,
    ) as fs:
        calls = _record_calls(monkeypatch, fs._client, "pwritev")
        with _open_files(fs, ["/first", "/second"], "wb") as files:
            files[1].write(b"data")
            cache = Cache()
            invalidations = 0

            def invalidate(_cache, _paths, **_kwargs):
                nonlocal invalidations
                invalidations += 1
                if invalidations == 1:
                    raise TimeoutError("cache preflight")

            fs._register_persistent_cache(cache, invalidate)
            with pytest.raises(TimeoutError, match="cache preflight"):
                files[1].flush(force=force)
            assert not calls
            files[1].flush(force=force)
            assert len(calls) == 1
        assert fs.cat_file("/second") == b"data"


def test_grouped_flush_reports_native_progress_across_waves(tmp_path, monkeypatch):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "native-failure"),
        write_buffering=True,
        block_size=4,
        max_batch_bytes=8,
        skip_instance_cache=True,
    ) as fs:
        original = fs._client.pwritev
        native_error = OSError(errno.ENOSPC, "injected native failure")
        native_error.bytes_written = 2
        calls = []

        def write(fds, offsets, data):
            calls.append(list(offsets))
            if len(calls) == 2:
                assert original(fds, offsets, [data[0][:2], data[1]]) == [2, 4]
                return [native_error, 4]
            return original(fds, offsets, data)

        monkeypatch.setattr(fs._client, "pwritev", write)
        with pytest.raises(OSError) as error:
            with _open_files(fs, ["/first", "/second"], "wb") as files:
                for file in files:
                    file.write(b"abcdefgh")

        assert calls == [[0, 0], [4, 4]]
        assert error.value is native_error
        assert error.value.index == 0
        assert error.value.bytes_written == 2
        assert error.value.bytes_written_by_index == {0: 6, 1: 8}
        assert all(file.closed for file in files)
        assert not fs._client._fds
        assert fs.cat_file("/first") == b"abcdef"
        assert fs.cat_file("/second") == b"abcdefgh"


@pytest.mark.parametrize("mode", ["wb", "ab"])
@pytest.mark.parametrize("batch_size", [1, 3])
@pytest.mark.parametrize("earlier_transport", [False, True])
def test_grouped_flush_prefers_unknown_completion_and_keeps_confirmed_progress(
    dummy_fs, monkeypatch, mode, batch_size, earlier_transport
):
    fs = dummy_fs
    fs.write_buffering = True
    fs.block_size = 8
    fs.batch_size = batch_size
    paths = ["/rejected", "/ambiguous", "/healthy"]
    fs.pipe({path: b"old" for path in paths})
    appending = mode == "ab"
    name = "appendv" if appending else "pwritev"
    write = getattr(fs._client, name)
    rejected = (
        TimeoutError(errno.ETIMEDOUT, "transport rejection")
        if earlier_transport
        else PermissionError(errno.EACCES, "known rejection")
    )
    rejected.failure_state = "not_attempted"
    if earlier_transport:
        rejected.transport_kind = "timeout"
    ambiguous = OSError(errno.EIO, "uncertain write completion")
    ambiguous.failure_state = "unknown"
    ambiguous.bytes_written = 2
    writes = 0

    def inject(fds, *args):
        nonlocal writes
        datas = args[-1]
        outcomes = []
        for index, (fd, data) in enumerate(zip(fds, datas)):
            position = writes
            writes += 1
            if position == 0:
                outcomes.append(rejected)
                continue
            committed = data[:2] if position == 1 else data
            result = (
                write([fd], [committed])
                if appending
                else write([fd], [args[0][index]], [committed])
            )[0]
            assert (result[0] if appending else result) == len(committed)
            outcomes.append(ambiguous if position == 1 else result)
        return outcomes

    monkeypatch.setattr(fs._client, name, inject)
    with pytest.raises(OSError) as caught:
        with _open_files(fs, paths, mode) as files:
            for file in files:
                file.write(b"abcdef")
    assert caught.value is ambiguous
    assert ambiguous.failure_state == "unknown"
    assert ambiguous.index == 1
    assert ambiguous.filename == "/ambiguous"
    assert ambiguous.bytes_written == 2
    assert ambiguous.bytes_written_by_index == {1: 2, 2: 6}
    assert rejected.index == 0
    assert writes == 3
    assert all(file.closed for file in files)
    assert not fs._client._fds
    if appending:
        assert [fs.cat_file(path) for path in paths] == [b"old", b"oldab", b"oldabcdef"]
    else:
        assert [fs.cat_file(path) for path in paths] == [b"", b"ab", b"abcdef"]


def test_grouped_flush_retains_earlier_unknown_when_later_vector_raises(
    dummy_fs, monkeypatch
):
    fs = dummy_fs
    fs.write_buffering = True
    fs.batch_size = 1
    paths = ["/ambiguous", "/rejected"]
    write = fs._client.pwritev
    ambiguous = OSError(errno.EIO, "uncertain first write")
    ambiguous.failure_state = "unknown"
    ambiguous.bytes_written = 2
    rejected = PermissionError(errno.EACCES, "later vector rejected")
    rejected.index = 0
    attempts = 0

    def inject(fds, offsets, datas):
        nonlocal attempts
        attempts += 1
        if attempts == 1:
            assert write(fds, offsets, [datas[0][:2]]) == [2]
            return [ambiguous]
        raise rejected

    monkeypatch.setattr(fs._client, "pwritev", inject)
    with pytest.raises(OSError) as caught:
        with _open_files(fs, paths, "wb") as files:
            for file in files:
                file.write(b"abcdef")
    assert caught.value is ambiguous
    assert caught.value.__cause__ is rejected
    assert ambiguous.bytes_written_by_index == {0: 2}
    assert (ambiguous.index, ambiguous.filename) == (0, paths[0])
    assert (rejected.index, rejected.filename) == (1, paths[1])
    assert fs.cat_file(paths[0]) == b"ab"
    assert fs.cat_file(paths[1]) == b""
    assert not fs._client._fds


@pytest.mark.parametrize("native_failure", [False, True])
def test_grouped_flush_preserves_native_outcomes_on_cache_postflight_error(
    tmp_path, monkeypatch, native_failure
):
    class Cache:
        pass

    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "postflight"),
        write_buffering=True,
        block_size=8,
        skip_instance_cache=True,
    ) as fs:
        original = fs._client.pwritev
        native_error = PermissionError(errno.EACCES, "injected native failure")
        native_error.bytes_written = 2
        sibling_error = OSError(errno.ENOSPC, "injected sibling failure")
        sibling_error.bytes_written = 3
        calls = []

        def write(fds, offsets, data):
            calls.append(list(fds))
            if native_failure:
                result = original(fds, offsets, [data[0][:2], data[1][:3], data[2]])
                assert result == [2, 3, 4]
                return [native_error, sibling_error, result[2]]
            return original(fds, offsets, data)

        monkeypatch.setattr(fs._client, "pwritev", write)
        cleanup = ValueError("cache postflight")

        with pytest.raises((PermissionError, ValueError)) as exc:
            with _open_files(fs, ["/first", "/second", "/third"], "wb") as files:
                for file in files:
                    file.write(b"data")
                cache = Cache()
                invalidations = 0

                def invalidate(_cache, _paths, **_kwargs):
                    nonlocal invalidations
                    invalidations += 1
                    if invalidations == 2:
                        raise cleanup

                fs._register_persistent_cache(cache, invalidate)

        assert len(calls) == 1
        assert all(file.closed for file in files)
        assert not fs._client._fds
        if native_failure:
            assert exc.value is native_error
            assert exc.value.__cause__ is cleanup
            assert exc.value.index == 0
            assert exc.value.bytes_written_by_index == {0: 2, 1: 3, 2: 4}
            assert fs.cat_file("/first") == b"da"
            assert fs.cat_file("/second") == b"dat"
        else:
            assert exc.value is cleanup
            assert exc.value.bytes_written_by_index == {0: 4, 1: 4, 2: 4}
            assert fs.cat_file("/first") == b"data"
            assert fs.cat_file("/second") == b"data"
        assert fs.cat_file("/third") == b"data"


@pytest.mark.parametrize("cancel", [False, True])
def test_grouped_flush_preserves_progress_and_cancellation_across_waves(
    tmp_path, monkeypatch, cancel
):
    class Cache:
        pass

    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "multiwave"),
        write_buffering=True,
        batch_size=1,
        block_size=8,
        skip_instance_cache=True,
    ) as fs:
        paths = ["/first", "/second"]
        calls = []
        original = fs._client.pwritev
        denied = PermissionError(errno.EACCES, "first wave failed")
        failure = (
            KeyboardInterrupt("preflight cancelled")
            if cancel
            else ValueError("cache postflight")
        )

        def write(fds, offsets, data):
            calls.append(list(fds))
            return [denied] if cancel else original(fds, offsets, data)

        monkeypatch.setattr(fs._client, "pwritev", write)
        with pytest.raises(type(failure)) as exc:
            with _open_files(fs, paths, "wb") as files:
                for file in files:
                    file.write(b"data")
                cache = Cache()
                invalidations = 0

                def invalidate(_cache, _paths, **_kwargs):
                    nonlocal invalidations
                    invalidations += 1
                    if invalidations == (3 if cancel else 4):
                        raise failure

                fs._register_persistent_cache(cache, invalidate)
        assert exc.value is failure
        assert all(file.closed for file in files)
        assert not fs._client._fds
        assert getattr(exc.value, "failure_state", None) is None
        if cancel:
            assert exc.value.__cause__ is denied
            assert len(calls) == 1
            assert [fs.cat_file(path) for path in paths] == [b"", b""]
        else:
            assert len(calls) == 2
            assert exc.value.bytes_written_by_index == {0: 4, 1: 4}
            assert [fs.cat_file(path) for path in paths] == [b"data", b"data"]


@pytest.mark.parametrize("mode", ["wb", "ab"])
def test_grouped_flush_marks_dispatched_cancellation_unknown(
    dummy_fs, monkeypatch, mode
):
    fs = dummy_fs
    fs.write_buffering = True
    fs.batch_size = 1
    fs.block_size = 8
    paths = ["/first", "/second"]
    prefix = b"old" if mode == "ab" else b""
    fs.pipe({path: prefix for path in paths})
    method = "appendv" if mode == "ab" else "pwritev"
    original = getattr(fs._client, method)
    cancellation = KeyboardInterrupt("write outcome interrupted")
    calls = []

    def interrupt_second_wave(fds, *args):
        calls.append(args[-1])
        result = original(fds, *args)
        if len(calls) == 2:
            raise cancellation
        return result

    monkeypatch.setattr(fs._client, method, interrupt_second_wave)
    with pytest.raises(KeyboardInterrupt) as exc:
        with _open_files(fs, paths, mode) as files:
            for file in files:
                file.write(b"data")

    assert exc.value is cancellation
    assert cancellation.failure_state == "unknown"
    assert cancellation.bytes_written_by_index == {0: 4}
    assert calls == [[b"data"], [b"data"]]
    assert all(file.closed for file in files)
    assert not fs._client._fds
    assert [fs.cat_file(path) for path in paths] == [prefix + b"data"] * 2


def test_grouped_finish_keeps_cancellation_primary_after_staging_error(
    tmp_path, monkeypatch
):
    class Cache:
        pass

    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "cancel-finish"),
        write_buffering=True,
        block_size=8,
        skip_instance_cache=True,
    ) as fs:
        staged = OSError(errno.ENOSPC, "failed spool")
        cancelled = KeyboardInterrupt("cache preflight interrupted")
        calls = _record_calls(monkeypatch, fs._client, "pwritev")

        def fail_staging():
            raise staged

        def interrupt(_cache, _paths, **_kwargs):
            raise cancelled

        with pytest.raises(KeyboardInterrupt) as error:
            with _open_files(fs, ["/first", "/second"], "wb") as files:
                for file in files:
                    file.write(b"data")
                monkeypatch.setattr(files[0], "_stage_buffer", fail_staging)
                cache = Cache()
                fs._register_persistent_cache(cache, interrupt)
        assert error.value is cancelled
        assert error.value.__cause__ is staged
        assert not calls
        assert all(file.closed for file in files)
        assert not fs._client._fds


def test_grouped_native_close_cancellation_overrides_staging_error(
    tmp_path, monkeypatch
):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "native-close-cancel"),
        write_buffering=True,
        block_size=8,
        skip_instance_cache=True,
    ) as fs:
        staged = OSError(errno.ENOSPC, "failed spool")
        cancelled = KeyboardInterrupt("native close interrupted")
        close = fs._client._close_live_tokens

        def fail_staging():
            raise staged

        def close_then_cancel(*args, **kwargs):
            close(*args, **kwargs)
            raise cancelled

        with pytest.raises(KeyboardInterrupt) as error:
            with _open_files(fs, ["/first", "/second"], "wb") as files:
                for file in files:
                    file.write(b"data")
                monkeypatch.setattr(files[0], "_stage_buffer", fail_staging)
                monkeypatch.setattr(fs._client, "_close_live_tokens", close_then_cancel)
        assert error.value is cancelled
        assert error.value.__cause__ is staged
        assert all(file.closed for file in files)
        assert not fs._client._fds
        assert fs.cat_file("/first") == b""
        assert fs.cat_file("/second") == b"data"


def test_grouped_append_uses_vector_path(tmp_path, monkeypatch):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "append"),
        write_buffering=True,
        block_size=4,
        skip_instance_cache=True,
    ) as fs:
        paths = ["/append-a", "/append-b"]
        fs.pipe({path: b"old" for path in paths})
        calls = _record_calls(monkeypatch, fs._client, "appendv")
        with _open_files(fs, paths, "ab") as files:
            for file in files:
                assert file.tell() == 3
                file.write(b"-new")
        assert [fs.cat_file(path) for path in paths] == [b"old-new"] * 2
        assert len(calls) == 1


def test_grouped_write_spills_under_aggregate_limit(tmp_path):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "spill"),
        write_buffering=True,
        block_size=8,
        max_batch_bytes=8,
        skip_instance_cache=True,
    ) as fs:
        paths = ["/spill-a", "/spill-b"]
        with _open_files(fs, paths, "wb") as files:
            files[0].write(b"1234")
            files[1].write(b"5678")
            assert any(file._write_spool._rolled for file in files)
            assert files[0]._buffer_group.in_memory_bytes() < fs.max_batch_bytes


def test_grouped_write_never_buffers_more_than_max_batch_bytes(tmp_path):
    class BoundedBuffer(io.BytesIO):
        def __init__(self, limit):
            super().__init__()
            self.limit = limit

        def write(self, data):
            if self.tell() + len(data) > self.limit:
                raise AssertionError("group buffer exceeded max_batch_bytes")
            return super().write(data)

    limit = 8
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "bounded-write"),
        write_buffering=True,
        block_size=128,
        max_batch_bytes=limit,
        skip_instance_cache=True,
    ) as fs:
        with _open_files(fs, ["/bounded"], "wb") as files:
            files[0].buffer = BoundedBuffer(limit)
            files[0].write(b"x" * (limit * 8))
        assert fs.cat_file("/bounded") == b"x" * (limit * 8)


def test_grouped_write_invalidates_repopulated_listing(tmp_path):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "listing-invalidation"),
        write_buffering=True,
        block_size=8,
        use_listings_cache=True,
        listings_expiry_time=60,
        skip_instance_cache=True,
    ) as fs:
        fs.mkdir("/dir")
        with _open_files(fs, ["/dir/x", "/dir/y"], "wb") as files:
            before = {entry["name"]: entry for entry in fs.ls("/dir", detail=True)}
            assert before["nfs4:///dir/x"]["size"] == 0
            files[0].write(b"payload")
        after = {entry["name"]: entry for entry in fs.ls("/dir", detail=True)}
        assert after["nfs4:///dir/x"]["size"] == len(b"payload")


def test_grouped_write_transport_failure_is_not_replayed(tmp_path, monkeypatch):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "failed-write"),
        write_buffering=True,
        block_size=4,
        skip_instance_cache=True,
    ) as fs:
        paths = ["/failed-a", "/failed-b"]
        attempts = 0

        def fail_once(*args, **kwargs):
            nonlocal attempts
            attempts += 1
            raise ConnectionError("injected ambiguous write failure")

        monkeypatch.setattr(fs._client, "pwritev", fail_once)
        opened = None
        with pytest.raises(ConnectionError, match="injected ambiguous write failure"):
            with _open_files(fs, paths, "wb") as opened:
                for file in opened:
                    file.write(b"data")
        assert attempts == 1
        assert opened is not None and all(file.closed for file in opened)


def test_descriptor_vector_primitives(dummy_fs):
    paths = ["/native-a", "/native-b"]
    fds = dummy_fs._client.open_many(paths, ["wb+", "wb+"])
    try:
        assert dummy_fs._client.pwrite_many(fds, [0, 0], [b"abc", b"xyz"]) == [
            3,
            3,
        ]
        attrs = dummy_fs._client.fstat_many(fds)
        assert [attr["size"] for attr in attrs] == [3, 3]
        data, errors = dummy_fs._client.pread_many(fds, [1, 1], [2, 2])
        assert errors == {}
        assert data == [b"bc", b"yz"]
    finally:
        dummy_fs._client.close_many(fds)


@pytest.mark.parametrize("method", ["fstat_many", "pwrite_many", "append_many"])
def test_descriptor_vector_errors_retain_failing_index(dummy_fs, method):
    fd = dummy_fs._client.open("/indexed-error", "ab+")
    try:
        arguments = {
            "fstat_many": ([fd, -1],),
            "pwrite_many": ([fd, -1], [0, 0], [b"a", b"b"]),
            "append_many": ([fd, -1], [b"a", b"b"]),
        }[method]
        with pytest.raises(OSError) as error:
            getattr(dummy_fs._client, method)(*arguments)
        assert getattr(error.value, "index", None) == 1
    finally:
        try:
            dummy_fs._client.close(fd)
        except OSError:
            pass


def test_blockcache_wrapper_accepts_nfs4fs(tmp_path, monkeypatch):
    remote_root = tempfile.mkdtemp(dir=tmp_path)
    target_options = {
        "backend": "dummy",
        "dummy_root": remote_root,
        "skip_instance_cache": True,
    }
    target = fsspec.filesystem("nfs4", **target_options)
    target.pipe_file("/wrapped", b"wrapped-data")
    target.close()
    cached = fsspec.filesystem(
        "blockcache",
        target_protocol="nfs4",
        target_options=target_options,
        cache_storage=str(tmp_path / "cache"),
        skip_instance_cache=True,
    )
    try:
        pread_calls = _record_calls(monkeypatch, cached.fs._client, "pread")
        range_calls = _record_calls(monkeypatch, cached.fs._client, "read_many")
        with cached.open("/wrapped", "rb", block_size=4) as file:
            assert file.read(4) == b"wrap"
            reads_after_miss = len(pread_calls) + len(range_calls)
            assert reads_after_miss > 0
            file.seek(0)
            assert file.read(4) == b"wrap"
            assert file.cache.blocks
        assert len(pread_calls) + len(range_calls) == reads_after_miss
    finally:
        cached.clear_cache()


def test_persistent_blockcache_open_files_populates_in_one_vector_wave(
    tmp_path, monkeypatch
):
    target = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "open-files-remote"),
        block_size=4,
        skip_instance_cache=True,
    )
    paths = [f"/cached-{index}" for index in range(4)]
    target.pipe({path: bytes([65 + index]) * 8 for index, path in enumerate(paths)})
    cached = fsspec.filesystem(
        "blockcache",
        fs=target,
        cache_storage=str(tmp_path / "open-files-cache"),
        cache_check=0,
        expiry_time=0,
        skip_instance_cache=True,
    )
    opens = _record_calls(monkeypatch, target._client, "open_many")
    reads = _record_calls(monkeypatch, target._client, "preadv")
    closes = _record_calls(monkeypatch, target._client, "close_many")
    try:
        with _open_files(cached, paths, "rb") as files:
            assert [file.read(2) for file in files] == [
                bytes([65 + index]) * 2 for index in range(4)
            ]
            assert all(type(file.cache).__name__ == "_Nfs4MMapCache" for file in files)

        assert [len(call[0][0]) for call in opens] == [len(paths)]
        assert [len(call[0][0]) for call in reads] == [len(paths)]
        assert [len(call[0][0]) for call in closes] == [len(paths)]
        writable = cached._metadata.cached_files[-1]
        assert set(writable) == set(paths)
        assert all(writable[path]["blocks"] == {0} for path in paths)
        assert all(
            (tmp_path / "open-files-cache" / writable[path]["fn"]).exists()
            for path in paths
        )
    finally:
        cached.clear_cache()
        target.close()


def test_persistent_blockcache_open_files_complete_hits_stay_local(
    tmp_path, monkeypatch
):
    target = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "complete-remote"),
        block_size=4,
        skip_instance_cache=True,
    )
    paths = [f"/complete-{index}" for index in range(3)]
    expected = {path: bytes([97 + index]) * 4 for index, path in enumerate(paths)}
    target.pipe(expected)
    cached = fsspec.filesystem(
        "blockcache",
        fs=target,
        cache_storage=str(tmp_path / "complete-cache"),
        cache_check=0,
        expiry_time=0,
        skip_instance_cache=True,
    )
    try:
        with _open_files(cached, paths, "rb") as files:
            assert [file.read() for file in files] == [expected[path] for path in paths]

        opens = _record_calls(monkeypatch, target._client, "open_many")
        reads = _record_calls(monkeypatch, target._client, "preadv")
        with _open_files(cached, paths, "rb") as files:
            assert [file.read() for file in files] == [expected[path] for path in paths]
        assert opens == []
        assert reads == []
    finally:
        cached.clear_cache()
        target.close()


def test_persistent_blockcache_open_files_batch_validates_new_generations(
    tmp_path, monkeypatch
):
    target = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "validation-remote"),
        block_size=4,
        skip_instance_cache=True,
    )
    paths = [f"/validated-{index}" for index in range(3)]
    original = {path: bytes([65 + index]) * 8 for index, path in enumerate(paths)}
    replacement = {path: bytes([97 + index]) * 8 for index, path in enumerate(paths)}
    target.pipe(original)
    cached = fsspec.filesystem(
        "blockcache",
        fs=target,
        cache_storage=str(tmp_path / "validation-cache"),
        cache_check=0,
        check_files=True,
        expiry_time=0,
        skip_instance_cache=True,
    )
    try:
        with _open_files(cached, paths, "rb") as files:
            assert [file.read(2) for file in files] == [
                original[path][:2] for path in paths
            ]
        target.pipe(replacement)

        stats = _record_calls(monkeypatch, target._client, "stat_many")
        reads = _record_calls(monkeypatch, target._client, "preadv")
        with _open_files(cached, paths, "rb") as files:
            assert [file.read(2) for file in files] == [
                replacement[path][:2] for path in paths
            ]

        assert [len(call[0][0]) for call in stats] == [len(paths)]
        assert [len(call[0][0]) for call in reads] == [len(paths)]
    finally:
        cached.clear_cache()
        target.close()


def test_persistent_blockcache_open_files_writes_still_delegate(tmp_path):
    target = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "writes-remote"),
        skip_instance_cache=True,
    )
    cached = fsspec.filesystem(
        "blockcache",
        fs=target,
        cache_storage=str(tmp_path / "writes-cache"),
        skip_instance_cache=True,
    )
    paths = ["/write-a", "/write-b"]
    try:
        with _open_files(cached, paths, "wb") as files:
            files[0].write(b"alpha")
            files[1].write(b"beta")
        assert target.cat(paths) == {"/write-a": b"alpha", "/write-b": b"beta"}
    finally:
        cached.clear_cache()
        target.close()


def test_blockcache_open_files_patch_preserves_non_nfs_delegation(
    tmp_path, monkeypatch
):
    target = fsspec.filesystem("memory", skip_instance_cache=True)
    cached = fsspec.filesystem(
        "blockcache",
        fs=target,
        cache_storage=str(tmp_path / "other-target-cache"),
        skip_instance_cache=True,
    )
    opened = [object(), object()]
    committed = []
    monkeypatch.setattr(target, "open_many", lambda open_files: opened, raising=False)
    monkeypatch.setattr(
        target,
        "commit_many",
        lambda files: committed.append(files),
        raising=False,
    )

    assert cached.open_many(["first", "second"]) is opened
    cached.commit_many(opened)
    assert committed == [opened]


def test_per_open_blockcache_whole_read_populates_cache(tmp_path):
    root = tmp_path / "per-open-blockcache"
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(root),
        skip_instance_cache=True,
    ) as fs:
        fs.pipe_file("/cached", b"abcdefgh")
        with fs.open("/cached", "rb", block_size=4, cache_type="blockcache") as file:
            assert file.read() == b"abcdefgh"
            # Older supported fsspec releases also retain an empty boundary
            # block, but a whole read must populate at least the real blocks.
            assert file.cache.cache_info().currsize >= 2
            (root / "cached").write_bytes(b"WXYZ1234")
            file.seek(0)
            assert file.read() == b"abcdefgh"


def test_per_open_blockcache_clamps_read_beyond_eof(dummy_fs):
    dummy_fs.pipe_file("/short", b"x")
    with dummy_fs.open("/short", "rb", block_size=8, cache_type="blockcache") as file:
        assert file.read(16) == b"x"
        assert file.tell() == 1


def test_persistent_blockcache_does_not_mark_sparse_tail_complete(tmp_path):
    remote_root = tempfile.mkdtemp(dir=tmp_path)
    target = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=remote_root,
        skip_instance_cache=True,
    )
    target.pipe_file("/cached", b"abcdefgh")
    cached = fsspec.filesystem(
        "blockcache",
        fs=target,
        cache_storage=str(tmp_path / "persistent-tail"),
        cache_check=0,
        expiry_time=0,
        skip_instance_cache=True,
    )
    try:
        with cached.open("/cached", "rb", block_size=4) as file:
            file.seek(4)
            assert file.read(4) == b"efgh"
        with cached.open("/cached", "rb", block_size=4) as file:
            assert file.read() == b"abcdefgh"
    finally:
        cached.clear_cache()
        target.close()


def test_persistent_blockcache_reuses_established_block_size_like_local(tmp_path):
    target = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "block-size-remote"),
        skip_instance_cache=True,
    )
    cached = fsspec.filesystem(
        "blockcache",
        fs=target,
        cache_storage=str(tmp_path / "block-size-cache"),
        cache_check=0,
        check_files=True,
        expiry_time=0,
        skip_instance_cache=True,
    )
    try:
        with cached.open("/cached", "wb") as file:
            file.write(b"abcdefgh")
        with cached.open("/cached", "rb", block_size=1) as file:
            assert file.read(0) == b""
        # LocalFileSystem's blockcache keeps using the generation's
        # established block size when a later open requests another value.
        with cached.open("/cached", "rb", block_size=2) as file:
            assert file.read() == b"abcdefgh"
    finally:
        cached.clear_cache()
        target.close()


def test_complete_persistent_generation_reopens_like_local(tmp_path):
    target = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "complete-reopen-remote"),
        skip_instance_cache=True,
    )
    target.pipe_file("/cached", b"abcdefgh")
    cached = fsspec.filesystem(
        "blockcache",
        fs=target,
        cache_storage=str(tmp_path / "complete-reopen-cache"),
        cache_check=0,
        check_files=True,
        expiry_time=0,
        skip_instance_cache=True,
    )
    try:
        with cached.open("/cached", "rb", block_size=8) as file:
            assert file.read(1) == b"a"
        assert cached._metadata.cached_files[-1]["/cached"]["blocks"] is True

        # A complete hit is an ordinary local BufferedReader, which has no
        # fsspec ``size`` attribute and needs no compatibility conversion.
        with cached.open("/cached", "rb", block_size=1) as file:
            assert file.read(0) == b""
            assert file.read() == b"abcdefgh"
    finally:
        cached.clear_cache()
        target.close()


def test_open_persistent_cache_handle_survives_unlink_like_local(tmp_path):
    target = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "unlinked-remote"),
        skip_instance_cache=True,
    )
    target.pipe_file("/cached", b"abcdefgh")
    cached = fsspec.filesystem(
        "blockcache",
        fs=target,
        cache_storage=str(tmp_path / "unlinked-cache"),
        cache_check=0,
        check_files=True,
        expiry_time=0,
        skip_instance_cache=True,
    )
    file = cached.open("/cached", "rb", block_size=4)
    try:
        # Persistent scalar caching is the narrow case where eager OPEN is
        # required to preserve LocalFileSystem's descriptor lifetime. Direct
        # nfs4fs reads remain lazy and open_many() uses its vector operation.
        assert file._raw._fd is not None
        cached.rm("/cached")
        assert file.read() == b"abcdefgh"
    finally:
        file.close()
        cached.clear_cache()
        target.close()


def test_persistent_cache_eviction_discards_partial_generation(tmp_path):
    target = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "eviction-remote"),
        skip_instance_cache=True,
    )
    target.pipe_file("/cached", b"abcdefgh")
    cached = fsspec.filesystem(
        "blockcache",
        fs=target,
        cache_storage=str(tmp_path / "eviction-cache"),
        cache_check=0,
        check_files=True,
        expiry_time=0,
        skip_instance_cache=True,
    )
    try:
        with cached.open("/cached", "rb", block_size=1) as file:
            assert file.read(1) == b"a"
        cached.pop_from_cache("/cached")

        with cached.open("/cached", "rb", block_size=4) as file:
            assert file.read() == b"abcdefgh"
    finally:
        cached.clear_cache()
        target.close()


def test_persistent_open_files_reuses_scalar_generation_block_size(tmp_path):
    target = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "group-block-size-remote"),
        block_size=8,
        skip_instance_cache=True,
    )
    target.pipe_file("/cached", b"abcdefgh")
    cached = fsspec.filesystem(
        "blockcache",
        fs=target,
        cache_storage=str(tmp_path / "group-block-size-cache"),
        cache_check=0,
        check_files=True,
        expiry_time=0,
        skip_instance_cache=True,
    )
    try:
        with cached.open("/cached", "rb", block_size=1) as file:
            assert file.read(0) == b""
            established_block_size = file.blocksize

        with _open_files(cached, ["/cached"], "rb") as files:
            assert files[0].blocksize == established_block_size
            assert files[0].read() == b"abcdefgh"
    finally:
        cached.clear_cache()
        target.close()


def test_persistent_open_files_does_not_complete_sibling_from_short_speculation(
    tmp_path,
):
    target = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "short-speculation-remote"),
        block_size=8,
        skip_instance_cache=True,
    )
    expected = b"\0" * 16 + b"\1"
    target.pipe_file("/primer", b"abcdefgh")
    cached = fsspec.filesystem(
        "blockcache",
        fs=target,
        cache_storage=str(tmp_path / "short-speculation-cache"),
        cache_check=0,
        check_files=True,
        expiry_time=0,
        skip_instance_cache=True,
    )
    with cached.open("/cached", "wb") as file:
        assert file.write(expected) == len(expected)
    live = cached.open("/primer", "rb", block_size=1)
    try:
        with _open_files(cached, ["/primer", "/cached"], "rb") as files:
            for file in files:
                file.seek(7)
            assert [file.read(2) for file in files] == [b"h", b"\0\0"]

        with cached.open("/cached", "rb", block_size=16) as file:
            assert file.read(0) == b""
        with cached.open("/cached", "rb", block_size=1) as file:
            assert file.read() == expected
    finally:
        live.close()
        cached.clear_cache()
        target.close()


def test_persistent_open_files_rejects_short_speculative_cache_fill(tmp_path):
    target = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "short-fill-remote"),
        block_size=8,
        skip_instance_cache=True,
    )
    target.makedirs("/d0")
    target.pipe({"/a": b"abcdefgh", "/d0/a": b"0123456789"})
    cached = fsspec.filesystem(
        "blockcache",
        fs=target,
        cache_storage=str(tmp_path / "short-fill-cache"),
        cache_check=0,
        check_files=True,
        expiry_time=0,
        skip_instance_cache=True,
    )
    with cached.open("/d0/b", "wb") as file:
        assert file.write(b"\0") == 1
    live = cached.open("/a", "rb", block_size=1)
    try:
        with _open_files(cached, ["/d0/b", "/a", "/d0/a"], "rb") as files:
            assert [file.read(1) for file in files] == [b"\0", b"a", b"0"]
    finally:
        live.close()
        cached.clear_cache()
        target.close()


def test_persistent_cache_copy_then_partial_read_does_not_reuse_sparse_hole(tmp_path):
    target = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "copy-partial-remote"),
        block_size=8,
        skip_instance_cache=True,
    )
    target.makedirs("/d0")
    target.pipe({"/a": b"abcdefgh", "/d0/a": b"0123456789"})
    cached = fsspec.filesystem(
        "blockcache",
        fs=target,
        cache_storage=str(tmp_path / "copy-partial-cache"),
        cache_check=0,
        check_files=True,
        expiry_time=0,
        skip_instance_cache=True,
    )
    try:
        with cached.open("/d0/a", "rb", block_size=1) as file:
            assert file.read(0) == b""
        cached.cp_file("/a", "/d0/a")
        with cached.open("/d0/a", "rb", block_size=1) as file:
            assert file.read(1) == b"a"
        with cached.open("/d0/a", "rb", block_size=2) as file:
            assert file.read() == b"abcdefgh"
    finally:
        cached.clear_cache()
        target.close()


def test_reconstructed_cache_reopens_overwritten_zero_length_generation(tmp_path):
    target = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "zero-generation-remote"),
        block_size=8,
        skip_instance_cache=True,
    )
    target.makedirs("/d0/sub")
    target.makedirs("/d1")
    target.pipe({"/a": b"abcdefgh", "/d0/a": b"0123456789"})
    storage = str(tmp_path / "zero-generation-cache")
    wrappers = []

    def reconstruct():
        wrapper = fsspec.filesystem(
            "blockcache",
            fs=target,
            cache_storage=storage,
            cache_check=0,
            check_files=True,
            expiry_time=0,
            skip_instance_cache=True,
        )
        wrappers.append(wrapper)
        return wrapper

    cached = reconstruct()
    try:
        cached.rm("/a")
        cached = reconstruct()
        with pytest.raises(OSError):
            cached.open("/d0", "rb", block_size=1)
        with cached.open("/a", "wb") as file:
            assert file.write(b"") == 0
        for _ in range(12):
            cached = reconstruct()
        with cached.open("/b", "wb") as file:
            assert file.write(b"") == 0
        with _open_files(cached, ["/a", "/b"], "rb") as files:
            assert [file.read(0) for file in files] == [b"", b""]
        with cached.open("/a", "rb", block_size=1) as file:
            assert file.read(0) == b""
        with pytest.raises(ValueError, match="recursive=True"):
            cached.rm("/d0", recursive=False)
        cached = reconstruct()
        with cached.open("/b", "wb") as file:
            assert file.write(b"\0") == 1
        with cached.open("/b", "rb", block_size=1) as file:
            assert file.read(0) == b""
            assert file.read() == b"\0"
    finally:
        cached.clear_cache()
        target.close()


def test_zero_length_cached_read_does_not_cache_mmap_sentinel(tmp_path):
    target = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "zero-read-remote"),
        block_size=8,
        skip_instance_cache=True,
    )
    target.pipe_file("/a", b"abcdefgh")
    cached = fsspec.filesystem(
        "blockcache",
        fs=target,
        cache_storage=str(tmp_path / "zero-read-cache"),
        cache_check=0,
        check_files=True,
        expiry_time=0,
        skip_instance_cache=True,
    )
    try:
        target.pipe_file("/a", b"")
        with cached.open("/a", "rb", block_size=1) as file:
            assert file.read(0) == b""
        with cached.open("/a", "wb") as file:
            assert file.write(b"\0") == 1
        with cached.open("/a", "rb", block_size=1) as file:
            assert file.read(0) == b""
        with cached.open("/a", "rb", block_size=1) as file:
            assert file.read(1) == b"\0"
    finally:
        cached.clear_cache()
        target.close()


def test_persistent_open_files_batches_by_required_block_size(tmp_path, monkeypatch):
    target = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "block-cohort-remote"),
        block_size=8,
        skip_instance_cache=True,
    )
    paths = [f"/cached-{index}" for index in range(4)]
    target.pipe({path: b"abcdefgh" for path in paths})
    cached = fsspec.filesystem(
        "blockcache",
        fs=target,
        cache_storage=str(tmp_path / "block-cohort-cache"),
        cache_check=0,
        check_files=True,
        expiry_time=0,
        skip_instance_cache=True,
    )
    try:
        established = []
        for index, path in enumerate(paths):
            with cached.open(path, "rb", block_size=1 + index // 2) as file:
                assert file.read(0) == b""
                established.append(file.blocksize)

        calls = _record_calls(monkeypatch, target, "open_many")
        with _open_files(cached, paths, "rb") as files:
            assert [file.read(1) for file in files] == [b"a"] * len(paths)

        expected = {}
        for block_size in established:
            expected[block_size] = expected.get(block_size, 0) + 1
        assert [(len(args[0]), kwargs["block_size"]) for args, kwargs in calls] == [
            (count, block_size) for block_size, count in expected.items()
        ]
    finally:
        cached.clear_cache()
        target.close()


@pytest.mark.parametrize(
    "replacement",
    [b"WXYZ1234", b"WXYZ01234567", b"xy"],
    ids=["same-size", "growth", "shrink"],
)
def test_persistent_blockcache_check_files_starts_a_new_generation(
    tmp_path, replacement
):
    remote_root = tempfile.mkdtemp(dir=tmp_path)
    target = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=remote_root,
        skip_instance_cache=True,
    )
    target.pipe_file("/cached", b"abcdefgh")
    cached = fsspec.filesystem(
        "blockcache",
        fs=target,
        cache_storage=str(tmp_path / "persistent-generation"),
        cache_check=0,
        check_files=True,
        expiry_time=0,
        skip_instance_cache=True,
    )
    try:
        with cached.open("/cached", "rb", block_size=4) as file:
            assert file.read(2) == b"ab"
        target.pipe_file("/cached", replacement)
        with cached.open("/cached", "rb", block_size=4) as file:
            assert file.read() == replacement
    finally:
        cached.clear_cache()
        target.close()


def test_persistent_blockcache_expiry_starts_a_new_generation(tmp_path):
    remote_root = tempfile.mkdtemp(dir=tmp_path)
    target = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=remote_root,
        skip_instance_cache=True,
    )
    target.pipe_file("/cached", b"abcdefgh")
    cached = fsspec.filesystem(
        "blockcache",
        fs=target,
        cache_storage=str(tmp_path / "persistent-expiry"),
        cache_check=0,
        expiry_time=1,
        skip_instance_cache=True,
    )
    try:
        with cached.open("/cached", "rb", block_size=4) as file:
            assert file.read(2) == b"ab"
        target.pipe_file("/cached", b"WXYZ1234")
        cached._metadata.cached_files[-1]["/cached"]["time"] = 0
        with cached.open("/cached", "rb", block_size=4) as file:
            assert file.read() == b"WXYZ1234"
    finally:
        cached.clear_cache()
        target.close()


def test_whole_read_honors_eager_all_cache(tmp_path):
    root = tmp_path / "all-cache"
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(root),
        cache_type="all",
        skip_instance_cache=True,
    ) as fs:
        fs.pipe_file("/cached", b"original")
        with fs.open("/cached", "rb") as file:
            (root / "cached").write_bytes(b"changed!")
            assert file.read() == b"original"


def test_open_files_vectorizes_eager_all_cache(tmp_path, monkeypatch):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "all-group"),
        cache_type="all",
        block_size=8,
        skip_instance_cache=True,
    ) as fs:
        paths = [f"/all-{index}" for index in range(4)]
        fs.pipe({path: bytes([65 + index]) * 4 for index, path in enumerate(paths)})
        scalar_reads = _record_calls(monkeypatch, fs._client, "pread")
        vector_reads = _record_calls(monkeypatch, fs._client, "preadv")
        with _open_files(fs, paths, "rb") as files:
            assert [file.read(1) for file in files] == [b"A", b"B", b"C", b"D"]
        assert scalar_reads == []
        assert len(vector_reads) == 1


@pytest.mark.parametrize("fs_fixture", ["nfs_fs"])
def test_persistent_blockcache_refreshes_network_generation(
    request, fs_fixture, tmp_path
):
    fs = request.getfixturevalue(fs_fixture)
    path = "/persistent-blockcache-generation"
    fs.pipe_file(path, b"abcdefgh")
    cached = fsspec.filesystem(
        "blockcache",
        fs=fs,
        cache_storage=str(tmp_path / fs_fixture),
        cache_check=0,
        check_files=True,
        expiry_time=0,
        skip_instance_cache=True,
    )
    try:
        with cached.open(path, "rb", block_size=4) as file:
            assert file.read(2) == b"ab"
        fs.pipe_file(path, b"WXYZ1234")
        with cached.open(path, "rb", block_size=4) as file:
            assert file.read() == b"WXYZ1234"
    finally:
        cached.clear_cache()


@pytest.mark.parametrize("fs_fixture", ["nfs_fs"])
def test_file_buffering_smoke_on_network_backends(
    request, fs_fixture, tmp_path, monkeypatch
):
    fs = request.getfixturevalue(fs_fixture)
    fs.mkdir("/buffer-smoke", create_parents=True)
    read_paths = [f"/buffer-smoke/read-{index}" for index in range(4)]
    fs.pipe({path: bytes([65 + index]) * 16 for index, path in enumerate(read_paths)})

    expected = read_waves_for(fs, len(read_paths))
    reads = _record_calls(monkeypatch, fs._client, "preadv")
    with _open_files(fs, read_paths, "rb") as files:
        fs._client.compound_stats()
        assert [file.read(4) for file in files] == [
            bytes([65 + index]) * 4 for index in range(4)
        ]
        read_compounds = fs._client.compound_stats()[0]
        assert read_compounds == expected
        assert [len(args[0]) for args, _ in reads] == [len(read_paths)]

    persistent = fsspec.filesystem(
        "blockcache",
        fs=fs,
        cache_storage=str(tmp_path / f"persistent-{fs_fixture}"),
        cache_check=0,
        expiry_time=0,
        skip_instance_cache=True,
    )
    try:
        with _open_files(persistent, read_paths, "rb") as files:
            fs._client.compound_stats()
            assert [file.read(4) for file in files] == [
                bytes([65 + index]) * 4 for index in range(4)
            ]
            persistent_read_compounds = fs._client.compound_stats()[0]
            assert persistent_read_compounds == expected

        fs.pipe_file(read_paths[0], b"same-client-replacement")
        with persistent.open(read_paths[0], "rb") as file:
            assert file.read() == b"same-client-replacement"

        persistent.rm(read_paths[1])
        with pytest.raises(FileNotFoundError):
            persistent.open(read_paths[1], "rb").read()
    finally:
        persistent.clear_cache()

    old_write_buffering = fs.write_buffering
    old_block_size = fs.block_size
    fs.write_buffering = True
    fs.block_size = 4
    try:
        write_paths = [f"/buffer-smoke/write-{index}" for index in range(4)]
        with _open_files(fs, write_paths, "wb") as files:
            for index, file in enumerate(files):
                file.write(bytes([97 + index]) * 9)
        assert fs.cat(write_paths) == {
            path: bytes([97 + index]) * 9 for index, path in enumerate(write_paths)
        }
    finally:
        fs.write_buffering = old_write_buffering
        fs.block_size = old_block_size


@pytest.mark.parametrize("transport", [False, True])
@pytest.mark.parametrize("deferred", [False, True])
def test_close_many_retires_successful_suffix_and_retries_only_failed_owner(
    dummy_fs, monkeypatch, transport, deferred
):
    paths = ["/close-independent-a", "/close-independent-b", "/close-independent-c"]
    dummy_fs.pipe({path: b"data" for path in paths})
    pool = dummy_fs._client
    tokens = pool.open_many(paths, ["rb"] * len(paths))
    tokens_by_native = {pool._resolve(token)[1]: token for token in tokens}
    owner = pool._resolve(tokens[0])[0]
    native = pool._clients[owner]
    original = native.close_many
    calls = []

    def fail_once(fds, **kwargs):
        calls.append(list(fds))
        if len(calls) == 1:
            original(fds[1:])
            error = (
                ConnectionError("independent close failure")
                if transport
                else PermissionError(errno.EACCES, "independent close failure")
            )
            error.index = 0
            error._closed_indices = [1, 2]
            raise error
        return original(fds, **kwargs)

    monkeypatch.setattr(native, "close_many", fail_once)
    if deferred:
        pool._auto_reconnect = False
        pool.defer_close_many(tokens)
        pool._retry_deferred_closes()
    else:
        with pytest.raises(OSError, match="independent close failure"):
            pool.close_many(tokens)
    failed_token = tokens_by_native[calls[0][0]]
    assert set(pool._fds) == {failed_token}
    assert pool._deferred_close == {failed_token}
    pool._retry_deferred_closes()
    pool._retry_deferred_closes()
    assert calls[1:] == [[calls[0][0]]]
    assert not pool._fds
    assert not pool._deferred_close


def test_close_many_never_infers_retirement_from_an_error_index(dummy_fs, monkeypatch):
    paths = ["/close-no-prefix-a", "/close-no-prefix-b"]
    dummy_fs.pipe({path: b"data" for path in paths})
    pool = dummy_fs._client
    tokens = pool.open_many(paths, ["rb"] * 2)
    native = pool._clients[pool._resolve(tokens[0])[0]]

    def reject(fds, **kwargs):
        error = PermissionError(errno.EACCES, "no close was submitted")
        error.index = 1
        raise error

    with monkeypatch.context() as patch:
        patch.setattr(native, "close_many", reject)
        with pytest.raises(PermissionError):
            pool.close_many(tokens)
        assert set(pool._fds) == set(tokens)
        pool._retry_deferred_closes()
        assert set(pool._fds) == set(tokens)
    pool._retry_deferred_closes()
    assert not pool._fds


def test_group_close_finishes_successful_suffix_after_independent_failure(
    dummy_fs, monkeypatch
):
    paths = ["/group-independent-a", "/group-independent-b", "/group-independent-c"]
    dummy_fs.pipe({path: b"data" for path in paths})
    opened = _open_files(dummy_fs, paths, "rb").__enter__()
    pool = dummy_fs._client
    tokens = [file._fd for file in opened]
    native = pool._clients[pool._resolve(tokens[0])[0]]
    original = native.close_many
    attempts = 0

    def fail_once(fds, **kwargs):
        nonlocal attempts
        attempts += 1
        if attempts == 1:
            original(fds[1:])
            error = PermissionError(errno.EACCES, "group close failure")
            error.index = 0
            error._closed_indices = [1, 2]
            raise error
        return original(fds, **kwargs)

    monkeypatch.setattr(native, "close_many", fail_once)
    opened[0].close()
    opened[1].close()
    with pytest.raises(PermissionError):
        opened[2].close()
    assert opened[0]._fd is not None
    assert all(file.closed for file in opened[1:])
    assert all(file._fd is None for file in opened[1:])
    opened[0].close()
    assert all(file.closed for file in opened)
    assert not pool._fds


@pytest.mark.parametrize("indices", [None, [], [-1], [2], [True], "0"])
def test_close_many_rejects_invalid_completion_metadata(dummy_fs, monkeypatch, indices):
    paths = ["/close-invalid-meta-a", "/close-invalid-meta-b"]
    dummy_fs.pipe({path: b"data" for path in paths})
    pool = dummy_fs._client
    tokens = pool.open_many(paths, ["rb"] * 2)
    native = pool._clients[pool._resolve(tokens[0])[0]]

    def reject(fds, **kwargs):
        error = PermissionError(errno.EACCES, "no completion")
        error.index = 1
        error._closed_indices = indices
        raise error

    with monkeypatch.context() as patch:
        patch.setattr(native, "close_many", reject)
        with pytest.raises(PermissionError):
            pool.close_many(tokens)
        assert set(pool._fds) == set(tokens)
    pool._retry_deferred_closes()
    assert not pool._fds


def test_scalar_close_finishes_after_session_retirement(dummy_fs, monkeypatch):
    dummy_fs.pipe_file("/close-retired", b"data")
    file = dummy_fs.open("/close-retired", "rb")
    pool = dummy_fs._client
    token = file._fd
    snapshot = pool._tokens_by_owner

    def retire_after_snapshot(tokens):
        owners = snapshot(tokens)
        if owners and token in tokens:
            pool._reconnect_client(next(iter(owners)))
        return owners

    monkeypatch.setattr(pool, "_tokens_by_owner", retire_after_snapshot)
    file.close()
    assert file.closed
    assert file._fd is None
    assert not pool.descriptor_valid(token)


def test_scalar_close_retry_reconciles_consumed_native_ownership(dummy_fs, monkeypatch):
    dummy_fs.pipe_file("/close-consumed", b"data")
    pool = dummy_fs._client
    token = pool.open("/close-consumed", "rb")
    _, fd, native = pool._resolve(token)
    original = native.close
    reconciled = []

    def consumed_close(native_fd):
        original(native_fd)
        raise OSError(errno.EIO, "consumed close ownership")

    def reconcile(fds, *, _deferred=False):
        assert _deferred and fds == [fd]
        reconciled.append(fd)

    monkeypatch.setattr(native, "close", consumed_close)
    monkeypatch.setattr(native, "close_many", reconcile)
    with pytest.raises(OSError, match="consumed close ownership"):
        pool.close(token)
    assert pool.descriptor_valid(token)
    pool.close(token)
    assert reconciled == [fd]
    assert not pool.descriptor_valid(token)
    assert not pool._deferred_close


def test_deferred_cleanup_preserves_legacy_native_close_signature(
    dummy_fs, monkeypatch
):
    dummy_fs.pipe_file("/close-legacy", b"data")
    pool = dummy_fs._client
    token = pool.open("/close-legacy", "rb")
    _, fd, native = pool._resolve(token)
    original = native.close_many
    calls = []

    def legacy_close_many(fds):
        calls.append(list(fds))
        return original(fds)

    monkeypatch.setattr(pool, "_native_has_deferred_close", False)
    monkeypatch.setattr(native, "close_many", legacy_close_many)
    pool.defer_close_many([token])
    pool._retry_deferred_closes()
    assert calls == [[fd]]
    assert not pool.descriptor_valid(token)
    assert not pool._deferred_close


@pytest.mark.parametrize(
    "batch_size,max_batch_bytes,block_size", [(1, 256, 1), (128, 4, 1), (128, 5, 3)]
)
def test_grouped_writes_only_read_payloads_for_admitted_wave(
    tmp_path, monkeypatch, batch_size, max_batch_bytes, block_size
):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "admitted-writes"),
        write_buffering=True,
        block_size=block_size,
        batch_size=batch_size,
        max_batch_bytes=max_batch_bytes,
        skip_instance_cache=True,
    ) as fs:
        paths = [f"/file-{index}" for index in range(128)]
        payload_reads = []
        calls = _record_calls(monkeypatch, fs._client, "pwritev")
        with _open_files(fs, paths, "wb") as files:
            for index, file in enumerate(files):
                file.write(bytes([index]) * block_size)
                # Preserve real spooled-file seek/rollover behavior; count only
                # payload reads, including reads discarded before native dispatch.
                original = file._write_spool.read

                def read(size=-1, original=original):
                    payload_reads.append(size)
                    return original(size)

                monkeypatch.setattr(file._write_spool, "read", read)
        assert [fs.cat_file(path) for path in paths] == [
            bytes([index]) * block_size for index in range(128)
        ]
        width = min(batch_size, max_batch_bytes // block_size)
        assert len(calls) == (len(paths) + width - 1) // width
        assert all(len(args[0]) <= batch_size for args, _ in calls)
        assert all(sum(map(len, args[2])) <= max_batch_bytes for args, _ in calls)
        assert len(payload_reads) == len(paths)


@pytest.mark.parametrize(
    "cache_type,mode,write_buffering",
    [
        ("none", "rb", False),
        ("readahead", "rb", False),
        ("blockcache", "rb", False),
        ("none", "wb", False),
        ("none", "wb", True),
    ],
)
@pytest.mark.parametrize("operation", ["seek", "tell", "flush"])
def test_closed_ordinary_file_rejects_position_and_flush(
    dummy_fs, cache_type, mode, write_buffering, operation
):
    dummy_fs.pipe_file("/closed", b"keep")
    dummy_fs.write_buffering = write_buffering
    file = dummy_fs.open("/closed", mode, cache_type=cache_type)
    if "w" in mode:
        file.write(b"retained")
    file.close()
    assert file.closed
    with pytest.raises(ValueError, match="closed"):
        (
            getattr(file, operation)(0)
            if operation == "seek"
            else getattr(file, operation)()
        )
    if "w" in mode:
        assert dummy_fs.cat_file("/closed") == b"retained"
    assert not dummy_fs._client._fds


@pytest.mark.parametrize("blocks", [2, 11])
@pytest.mark.parametrize(
    "delimiter", [memoryview(b"WXYZ").cast("I"), memoryview(b"W-X-Y-Z-")[::2]]
)
def test_readuntil_uses_delimiter_bytes_for_memoryviews(dummy_fs, blocks, delimiter):
    dummy_fs.pipe_file("/delimiter", b"abcWXYZtail")
    with dummy_fs.open("/delimiter", "rb", cache_type="none") as file:
        assert file.readuntil(delimiter, blocks=blocks) == b"abcWXYZ"
        assert file.tell() == 7
        assert file.read() == b"tail"


def test_uncached_size_reopens_read_only_file_retired_before_fstat(
    dummy_fs, monkeypatch
):
    dummy_fs.pipe_file("/sized", b"abcde")
    with dummy_fs.open("/sized", "rb", cache_type="none") as file:
        assert file.read(1) == b"a"
        pool = dummy_fs._client
        fstat = pool.fstat
        generation = pool.generation
        retired = file._raw._fd

        def retire_then_fstat(token):
            if token == retired:
                pool.reconnect_descriptor(token)
            return fstat(token)

        monkeypatch.setattr(pool, "fstat", retire_then_fstat)
        assert file.read() == b"bcde"
        assert pool.generation == generation + 1


def test_sparse_fetch_reopens_after_retirement_before_dispatch(dummy_fs, monkeypatch):
    dummy_fs.pipe_file("/sparse", b"abcdefghi")
    with dummy_fs.open("/sparse", "rb", block_size=3) as file:
        file._raw._ensure_open()
        pool = dummy_fs._client
        generation = pool.generation
        preadv = pool.preadv

        def retire_then_read(tokens, offsets, lengths):
            pool.reconnect_descriptor(tokens[0])
            return preadv(tokens, offsets, lengths)

        monkeypatch.setattr(pool, "preadv", retire_then_read)
        assert list(file._fetch_ranges([(0, 3), (6, 9)])) == [b"abc", b"ghi"]
        assert pool.generation == generation + 1


def test_lazy_reader_without_identity_cannot_reopen_replacement(dummy_fs, monkeypatch):
    from vfsi_fsspec import VfsiFile

    dummy_fs.pipe_file("/input", b"abcd")
    pool = dummy_fs._client
    fstat = pool.fstat

    def stat_without_identity(token):
        attrs = dict(fstat(token))
        attrs.pop("fs_id", None)
        return attrs

    monkeypatch.setattr(pool, "fstat", stat_without_identity)
    with VfsiFile(dummy_fs, "/input", "rb", cache_type="none") as reader:
        assert reader.read(2) == b"ab"
        dummy_fs.mv("/input", "/original")
        dummy_fs.pipe_file("/input", b"WXYZ")
        pool.reconnect_descriptor(reader._raw._fd)
        with pytest.raises(OSError) as error:
            reader.read(2)
        assert error.value.errno == errno.ESTALE
        assert reader.tell() == 2
    assert not pool._fds


@pytest.mark.parametrize("native_prefix", [0, 1])
def test_scalar_flush_reports_prefix_across_short_writes(
    dummy_fs, monkeypatch, native_prefix
):
    pool = dummy_fs._client
    write = pool.pwrite
    failure = OSError(errno.ENOSPC, "injected buffered write failure")
    failure.failure_state = "completion_unknown" if native_prefix else "not_attempted"
    if native_prefix:
        failure.bytes_written = native_prefix
    calls = []

    def short_then_fail(fd, data, offset):
        calls.append(offset)
        if offset == 0:
            return write(fd, data[:2], offset)
        if native_prefix:
            assert write(fd, data[:native_prefix], offset) == native_prefix
        raise failure

    with dummy_fs.open("/partial", "wb", write_buffering=True, block_size=8) as f:
        f.write(b"short")
        with monkeypatch.context() as patch:
            patch.setattr(pool, "pwrite", short_then_fail)
            with pytest.raises(OSError, match="injected") as caught:
                f.flush()
            assert caught.value is failure
            assert caught.value.bytes_written == 2 + native_prefix
            assert caught.value.failure_state == (
                "completion_unknown" if native_prefix else "failed"
            )
            with pytest.raises(OSError, match="unusable"):
                f.close()
    assert calls == [0, 2]
    assert dummy_fs.cat_file("/partial") == b"short"[: 2 + native_prefix]


@pytest.mark.parametrize("grouped", [False, True])
def test_binary_context_preserves_body_error_on_close_failure(
    dummy_fs, monkeypatch, grouped
):
    dummy_fs.pipe_file("/data", b"payload")
    pool = dummy_fs._client
    primary = RuntimeError("context body failed")
    cleanup = OSError(errno.EIO, "close failed")

    def fail_close(*args, **kwargs):
        raise cleanup

    f = (
        _open_files(dummy_fs, ["/data"], "rb").__enter__()[0]
        if grouped
        else dummy_fs.open("/data", "rb")
    )
    fd = f._fd
    with monkeypatch.context() as patch:
        patch.setattr(pool, "close_many" if grouped else "close", fail_close)
        with pytest.raises(RuntimeError, match="context body failed") as caught:
            with f:
                raise primary
        assert caught.value is primary
        assert caught.value.__cause__ is cleanup
        assert fd in pool._deferred_close
    assert dummy_fs.info("/data")["size"] == 7
    assert not pool._fds
    assert not pool._deferred_close


@pytest.mark.parametrize(
    ("mode", "compression"),
    [
        ("rb", None),
        ("rt", None),
        ("rb", "gzip"),
        ("wb", None),
        ("wt", None),
        ("wb", "gzip"),
    ],
)
@pytest.mark.parametrize("body_fails", [False, True])
def test_open_files_keeps_body_error_and_defers_failed_cohort_close(
    dummy_fs, monkeypatch, mode, compression, body_fails
):
    import gzip

    fs = dummy_fs
    pool = fs._client
    paths = ["/first", "/second"]
    payload = b"payload"
    if "r" in mode:
        fs.pipe(
            {path: gzip.compress(payload) if compression else payload for path in paths}
        )
    entries = [OpenFile(fs, path, mode=mode, compression=compression) for path in paths]
    context = OpenFiles(entries, mode=mode, fs=fs)
    primary = KeyboardInterrupt("context body cancelled")
    cleanup = OSError(errno.EIO, "cohort close failed")
    attempts = []

    def fail_close(tokens):
        attempts.append(list(tokens))
        raise cleanup

    expected = KeyboardInterrupt if body_fails else OSError
    with monkeypatch.context() as patch:
        patch.setattr(pool, "close_many", fail_close)
        with pytest.raises(expected) as caught:
            with context as files:
                tokens = [file._fd for file in files[0]._buffer_group.files]
                value = payload if "b" in mode else payload.decode()
                for file in files:
                    if "r" in mode:
                        assert file.read() == value
                    else:
                        assert file.write(value) == len(value)
                if body_fails:
                    raise primary
        assert caught.value is (primary if body_fails else cleanup)
        if body_fails:
            assert caught.value.__cause__ is cleanup
        assert attempts == [tokens]
        assert set(pool._deferred_close) == set(tokens)
        assert all(
            not entry.fobjects and "__exit__" not in vars(entry) for entry in entries
        )

    for path in paths:
        data = fs.cat_file(path)
        assert (gzip.decompress(data) if compression else data) == payload
    assert not pool._fds
    assert not pool._deferred_close


def test_open_files_cache_close_failure_still_releases_all_readers(
    dummy_fs, monkeypatch
):
    fs = dummy_fs
    paths = ["/first", "/second"]
    fs.pipe({path: b"payload" for path in paths})
    cleanup = OSError(errno.EIO, "local cache close failed")
    context = _open_files(fs, paths, "rb")

    def fail_close():
        raise cleanup

    with pytest.raises(OSError) as caught:
        with context as files:
            assert all(f.read(1) == b"p" for f in files)
            monkeypatch.setattr(files[0].cache, "close", fail_close, raising=False)
    assert caught.value is cleanup
    assert all(f.closed for f in files)
    assert not fs._client._fds
    assert not fs._client._deferred_close
    assert all(not entry.fobjects for entry in context)


@pytest.mark.parametrize(
    ("mode", "compression"), [("rt", None), ("rb", "gzip"), ("rt", "gzip")]
)
def test_wrapped_open_files_can_retry_retained_mmap_cleanup(
    dummy_fs, mode, compression
):
    import gzip

    fs = dummy_fs
    fs.cache_type = "mmap"
    paths = ["/first", "/second"]
    payload = b"payload"
    data = gzip.compress(payload) if compression else payload
    fs.pipe({path: data for path in paths})
    entries = [OpenFile(fs, path, mode=mode, compression=compression) for path in paths]

    view = None
    try:
        with pytest.raises(BufferError):
            with OpenFiles(entries, mode=mode, fs=fs) as (first, second):
                raw, sibling = first._buffer_group.files
                assert first.read() == (payload if "b" in mode else payload.decode())
                view = memoryview(raw.cache.cache)
    finally:
        if view is not None:
            view.release()
    assert raw.cache is not None
    assert sibling.cache is None
    assert first.closed and second.closed
    assert not fs._client._fds
    first.close()
    assert raw.cache is None


@pytest.mark.parametrize(
    ("mode", "compression"), [("wt", None), ("wb", "gzip"), ("wt", "gzip")]
)
def test_wrapped_open_files_retry_retained_write_spool(
    dummy_fs, monkeypatch, mode, compression
):
    fs = dummy_fs
    fs.write_buffering = True
    paths = ["/first", "/second"]
    entries = [OpenFile(fs, path, mode=mode, compression=compression) for path in paths]
    payload = b"payload"
    close_calls = 0
    error = OSError(errno.EIO, "local spool close failed")

    with pytest.raises(OSError) as caught:
        with OpenFiles(entries, mode=mode, fs=fs) as (first, second):
            raw, sibling = first._buffer_group.files
            spool = raw._write_spool
            spool.rollover()
            close = spool.close

            def close_after_two_failures():
                nonlocal close_calls
                close_calls += 1
                if close_calls <= 2:
                    raise error
                close()

            monkeypatch.setattr(spool, "close", close_after_two_failures)
            for stream in (first, second):
                stream.write(payload if "b" in mode else payload.decode())

    assert caught.value is error
    assert close_calls == 1
    assert not spool.closed
    assert sibling._write_spool is None
    assert first.closed and second.closed
    assert not fs._client._fds
    with pytest.raises(OSError) as retry:
        first.close()
    assert retry.value is error
    first.close()
    first.close()
    assert close_calls == 3
    assert spool.closed
    assert raw._write_spool is None
    if compression:
        import gzip

    for path in paths:
        data = fs.cat_file(path)
        assert (gzip.decompress(data) if compression else data) == payload


@pytest.mark.parametrize("retry_index", [0, 1])
def test_individually_closed_gzip_writers_can_retry_sibling_spool(
    dummy_fs, monkeypatch, retry_index
):
    fs = dummy_fs
    fs.write_buffering = True
    entries = [
        OpenFile(fs, path, mode="wt", compression="gzip") for path in ("/a", "/b")
    ]
    streams = fs.open_many(entries)
    first, last = streams
    spool = first._buffer_group.files[0]._write_spool
    spool.rollover()
    close = spool.close
    error = OSError(errno.EIO, "spool close failed")
    attempts = 0

    def fail_once():
        nonlocal attempts
        attempts += 1
        if attempts == 1:
            raise error
        close()

    monkeypatch.setattr(spool, "close", fail_once)
    first.write("first")
    last.write("last")
    first.close()
    with pytest.raises(OSError) as caught:
        last.close()
    assert caught.value is error
    assert not fs._client._fds
    assert first.closed and last.closed and not spool.closed

    streams[retry_index].close()
    assert spool.closed
    assert attempts == 2
    import gzip

    assert gzip.decompress(fs.cat_file("/a")) == b"first"
    assert gzip.decompress(fs.cat_file("/b")) == b"last"


@pytest.mark.parametrize("retry_index", [0, 1])
def test_individually_closed_gzip_readers_can_retry_sibling_descriptor(
    dummy_fs, monkeypatch, retry_index
):
    import gzip

    fs = dummy_fs
    fs.cache_type = "none"
    fs.batch_size = 1
    paths = ["/a", "/b"]
    fs.pipe({path: gzip.compress(b"data") for path in paths})
    streams = fs.open_many(
        [OpenFile(fs, path, mode="rb", compression="gzip") for path in paths]
    )
    first, last = streams
    token = first._buffer_group.files[0]._fd
    close = fs._client.close_many
    error = OSError(errno.EIO, "native close failed")
    attempts = 0

    def fail_once(fds):
        nonlocal attempts
        if token in fds:
            attempts += 1
            if attempts == 1:
                raise error
        return close(fds)

    monkeypatch.setattr(fs._client, "close_many", fail_once)
    first.close()
    with pytest.raises(OSError) as caught:
        last.close()
    assert caught.value is error
    assert first.closed and last.closed
    assert fs._client.descriptor_valid(token)

    streams[retry_index].close()
    assert not fs._client._fds
    assert attempts == 2


@pytest.mark.parametrize("close_individually", [False, True])
def test_open_files_can_be_reused_after_manual_release(dummy_fs, close_individually):
    fs = dummy_fs
    paths = ["/first", "/second"]
    fs.pipe({path: b"payload" for path in paths})
    context = _open_files(fs, paths, "rb")

    files = fs.open_many(context)
    if close_individually:
        for file in files:
            file.close()
    else:
        fs.commit_many(files)
    assert not fs._client._fds
    assert all(
        not entry.fobjects and "__exit__" not in vars(entry) for entry in context
    )

    with context as files:
        assert all(file.read() == b"payload" for file in files)
    assert all(file.closed for file in files)
    assert not fs._client._fds


def test_open_files_preserves_custom_entries(dummy_fs):
    fs = dummy_fs
    fs.pipe_file("/custom", b"payload")
    exits = []

    class CustomOpenFile(OpenFile):
        def __exit__(self, *exc):
            exits.append(exc)
            super().__exit__(*exc)

    entry = CustomOpenFile(fs, "/custom", mode="rb")
    with OpenFiles([entry], mode="rb", fs=fs) as (file,):
        assert file.read() == b"payload"
    assert exits == [(None, None, None)]
    assert file.closed


@pytest.mark.parametrize("mode", ["w", "w+", "r+", "a+"])
def test_text_writer_completes_confirmed_short_writes(dummy_fs, monkeypatch, mode):
    fs = dummy_fs
    fs.pipe_file("/text-short", b"12345")
    operations = []
    if mode == "a+":
        native_write = fs._client.write_positioned

        def short_write(fd, data):
            operations.append(len(data))
            return native_write(fd, data[:2])

        monkeypatch.setattr(fs._client, "write_positioned", short_write)
    else:
        native_write = fs._client.pwrite

        def short_write(fd, data, offset):
            operations.append(len(data))
            return native_write(fd, data[:2], offset)

        monkeypatch.setattr(fs._client, "pwrite", short_write)

    with fs.open("/text-short", mode, encoding="utf-8") as stream:
        assert stream.write("abcé") == 4
        stream.flush()
        assert stream.buffer.path == "/text-short"
    prefix = b"12345" if mode == "a+" else b""
    assert fs.cat_file("/text-short") == prefix + "abcé".encode()
    assert operations == [5, 3, 1]


@pytest.mark.parametrize("grouped", [False, True])
def test_gzip_writer_completes_confirmed_short_writes(dummy_fs, monkeypatch, grouped):
    import gzip
    import random

    fs = dummy_fs
    path = "/short.gz"
    payload = random.Random(21).randbytes(90_000)
    native_write = fs._client.pwrite
    short_writes = []

    def short_write(fd, data, offset):
        count = max(1, len(data) // 2)
        if count < len(data):
            short_writes.append(offset)
        return native_write(fd, data[:count], offset)

    monkeypatch.setattr(fs._client, "pwrite", short_write)
    if grouped:
        entries = [OpenFile(fs, path, mode="wb", compression="gzip")]
        with OpenFiles(entries, mode="wb", fs=fs) as files:
            assert files[0].write(payload) == len(payload)
            files[0].flush()
    else:
        with fs.open(path, "wb", compression="gzip") as stream:
            assert stream.write(payload) == len(payload)
            stream.flush()

    assert short_writes
    assert gzip.decompress(fs.cat_file(path)) == payload


@pytest.mark.parametrize("compression", [None, "gzip"])
def test_wrapped_writer_rejects_zero_progress_without_replaying_cleanup(
    dummy_fs, monkeypatch, compression
):
    fs = dummy_fs
    path = "/zero-progress"
    mode, payload = ("wb", b"hello") if compression else ("w", "hello")
    native_write = fs._client.pwrite
    attempted = []

    def fail_after_prefix(fd, data, offset):
        attempted.append(offset)
        return native_write(fd, data[:1], offset) if len(attempted) == 1 else 0

    with pytest.raises(OSError) as caught:
        with fs.open(path, mode, compression=compression) as stream:
            monkeypatch.setattr(fs._client, "pwrite", fail_after_prefix)
            stream.write(payload)
            stream.flush()
    assert caught.value.errno == errno.EIO
    assert len(attempted) == 2
    assert not fs._client._fds


@pytest.mark.parametrize(
    "mode, compression", [("w", None), ("wb", "gzip"), ("w", "gzip")]
)
@pytest.mark.parametrize("buffered", [False, True])
def test_wrapped_writer_keeps_failed_flush_terminal(
    dummy_fs, monkeypatch, mode, compression, buffered
):
    fs = dummy_fs
    path = "/terminal"
    payload = b"hello" if "b" in mode else "hello"
    stream = fs.open(
        path, mode, compression=compression, write_buffering=buffered, block_size=4096
    )
    with monkeypatch.context() as patch:
        patch.setattr(fs._client, "pwrite", lambda *args: 0)
        with pytest.raises(OSError) as first:
            stream.write(payload)
            stream.flush()
        assert first.value.errno == errno.EIO
    with pytest.raises(OSError) as retry:
        stream.flush()
    assert retry.value.errno == errno.EIO
    with pytest.raises(OSError) as retry_write:
        stream.write(payload)
    assert retry_write.value.errno == errno.EIO
    with pytest.raises(OSError):
        stream.close()
    with pytest.raises(ValueError):
        stream.write(payload)
    assert not fs._client._fds


@pytest.mark.parametrize(
    "mode, compression", [("w", None), ("wb", "gzip"), ("w", "gzip")]
)
def test_transactional_wrapper_never_publishes_after_failed_complete_write(
    dummy_fs, monkeypatch, mode, compression
):
    fs = dummy_fs
    path = "/transaction"
    payload = b"hello" if "b" in mode else "hello"
    fs.pipe_file(path, b"original")
    with pytest.raises(OSError) as commit:
        with fs.transaction:
            stream = fs.open(path, mode, compression=compression)
            binary = stream if "b" in mode else stream.buffer
            owner = binary._owner if compression else binary
            write = owner.write
            accepted = []

            def partial_then_stop(data):
                if not data:
                    return 0
                if accepted:
                    return 0
                count = write(data[:1])
                accepted.append(count)
                return count

            monkeypatch.setattr(owner, "write", partial_then_stop)
            with pytest.raises(OSError) as writing:
                stream.write(payload)
                stream.flush()
            assert writing.value.errno == errno.EIO
            with pytest.raises(OSError):
                stream.close()
    assert commit.value.errno == errno.EIO
    assert accepted == [1]
    assert fs.cat_file(path) == b"original"
    assert not any("nfs4fs-txn-" in name for name in fs.ls("/", detail=False))


def test_group_spool_read_cancellation_reports_confirmed_prefix(dummy_fs, monkeypatch):
    fs = dummy_fs
    path = "/spool-read-cancel"
    files = fs.open_many(
        [OpenFile(fs, path, mode="wb")], write_buffering=True, block_size=2
    )
    file = files[0]
    file.write(b"abcdef")
    file._stage_buffer()
    spool = file._write_spool
    original_read = spool.read
    interrupt = KeyboardInterrupt("while loading the second write wave")
    read_calls = 0

    def interrupted_read(length):
        nonlocal read_calls
        read_calls += 1
        if read_calls == 2:
            raise interrupt
        return original_read(length)

    try:
        with monkeypatch.context() as patch:
            patch.setattr(spool, "read", interrupted_read)
            with pytest.raises(KeyboardInterrupt) as caught:
                file.flush()
        assert caught.value is interrupt
        assert caught.value.bytes_written_by_index == {0: 2}
        assert fs.cat_file(path) == b"ab"
        file.flush()
        assert fs.cat_file(path) == b"abcdef"
    finally:
        fs.commit_many(files)


@pytest.mark.parametrize("mode", ["rb", "r+b"])
def test_closed_group_member_never_reuses_its_retained_descriptor(dummy_fs, mode):
    fs = dummy_fs
    fs.cache_type = "none"
    paths = ["/closed", "/sibling"]
    fs.pipe({path: b"payload" for path in paths})
    with _open_files(fs, paths, mode) as (closed, sibling):
        closed.close()
        assert closed.closed
        assert not closed.readable()
        assert not closed.writable()
        assert not closed.seekable()
        for operation in (
            lambda: closed.read(1),
            lambda: closed.readinto(bytearray(1)),
            lambda: closed.truncate(1),
        ):
            with pytest.raises(ValueError, match="closed file"):
                operation()
        assert sibling.read() == b"payload"
    assert fs.cat_file(paths[0]) == b"payload"


@pytest.mark.parametrize("retire_first", [False, True])
@pytest.mark.parametrize("unsupported", [False, True])
def test_group_close_attributes_failure_after_waves_or_filtered_tokens(
    dummy_fs, monkeypatch, retire_first, unsupported
):
    paths = ["/first", "/affected", "/last"]
    dummy_fs.pipe({path: b"data" for path in paths})
    dummy_fs.batch_size = 3 if retire_first else 1
    files = _open_files(dummy_fs, paths, "rb")
    first, affected, last = files.__enter__()
    pool = dummy_fs._client
    first_token = first._fd
    _, failing_fd, client = pool._resolve(affected._fd)
    native_close = client.close_many
    original_close = pool._close_live_tokens
    error = (
        NotImplementedError("injected close failure")
        if unsupported
        else OSError(errno.EIO, "injected close failure")
    )

    def close_with_retired_prefix(owner, tokens, **kwargs):
        if (
            retire_first
            and first_token in tokens
            and pool.descriptor_valid(first_token)
        ):
            pool.close(first_token)
        return original_close(owner, tokens, **kwargs)

    def fail_close(fds, **kwargs):
        if failing_fd not in fds:
            return native_close(fds, **kwargs)
        if not hasattr(error, "index"):
            index = fds.index(failing_fd)
            completed = [i for i in range(len(fds)) if i != index]
            if completed:
                native_close([fds[i] for i in completed], **kwargs)
            error.index = index
            error._closed_indices = completed
            raise error
        return native_close(fds, **kwargs)

    monkeypatch.setattr(pool, "_close_live_tokens", close_with_retired_prefix)
    monkeypatch.setattr(client, "close_many", fail_close)
    with pytest.raises(type(error), match="injected close failure") as caught:
        files.__exit__(None, None, None)
    assert caught.value is error
    assert error.index == 1
    if not unsupported:
        assert error.filename == "/affected"
    assert first.closed and last.closed
    assert set(pool._fds) == {affected._fd}
    affected.close()
    assert not pool._fds


def test_group_retry_after_interrupted_background_shutdown(dummy_fs, monkeypatch):
    fs = dummy_fs
    fs.cache_type = "background"
    fs.block_size = 4
    fs.pipe({"/affected": b"0123456789", "/second": b"0123456789"})
    files = _open_files(fs, ["/affected", "/second"], "rb")
    first, second = files.__enter__()
    assert first.read(1) == b"0"
    executor = first.cache._thread_executor
    shutdown = executor.shutdown

    def interrupt(*args, **kwargs):
        monkeypatch.setattr(executor, "shutdown", shutdown)
        raise KeyboardInterrupt("interrupted executor shutdown")

    monkeypatch.setattr(executor, "shutdown", interrupt)
    with pytest.raises(KeyboardInterrupt, match="interrupted executor shutdown"):
        files.__exit__(None, None, None)
    assert len(fs._client._fds) == 2
    first.close()
    assert first.closed and second.closed
    assert first.cache is None and second.cache is None
    assert not fs._client._fds


@pytest.mark.parametrize("cache_type", ["none", "readahead"])
@pytest.mark.parametrize("mode", ["rb", "rt"])
def test_grouped_codec_close_retries_backing_cleanup(
    dummy_fs, monkeypatch, cache_type, mode
):
    import gzip

    fs = dummy_fs
    fs.cache_type = cache_type
    fs.batch_size = 1
    paths = ["/first.gz", "/affected.gz"]
    fs.pipe({path: gzip.compress(b"payload") for path in paths})
    files = OpenFiles(
        [OpenFile(fs, path, mode, compression="gzip") for path in paths],
        mode=mode,
        fs=fs,
    )
    first, affected = files.__enter__()
    pool = fs._client
    pending = list(pool._fds)[-1]
    _, fd, client = pool._resolve(pending)
    original_close = client.close_many
    attempts = 0

    def fail_close(fds, **kwargs):
        nonlocal attempts
        if fd in fds:
            attempts += 1
            if attempts < 3:
                error = OSError(errno.EIO, "injected codec backing close")
                error.index = fds.index(fd)
                raise error
        return original_close(fds, **kwargs)

    monkeypatch.setattr(client, "close_many", fail_close)
    with pytest.raises(OSError, match="injected codec backing close"):
        files.__exit__(None, None, None)
    assert set(pool._fds) == {pending}
    with pytest.raises(OSError, match="injected codec backing close"):
        affected.close()
    assert set(pool._fds) == {pending}
    affected.close()
    assert first.closed and affected.closed
    assert not pool._fds


def test_grouped_read_preserves_sibling_outcomes_during_session_transition(
    dummy_fs, monkeypatch
):
    fs = dummy_fs
    paths = ["/unavailable", "/healthy"]
    fs.pipe(dict.fromkeys(paths, b"data"))
    timeout = TimeoutError("native read timed out during session transition")
    files = fs.open_many([OpenFile(fs, path, "rb") for path in paths])
    reads = []

    def read(fds, offsets, lengths):
        reads.append((fds, offsets, lengths))
        return [timeout, b"data"]

    monkeypatch.setattr(fs._client, "preadv", read)
    try:
        with fs._client._session_transition():
            data, errors = files[0]._buffer_group._pread_many_once(
                files, [0, 0], [4, 4]
            )
        assert data == [None, b"data"]
        assert errors == {0: timeout}
        assert len(reads) == 1
    finally:
        fs.commit_many(files)
    assert not fs._client._fds


@pytest.mark.parametrize("cache_type", ["bytes", "first", "blockcache", "background"])
@pytest.mark.parametrize("grouped", [False, True])
@pytest.mark.parametrize("prefix", [b"", b"ab"])
def test_truncated_cache_fill_cannot_shift_later_bytes(
    dummy_fs, cache_type, grouped, prefix
):
    fs = dummy_fs
    payload = b"abcdefghijklmno"
    fs.pipe_file("/data", payload)
    fs.cache_type = cache_type
    fs.block_size = 8
    opener = _open_files(fs, ["/data"], "rb") if grouped else fs.open("/data", "rb")
    with opener as opened:
        reader = opened[0] if grouped else opened
        if cache_type == "bytes":
            reader.seek(8)
            assert reader.read(1) == b"i"
            reader.seek(0)
        fs.pipe_file("/data", prefix)
        with pytest.raises(OSError) as caught:
            reader.read(8 if cache_type == "bytes" else 1)
        assert caught.value.errno == errno.EIO
        assert reader.tell() == 0
        fs.pipe_file("/data", payload)
        assert reader.read(14) == payload[:14]


def test_bytes_cache_replacement_allows_missing_speculative_tail(dummy_fs):
    dummy_fs.pipe_file("/data", b"x" * 32)
    with dummy_fs.open("/data", "rb", cache_type="bytes", block_size=8) as reader:
        reader.seek(16)
        assert reader.read(1) == b"x"
        reader.seek(0)
        dummy_fs.pipe_file("/data", b"abcdefgh")
        # The end of the new read-ahead window coincides with the old start.
        assert reader.read(8) == b"abcdefgh"
        assert reader.tell() == 8


@pytest.mark.parametrize("cache_type", ["blockcache", "background"])
def test_partial_final_block_does_not_probe_past_snapshot(
    dummy_fs, cache_type, monkeypatch
):
    dummy_fs.pipe_file("/data", b"abcdefghij")
    pread = dummy_fs._client.pread
    calls = []

    def read(fd, length, offset):
        calls.append((offset, length))
        if offset >= 10:
            raise OSError(errno.EIO, "unnecessary read past EOF")
        return pread(fd, length, offset)

    monkeypatch.setattr(dummy_fs._client, "pread", read)
    with dummy_fs.open("/data", "rb", block_size=8, cache_type=cache_type) as reader:
        reader.seek(8)
        assert reader.read(1) == b"i"
        assert reader.read(1) == b"j"
    assert calls == [(8, 2)]


@pytest.mark.parametrize("mode", ["wb", "ab", "r+b"])
def test_binary_writelines_completes_short_writes(dummy_fs, monkeypatch, mode):
    fs = dummy_fs
    fs.pipe_file("/lines", b"old")
    method = "write_positioned" if mode == "ab" else "pwrite"
    write = getattr(fs._client, method)

    def short_write(fd, data, *args):
        return write(fd, data[:1], *args)

    monkeypatch.setattr(fs._client, method, short_write)
    with fs.open("/lines", mode) as stream:
        lines = iter([b"abc", b"", memoryview(b"defg").cast("H")])
        assert stream.writelines(lines) is None
    assert fs.cat_file("/lines") == (b"old" if mode == "ab" else b"") + b"abcdefg"
    with pytest.raises(ValueError):
        stream.writelines([])


def test_binary_writelines_stops_on_zero_progress(dummy_fs, monkeypatch):
    monkeypatch.setattr(dummy_fs._client, "pwrite", lambda *args: 0)
    lines = iter([b"abc", b"def"])
    with dummy_fs.open("/lines", "wb") as stream:
        with pytest.raises(OSError) as caught:
            stream.writelines(lines)
        assert caught.value.errno == errno.EIO
    assert next(lines) == b"def"


@pytest.mark.parametrize("transactional", [False, True])
def test_binary_writelines_buffered_and_staged(dummy_fs, transactional):
    from contextlib import nullcontext

    fs = dummy_fs
    fs.pipe_file("/lines", b"old")
    with fs.transaction if transactional else nullcontext():
        with fs.open("/lines", "wb", write_buffering=True, block_size=2) as stream:
            stream.writelines(iter([b"abc", bytearray(b"de"), b"f"]))
        if transactional:
            assert fs.cat_file("/lines") == b"old"
    assert fs.cat_file("/lines") == b"abcdef"
    with pytest.raises(ValueError):
        stream.writelines([])


@pytest.mark.parametrize("cache_type", ["blockcache", "background", "mmap"])
@pytest.mark.parametrize("grouped", [False, True])
def test_short_block_fill_reports_contiguous_demand_progress(
    dummy_fs, cache_type, grouped
):
    fs = dummy_fs
    fs.block_size = 4
    fs.cache_type = cache_type
    fs.pipe_file("/data", b"abcdefghijklmnop")
    context = _open_files(fs, ["/data"], "rb") if grouped else fs.open("/data", "rb")
    with context as opened:
        reader = opened[0] if grouped else opened
        reader.seek(2)
        with fs.open("/data", "r+b") as writer:
            writer.truncate(6)
        with pytest.raises(OSError) as caught:
            reader.read(7)
        assert caught.value.errno == errno.EIO
        assert caught.value.read_offset == reader.tell() == 2
        assert caught.value.read_prefix == b"cdef"
        assert caught.value.read_eof


@pytest.mark.parametrize("mode", ["wb", "ab"])
def test_finalized_binary_writer_refuses_new_bytes_while_close_pending(
    dummy_fs, monkeypatch, mode
):
    fs = dummy_fs
    fs.write_buffering = True
    fs.pipe({"/data": b"", "/other": b""})
    files = _open_files(fs, ["/data", "/other"], mode).__enter__()
    writer = files[0]
    assert writer.write(b"abc") == 3
    assert files[1].write(b"xy") == 2

    def reject(fds):
        raise ConnectionError("injected close failure")

    with monkeypatch.context() as patch:
        patch.setattr(fs._client, "close_many", reject)
        with pytest.raises(ConnectionError, match="injected close failure") as caught:
            fs.commit_many(files)
        assert caught.value.bytes_written_by_index == {0: 3, 1: 2}
        with pytest.raises(ConnectionError) as retry:
            fs.commit_many(files)
        assert not getattr(retry.value, "bytes_written_by_index", None)
    assert writer.closed and not writer.writable()
    with pytest.raises(ValueError):
        writer.write(b"xyz")
    fs.commit_many(files)
    assert fs.cat_file("/data") == b"abc"
    assert fs.cat_file("/other") == b"xy"
    assert not fs._client._fds


@pytest.mark.parametrize("mode", ["wb", "ab"])
def test_group_finish_serializes_pending_writes(dummy_fs, monkeypatch, mode):
    fs = dummy_fs
    fs.write_buffering = True
    paths = ["/first", "/second"]
    fs.pipe(dict.fromkeys(paths, b""))
    opened = _open_files(fs, paths, mode)
    files = opened.__enter__()
    first, second = files
    first.write(b"abc")
    entered = threading.Event()
    resume = threading.Event()
    started = threading.Event()
    method = "appendv" if mode == "ab" else "pwritev"
    original = getattr(fs._client, method)

    def paused(*args, **kwargs):
        result = original(*args, **kwargs)
        with pytest.raises(ValueError, match="reentrant"):
            second.write(b"lost")
        entered.set()
        assert resume.wait(5)
        return result

    def concurrent():
        started.set()
        if mode == "ab":
            fs.commit_many(files)
        else:
            second.write(b"lost")

    monkeypatch.setattr(fs._client, method, paused)
    with ThreadPoolExecutor(2) as pool:
        drain = pool.submit(
            first.flush if mode == "ab" else lambda: fs.commit_many(files)
        )
        try:
            assert entered.wait(5)
            other = pool.submit(concurrent)
            assert started.wait(5)
        finally:
            resume.set()
        drain.result(timeout=5)
        if mode == "ab":
            other.result(timeout=5)
        else:
            with pytest.raises(ValueError, match="closed"):
                other.result(timeout=5)
    opened.__exit__(None, None, None)
    assert [fs.cat_file(path) for path in paths] == [b"abc", b""]


def test_group_staging_rejects_reentrant_writes(dummy_fs, monkeypatch):
    fs = dummy_fs
    fs.write_buffering = True
    paths = ["/first", "/second"]
    with _open_files(fs, paths, "wb") as (first, second):
        first.write(b"abc")
        second.write(b"123")
        original = second._write_spool.write
        calls = []

        def stage(data):
            with pytest.raises(ValueError, match="reentrant"):
                first.write(b"lost")
            calls.append(bytes(data))
            return original(data)

        monkeypatch.setattr(second._write_spool, "write", stage)
    assert calls == [b"123"]
    assert [fs.cat_file(path) for path in paths] == [b"abc", b"123"]


@pytest.mark.parametrize("fail_drain", [False, True])
def test_group_append_staging_failure_reports_sibling_progress(
    dummy_fs, monkeypatch, fail_drain
):
    fs = dummy_fs
    fs.write_buffering = True
    paths = ["/a", "/b", "/c"]
    fs.pipe(dict.fromkeys(paths, b""))
    original = fs._client.appendv

    def fail_stage(data):
        raise OSError(errno.ENOSPC, "spool full")

    def partial_drain(fds, datas):
        error = OSError(errno.EIO, "append failed")
        error.failure_state = "failed"
        return [*original(fds[:1], datas[:1]), error]

    if fail_drain:
        monkeypatch.setattr(fs._client, "appendv", partial_drain)
    with pytest.raises(OSError) as caught:
        with _open_files(fs, paths, "ab") as files:
            for file in files:
                file.write(b"abc")
            monkeypatch.setattr(files[0]._write_spool, "write", fail_stage)
    assert caught.value.errno == errno.ENOSPC
    assert caught.value.filename == "/a"
    assert caught.value.index == 0
    assert caught.value.bytes_written_by_index == (
        {1: 3} if fail_drain else {1: 3, 2: 3}
    )
    assert fs.cat_file("/b") == b"abc"


def test_group_cleanup_keeps_original_append_failure_without_replay(
    dummy_fs, monkeypatch
):
    fs = dummy_fs
    fs.write_buffering = True
    paths = ["/first", "/second"]
    fs.pipe(dict.fromkeys(paths, b""))
    files = _open_files(fs, paths, "ab").__enter__()
    for file in files:
        file.write(b"abc")
    calls = _record_calls(monkeypatch, fs._client, "appendv")

    def fail_stage(data):
        raise OSError(errno.ENOSPC, "spool full")

    def reject(fds):
        raise ConnectionError("close rejected")

    with monkeypatch.context() as patch:
        patch.setattr(files[0]._write_spool, "write", fail_stage)
        patch.setattr(fs._client, "close_many", reject)
        with pytest.raises(OSError, match="spool full") as first:
            fs.commit_many(files)
    assert first.value.bytes_written_by_index == {1: 3}
    assert isinstance(first.value.__cause__, ConnectionError)
    with pytest.raises(OSError) as retry:
        fs.commit_many(files)
    assert retry.value is first.value
    assert retry.value.bytes_written_by_index == {1: 3}
    assert len(calls) == 1
    assert [fs.cat_file(path) for path in paths] == [b"", b"abc"]
    assert not fs._client._fds


@pytest.mark.parametrize("written", [0, 2])
def test_short_group_write_reports_original_index_in_later_wave(
    dummy_fs, monkeypatch, written
):
    fs = dummy_fs
    fs.write_buffering = True
    fs.batch_size = 2
    paths = ["/a", "/b", "/c", "/d"]
    pwritev = fs._client.pwritev
    calls = 0

    def short(fds, offsets, data):
        nonlocal calls
        calls += 1
        if calls == 2:
            data = [data[0][:written], data[1]]
        return pwritev(fds, offsets, data)

    monkeypatch.setattr(fs._client, "pwritev", short)
    with pytest.raises(OSError) as caught:
        with _open_files(fs, paths, "wb") as files:
            for file in files:
                file.write(b"data")
    assert caught.value.index == 2
    assert caught.value.filename == "/c"
    assert caught.value.bytes_written == written
    expected = {0: 4, 1: 4, 3: 4}
    if written:
        expected[2] = written
    assert caught.value.bytes_written_by_index == expected
    assert fs.cat_file("/c") == b"data"[:written]
    assert fs.cat_file("/d") == b"data"


@pytest.mark.parametrize("cache_type", ["first", "bytes", "readahead"])
def test_stock_window_failure_includes_cached_prefix(dummy_fs, monkeypatch, cache_type):
    fs = dummy_fs
    fs.pipe_file("/data", b"abcdefghijklmnop")
    with fs.open("/data", "rb", cache_type=cache_type, block_size=4) as reader:
        assert reader.read(1) == b"a"
        reader.seek(2)

        def fail(start, end):
            error = OSError(errno.EIO, "failed suffix")
            error.read_offset = start
            error.read_prefix = b"abcdefghijklmnop"[start : start + 1]
            raise error

        monkeypatch.setattr(reader, "_read_cache_range", fail)
        with pytest.raises(OSError) as caught:
            reader.read(6)
        assert caught.value.read_offset == 2
        assert caught.value.read_prefix == (
            b"cde" if cache_type == "first" else b"cdef"
        )
        assert reader.tell() == 2
