"""Bounded ordered single-file read-ahead for nfs4fs."""

import errno
import os
import subprocess
import sys
import textwrap
import threading
import time
import tracemalloc
from concurrent.futures import ThreadPoolExecutor

import fsspec
import pytest


@pytest.fixture
def fs(tmp_path):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path),
        connection_pool_size=3,
        skip_instance_cache=True,
    ) as filesystem:
        yield filesystem


@pytest.mark.skipif(not hasattr(os, "mkfifo"), reason="requires FIFO support")
@pytest.mark.parametrize("legacy_engine", [False, True])
def test_pipelined_stream_rejects_fifo_without_waiting(tmp_path, legacy_engine):
    os.mkfifo(tmp_path / "fifo")
    program = """
import errno
import os
import sys
import fsspec
import nfs4fs

with fsspec.filesystem("nfs4", backend="dummy", dummy_root=sys.argv[1]) as fs:
    legacy = sys.argv[2] == "True"
    if legacy:
        type(fs._client)._supports_nonblocking_open_many = False
    fs.pipe_file("/regular", b"ok")
    chunks = []
    assert fs.read_stream_pipelined("/regular", lambda _, data: chunks.append(data)) == 2
    assert chunks == [b"ok"]
    open_many = fs._client.open_many_independent

    def replace_during_admission(*args, **kwargs):
        fs.mv("/regular", "/previous")
        fs.symlink("/fifo", "/regular")
        return open_many(*args, **kwargs)

    cases = ("fifo", "reopen") if legacy else ("fifo", "replace", "reopen")
    for kind in cases:
        if kind == "replace":
            fs._client.open_many_independent = replace_during_admission
        if kind == "reopen":
            fs._client.open_many_independent = open_many
            fs.rm("/regular")
            fs.pipe_file("/regular", b"reopen")
        try:
            def cancel_after_chunk(*_):
                fs.mv("/regular", "/retained")
                fs.symlink("/fifo", "/regular")
                fs._client.reconnect()
            fs.read_stream_pipelined(
                "/fifo" if kind == "fifo" else "/regular",
                cancel_after_chunk if kind == "reopen" else lambda *_: None,
                workers=1,
                chunk_size=2,
            )
        except OSError as error:
            assert error.errno == (errno.ESTALE if kind == "reopen" else errno.EINVAL)
        else:
            raise AssertionError("nonregular source was accepted")
        assert not fs._client._fds
"""
    subprocess.run(
        [sys.executable, "-c", program, str(tmp_path), str(legacy_engine)],
        check=True,
        timeout=8,
    )


def test_pipelined_stream_is_ordered_and_bounded(fs, monkeypatch):
    payload = bytes(range(256)) * 8
    fs.pipe_file("/data", payload)
    original = fs._client.pread
    lock = threading.Lock()
    active = 0
    peak = 0

    def monitored(fd, length, offset):
        nonlocal active, peak
        with lock:
            active += 1
            peak = max(peak, active)
        try:
            time.sleep(0.005)
            return original(fd, length, offset)
        finally:
            with lock:
                active -= 1

    monkeypatch.setattr(fs._client, "pread", monitored)
    chunks = []
    total = fs.read_stream_pipelined(
        "/data",
        lambda offset, data: chunks.append((offset, data)),
        workers=3,
        chunk_size=128,
        max_in_flight=3,
        max_buffered_bytes=384,
    )
    assert total == len(payload)
    assert b"".join(data for _, data in chunks) == payload
    assert [offset for offset, _ in chunks] == list(range(0, len(payload), 128))
    assert 1 < peak <= 3


def test_pipelined_stream_opens_worker_sessions_concurrently(fs, monkeypatch):
    payload = b"parallel-open"
    fs.pipe_file("/data", payload)
    barrier = threading.Barrier(3)

    for client in fs._client._clients:
        original = client._open_nonblocking

        def synchronized_open(path, _open=original):
            barrier.wait(timeout=2)
            return _open(path)

        monkeypatch.setattr(client, "_open_nonblocking", synchronized_open)

    chunks = []
    assert fs.read_stream_pipelined(
        "/data",
        lambda offset, data: chunks.append((offset, data)),
        workers=3,
        chunk_size=4,
    ) == len(payload)
    assert b"".join(data for _, data in chunks) == payload


def test_pipelined_stream_open_failure_closes_successful_siblings(fs, monkeypatch):
    fs.pipe_file("/data", b"opened")
    failed_client = fs._client._clients[1]

    def fail_open(_path):
        raise PermissionError("injected OPEN failure")

    monkeypatch.setattr(failed_client, "_open_nonblocking", fail_open)
    with pytest.raises(PermissionError, match="injected OPEN failure"):
        fs.read_stream_pipelined("/data", lambda *_: None, workers=3, chunk_size=2)
    assert fs._client._fds == {}


def test_pipelined_stream_never_overlaps_reads_on_one_descriptor(fs, monkeypatch):
    payload = b"abcdefghijklmnopqrstuvwx"
    fs.pipe_file("/data", payload)
    original = fs._client.pread
    first_started = threading.Event()
    later_started = threading.Event()
    lock = threading.Lock()
    active = {}
    peak_per_descriptor = 0

    def monitored(fd, length, offset):
        nonlocal peak_per_descriptor
        with lock:
            active[fd] = active.get(fd, 0) + 1
            peak_per_descriptor = max(peak_per_descriptor, active[fd])
        try:
            if offset == 0:
                first_started.set()
                later_started.wait(0.5)
            elif offset == 4:
                assert first_started.wait(2)
            elif offset == 8:
                later_started.set()
            return original(fd, length, offset)
        finally:
            with lock:
                active[fd] -= 1

    monkeypatch.setattr(fs._client, "pread", monitored)
    chunks = []
    assert fs.read_stream_pipelined(
        "/data",
        lambda offset, data: chunks.append((offset, data)),
        workers=2,
        chunk_size=4,
        max_in_flight=8,
        max_buffered_bytes=32,
    ) == len(payload)
    assert b"".join(data for _, data in chunks) == payload
    assert peak_per_descriptor == 1


def test_pipelined_stream_budget_counts_active_workers(fs):
    fs.pipe_file("/data", b"abcdefgh")
    chunks = []
    assert (
        fs.read_stream_pipelined(
            "/data",
            lambda offset, data: chunks.append((offset, data)),
            workers=2,
            chunk_size=4,
            max_in_flight=8,
            max_buffered_bytes=8,
        )
        == 8
    )
    assert chunks == [(0, b"abcd"), (4, b"efgh")]


def test_pipelined_stream_reuses_complete_native_chunks(fs, monkeypatch):
    payload = bytes(range(256)) * 12
    fs.pipe_file("/data", payload)
    original = fs._client.pread
    native_chunks = {}

    def observe(fd, length, offset):
        data = original(fd, length, offset)
        native_chunks[offset] = data
        return data

    monkeypatch.setattr(fs._client, "pread", observe)
    delivered = []
    assert fs.read_stream_pipelined(
        "/data",
        lambda offset, data: delivered.append((offset, data)),
        workers=2,
        chunk_size=1024,
    ) == len(payload)
    assert b"".join(data for _, data in delivered) == payload
    assert all(data is native_chunks[offset] for offset, data in delivered)
    assert fs._client._fds == {}


def test_pipelined_stream_retries_short_reads(fs, monkeypatch):
    fs.pipe_file("/data", b"abcdefghij")
    original = fs._client.pread

    def short_read(fd, length, offset):
        return original(fd, min(length, 2), offset)

    monkeypatch.setattr(fs._client, "pread", short_read)
    chunks = []
    assert (
        fs.read_stream_pipelined(
            "/data",
            lambda offset, data: chunks.append((offset, data)),
            workers=2,
            chunk_size=4,
        )
        == 10
    )
    assert chunks == [(0, b"abcd"), (4, b"efgh"), (8, b"ij")]


def test_pipelined_stream_recovers_one_dropped_read(fs, monkeypatch):
    payload = b"abcdefghij" * 8
    fs.pipe_file("/data", payload)
    original = fs._client.pread
    failures = []
    reconnects = []
    fault_lock = threading.Lock()
    original_reconnect = fs._client.reconnect_descriptor

    def dropped_once(fd, length, offset):
        # Workers share this one-shot fault, including on free-threaded Python.
        with fault_lock:
            if offset >= 10 and not failures:
                failures.append((fd, offset))
                raise ConnectionError("dropped read reply")
        return original(fd, length, offset)

    def record_reconnect(fd):
        reconnects.append(fd)
        return original_reconnect(fd)

    monkeypatch.setattr(fs._client, "pread", dropped_once)
    monkeypatch.setattr(fs._client, "reconnect_descriptor", record_reconnect)
    chunks = []
    assert fs.read_stream_pipelined(
        "/data",
        lambda offset, data: chunks.append((offset, data)),
        workers=3,
        chunk_size=10,
        max_in_flight=8,
        max_buffered_bytes=80,
    ) == len(payload)
    assert b"".join(data for _, data in chunks) == payload
    assert [offset for offset, _ in chunks] == list(range(0, len(payload), 10))
    assert len(failures) == len(reconnects) == 1
    assert reconnects[0] == failures[0][0]


def test_pipelined_stream_does_not_retry_callback_connection_error(fs, monkeypatch):
    fs.pipe_file("/data", b"abcdefgh")
    reconnects = []
    monkeypatch.setattr(
        fs._client, "reconnect_descriptor", lambda fd: reconnects.append(fd)
    )

    def fail(_offset, _data):
        raise ConnectionError("callback transport failed")

    with pytest.raises(ConnectionError, match="callback transport failed"):
        fs.read_stream_pipelined("/data", fail, workers=2, chunk_size=4)
    assert reconnects == []


@pytest.mark.parametrize("failure_type", [ConnectionError, TimeoutError])
def test_pipelined_stream_recovers_size_probe(fs, monkeypatch, failure_type):
    fs.pipe_file("/data", b"abcdefgh")
    original = fs._client.fstat
    attempts = []

    def drop_first_probe(fd):
        attempts.append(fd)
        if len(attempts) == 1:
            raise failure_type("dropped size reply")
        return original(fd)

    monkeypatch.setattr(fs._client, "fstat", drop_first_probe)
    chunks = []
    assert (
        fs.read_stream_pipelined(
            "/data", lambda offset, data: chunks.append((offset, data)), chunk_size=4
        )
        == 8
    )
    assert chunks == [(0, b"abcd"), (4, b"efgh")]
    # The first descriptor retries its dropped probe; every worker then gets
    # its own successful identity probe.
    assert len(attempts) == 4
    assert attempts[0] == attempts[1]
    assert len(set(attempts[1:])) == 3


@pytest.mark.parametrize("kind", ["auth", "invalid_reply"])
def test_pipelined_size_probe_does_not_retry_terminal_transport(fs, monkeypatch, kind):
    fs.pipe_file("/data", b"abcdefgh")
    error = OSError("terminal size probe failure")
    error.transport_kind = kind
    attempts = []

    def fail_probe(fd):
        attempts.append(fd)
        raise error

    monkeypatch.setattr(fs._client, "fstat", fail_probe)
    monkeypatch.setattr(
        fs._client,
        "reconnect_descriptor",
        lambda fd: pytest.fail("must not reconnect"),
    )
    with pytest.raises(OSError) as caught:
        fs.read_stream_pipelined("/data", lambda *_: pytest.fail("no data expected"))
    assert caught.value is error
    assert len(attempts) == 1
    assert not fs._client._fds


def test_pipelined_stream_respects_disabled_reconnect(fs, monkeypatch):
    fs.pipe_file("/data", b"abcdefgh")
    fs.auto_reconnect = False
    reconnects = []
    monkeypatch.setattr(
        fs._client, "reconnect_descriptor", lambda fd: reconnects.append(fd)
    )

    def fail_read(*_args):
        raise ConnectionError("dropped read reply")

    monkeypatch.setattr(fs._client, "pread", fail_read)
    with pytest.raises(ConnectionError, match="dropped read reply"):
        fs.read_stream_pipelined("/data", lambda *_: None, chunk_size=4)
    assert reconnects == []


def test_pipelined_stream_tiny_reads_do_not_accumulate_objects(fs, monkeypatch):
    size = 64 << 10
    fs.pipe_file("/tiny", b"x" * size)

    # Measure growth during the short-read loop, excluding pool startup and
    # unrelated allocations during shutdown on free-threaded Python.
    baseline = peak = None

    def tiny_read(_fd, _length, offset):
        nonlocal baseline, peak
        if offset == 0:
            baseline = tracemalloc.get_traced_memory()[0]
            tracemalloc.reset_peak()
        elif offset == size - 1:
            peak = tracemalloc.get_traced_memory()[1]
        return b"x"

    monkeypatch.setattr(fs._client, "pread", tiny_read)
    received = []
    tracemalloc.start()
    try:
        assert (
            fs.read_stream_pipelined(
                "/tiny",
                lambda _offset, data: received.append(data),
                workers=1,
                chunk_size=size,
                max_in_flight=1,
                max_buffered_bytes=size,
            )
            == size
        )
    finally:
        tracemalloc.stop()
    assert received == [b"x" * size]
    assert baseline is not None and peak is not None
    assert peak - baseline < size * 6, peak - baseline


def test_pipelined_stream_closes_all_descriptors_on_callback_error(fs, monkeypatch):
    fs.pipe_file("/data", b"0123456789" * 10)
    closed = []
    original = fs._client.close

    def record_close(fd):
        closed.append(fd)
        return original(fd)

    monkeypatch.setattr(fs._client, "close", record_close)

    def fail(_offset, _data):
        raise RuntimeError("callback failed")

    with pytest.raises(RuntimeError, match="callback failed"):
        fs.read_stream_pipelined("/data", fail, workers=3, chunk_size=10)
    assert len(closed) == 3
    assert len(set(closed)) == 3


@pytest.mark.parametrize("running", [False, True])
def test_interrupted_executor_teardown_keeps_reader_cleanup(fs, monkeypatch, running):
    from nfs4fs import _fs

    fs.pipe_file("/data", b"abcdefgh")
    worker_paused = threading.Event()
    release_worker = threading.Event()
    executors = []

    def pause_worker():
        worker_paused.set()
        assert release_worker.wait(5), "test did not release worker"

    class InterruptedExecutor(ThreadPoolExecutor):
        def __init__(self, *args, **kwargs):
            super().__init__(*args, **kwargs)
            executors.append(self)

        def submit(self, read, reader, offset, length):
            def task():
                if not running and offset == 4:
                    pause_worker()
                return read(reader, offset, length)

            return super().submit(task)

        def __exit__(self, *exc):
            self.shutdown(wait=False)
            raise KeyboardInterrupt("interrupted while joining")

    original = _fs._RawVfsiFile._pread_at
    worker_offsets = []

    def short_read(reader, offset, length):
        if offset >= 4:
            worker_offsets.append(offset)
            if running and offset == 4:
                return original(reader, offset, 2)
            if running and offset == 6:
                pause_worker()
        return original(reader, offset, length)

    def fail(_offset, _data):
        assert worker_paused.wait(5), "worker did not reach its pause"
        raise RuntimeError("callback failed")

    monkeypatch.setattr(_fs, "ThreadPoolExecutor", InterruptedExecutor)
    monkeypatch.setattr(_fs._RawVfsiFile, "_pread_at", short_read)
    try:
        with pytest.raises(KeyboardInterrupt, match="interrupted while joining"):
            fs.read_stream_pipelined("/data", fail, workers=2, chunk_size=4)
        assert len(fs._client._fds) == int(running)
    finally:
        release_worker.set()
        for executor in executors:
            executor.shutdown(wait=True)
    assert worker_offsets == ([4, 6] if running else [])
    assert not fs._client._fds


def test_pipelined_stream_reports_configured_chunk_limit(tmp_path):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path),
        read_all_max_total_bytes=1024,
        skip_instance_cache=True,
    ) as fs:
        with pytest.raises(ValueError, match="read_all_max_total_bytes.*1024"):
            fs.read_stream_pipelined("/missing", lambda *_: None, chunk_size=4096)


def test_pipelined_stream_validates_budget_and_closed_state(fs):
    fs.pipe_file("/data", b"x")
    with pytest.raises(ValueError, match="connection_pool_size"):
        fs.read_stream_pipelined("/data", lambda *_: None, workers=4)
    with pytest.raises(ValueError, match="1 MiB"):
        fs.read_stream_pipelined("/data", lambda *_: None, chunk_size=2 << 20)
    with pytest.raises(ValueError, match="max_buffered_bytes"):
        fs.read_stream_pipelined(
            "/data",
            lambda *_: None,
            chunk_size=128,
            max_in_flight=3,
            max_buffered_bytes=255,
        )
    fs.close()
    with pytest.raises(ValueError, match="closed"):
        fs.read_stream_pipelined("/data", lambda *_: None)


def test_pipelined_stream_uses_existing_single_session_by_default(tmp_path):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path),
        skip_instance_cache=True,
    ) as fs:
        fs.pipe_file("/data", b"one session")
        received = []
        assert fs.read_stream_pipelined(
            "/data", lambda _offset, data: received.append(data), chunk_size=4
        ) == len(b"one session")
        assert b"".join(received) == b"one session"


@pytest.mark.parametrize("kind", ["missing_size", "empty_directory", "empty_file"])
def test_pipelined_reads_validate_file_metadata_before_dispatch(fs, monkeypatch, kind):
    if kind == "empty_directory":
        fs.mkdir("/data")
    else:
        fs.pipe_file("/data", b"")
    original = fs._client.fstat

    def fstat(fd):
        attrs = original(fd)
        if kind == "missing_size":
            attrs.pop("size")
        else:
            attrs["size"] = 0
        return attrs

    monkeypatch.setattr(fs._client, "fstat", fstat)

    def rejected_callback(*args):
        pytest.fail("no data should be delivered")

    if kind == "empty_file":
        assert fs.read_stream_pipelined("/data", rejected_callback) == 0
    else:
        with pytest.raises(OSError) as caught:
            fs.read_stream_pipelined("/data", rejected_callback)
        assert caught.value.errno == (
            errno.EIO if kind == "missing_size" else errno.EISDIR
        )
        assert caught.value.filename == "/data"
    assert not fs._client._fds


def test_pipelined_stream_releases_chunk_before_next_read(fs, monkeypatch):
    chunk_size = 1 << 20
    with fs.open("/data", "wb") as file:
        file.truncate(2 * chunk_size)
    live_bytes = []

    def pread(fd, length, offset):
        live_bytes.append(tracemalloc.get_traced_memory()[0])
        return bytes(length)

    monkeypatch.setattr(fs._client, "pread", pread)
    tracemalloc.start()
    try:
        assert (
            fs.read_stream_pipelined(
                "/data",
                lambda *_: None,
                workers=1,
                chunk_size=chunk_size,
                max_buffered_bytes=chunk_size,
            )
            == 2 * chunk_size
        )
    finally:
        tracemalloc.stop()

    assert len(live_bytes) == 2
    assert live_bytes[1] - live_bytes[0] < chunk_size // 2


@pytest.mark.parametrize("reopen", [False, True])
def test_pipelined_stream_does_not_wait_for_fifo_peers(tmp_path, reopen):
    script = textwrap.dedent("""
        import errno
        import fsspec
        import nfs4fs
        import os
        import sys
        from pathlib import Path

        root = Path(sys.argv[1])
        reopen = sys.argv[2] == "True"
        with fsspec.filesystem(
            "nfs4", backend="dummy", dummy_root=str(root),
            connection_pool_size=2, skip_instance_cache=True,
        ) as fs:
            source = root / "data"
            if reopen:
                fs.pipe_file("/data", b"abcdefgh")
            else:
                os.mkfifo(source)
            seen = []
            def receive(offset, data):
                seen.append((offset, data))
                if reopen and offset == 0:
                    fs.mv("/data", "/old")
                    os.mkfifo(source)
                    fs._client.reconnect()
            try:
                fs.read_stream_pipelined("/data", receive, chunk_size=4, max_in_flight=1)
            except OSError as exc:
                assert exc.errno == (errno.ESTALE if reopen else errno.EINVAL), exc
            else:
                raise AssertionError("the pipeline accepted a FIFO")
            assert seen == ([(0, b"abcd")] if reopen else [])
            assert not fs._client._fds
        """)
    result = subprocess.run(
        [sys.executable, "-c", script, str(tmp_path), str(reopen)],
        capture_output=True,
        text=True,
        timeout=5,
    )
    assert result.returncode == 0, result.stdout + result.stderr


@pytest.mark.parametrize("suffix", ["error", "unsupported", "eof"])
def test_pipelined_read_reports_undelivered_prefix(fs, monkeypatch, suffix):
    from nfs4fs._fs import _RawVfsiFile

    fs.pipe_file("/data", b"abcdefgh")
    calls = []
    primary = (
        NotImplementedError("unsupported suffix")
        if suffix == "unsupported"
        else PermissionError(errno.EACCES, "suffix rejected")
    )
    primary.failure_state = "unknown" if suffix == "unsupported" else "not_attempted"

    def read(_reader, offset, length):
        calls.append((offset, length))
        if len(calls) == 1:
            return b"ab"
        if suffix == "eof":
            return b""
        if suffix == "unsupported":
            primary.read_prefix = b"c"
            primary.read_offset = offset
        raise primary

    monkeypatch.setattr(_RawVfsiFile, "_pread_at", read)
    chunks = []
    with pytest.raises((OSError, NotImplementedError)) as caught:
        fs.read_stream_pipelined(
            "/data", lambda *chunk: chunks.append(chunk), workers=1, chunk_size=4
        )
    if suffix != "eof":
        assert caught.value is primary
        assert caught.value.failure_state == (
            "unknown" if suffix == "unsupported" else "failed"
        )
    assert caught.value.read_prefix == (b"abc" if suffix == "unsupported" else b"ab")
    assert caught.value.read_offset == 0
    assert caught.value.read_eof == (suffix == "eof")
    assert calls == [(0, 4), (2, 2)]
    assert chunks == []
    assert not fs._client._fds


@pytest.mark.parametrize("size", [-1, True, 1 << 64, 1.5])
def test_bad_pipeline_size_never_starts_reads(fs, monkeypatch, size):
    fs.pipe_file("/data", b"abcdefgh")
    original = fs._client.fstat
    monkeypatch.setattr(fs._client, "fstat", lambda fd: dict(original(fd), size=size))
    monkeypatch.setattr(fs._client, "pread", lambda *_: pytest.fail("unexpected read"))
    with pytest.raises(OSError) as caught:
        fs.read_stream_pipelined("/data", lambda *_: pytest.fail("unexpected chunk"))
    assert caught.value.errno == errno.EIO
    assert not fs._client._fds


def test_pipeline_close_during_short_read_preserves_prefix(fs, monkeypatch):
    fs.pipe_file("/data", b"abcdefgh")
    original = fs._client.pread

    def close_during_read(fd, length, offset):
        data = original(fd, 2, offset)
        fs.close()
        return data

    monkeypatch.setattr(fs._client, "pread", close_during_read)
    with pytest.raises(ValueError, match="closed") as caught:
        fs.read_stream_pipelined(
            "/data", lambda *_: pytest.fail("unexpected chunk"), workers=1, chunk_size=4
        )
    assert caught.value.read_prefix == b"ab"
    assert caught.value.read_offset == 0
    assert not fs._client._fds


def test_pipeline_only_opens_readers_with_in_flight_slots(fs, monkeypatch):
    fs.pipe_file("/data", b"abcdefghij")
    opened = []
    original = fs._client.open_many_independent

    def record(*args, **kwargs):
        descriptors = original(*args, **kwargs)
        opened.extend(descriptors)
        return descriptors

    monkeypatch.setattr(fs._client, "open_many_independent", record)
    chunks = []
    fs.read_stream_pipelined(
        "/data",
        lambda _, data: chunks.append(data),
        workers=3,
        chunk_size=2,
        max_in_flight=2,
    )
    assert len(opened) == 2
    assert b"".join(chunks) == b"abcdefghij"
