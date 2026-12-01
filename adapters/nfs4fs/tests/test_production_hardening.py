"""Resource, recovery, lifecycle, and concurrency regression tests."""

import builtins
import errno
import math
import os
import shutil
import subprocess
import sys
import threading
from concurrent.futures import ThreadPoolExecutor
from types import SimpleNamespace

import fsspec
import nfs4fs._fs as fs_module
import pytest
import vfsi_fsspec._fs as engine_module

from ._servers import nfs_reachable


def test_live_server_probe_selects_auth_sys_explicitly(monkeypatch):
    calls = []

    class ProbeClient:
        def __init__(self, host, **kwargs):
            calls.append((host, kwargs))

        def shutdown(self):
            pass

    monkeypatch.setattr(fs_module._native, "NfsClient", ProbeClient)
    nfs_reachable.cache_clear()
    try:
        assert nfs_reachable("probe.example", 1)
        assert calls == [("probe.example", {"minor_version": 1, "auth": "auth_sys"})]
    finally:
        nfs_reachable.cache_clear()


def _dummy(tmp_path, **kwargs):
    return fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path),
        skip_instance_cache=True,
        **kwargs,
    )


@pytest.mark.parametrize("name", ["connect_timeout", "request_timeout"])
@pytest.mark.parametrize("value", [0, -1, math.inf, math.nan, True])
def test_timeout_configuration_rejects_non_positive_or_non_finite(
    tmp_path, name, value
):
    with pytest.raises(ValueError, match=name):
        _dummy(tmp_path / "invalid", **{name: value})


@pytest.mark.parametrize(
    "name",
    [
        "read_all_max_total_bytes",
        "directory_max_entries",
        "directory_max_path_bytes",
        "walk_max_depth",
    ],
)
@pytest.mark.parametrize("value", [-1, 1.5, True])
def test_allocation_limit_configuration_rejects_invalid_values(tmp_path, name, value):
    with pytest.raises(ValueError, match=name):
        _dummy(tmp_path / "invalid-limit", **{name: value})


def test_read_all_limit_is_exposed_and_survives_reconnect(tmp_path):
    fs = _dummy(tmp_path / "read-limit", read_all_max_total_bytes=4)
    assert fs.read_all_max_total_bytes == 4
    fs.pipe({"/small": b"1234", "/large": b"12345"})

    assert fs.cat_file("/small") == b"1234"
    with pytest.raises(OSError) as exc_info:
        fs.cat_file("/large")
    assert exc_info.value.errno == errno.EFBIG

    fs._client.reconnect()
    with pytest.raises(OSError) as exc_info:
        fs.cat_file("/large")
    assert exc_info.value.errno == errno.EFBIG
    fs.close()


def test_read_limit_covers_raw_buffered_range_and_aggregate_apis(tmp_path):
    fs = _dummy(tmp_path / "all-read-limits", read_all_max_total_bytes=4)
    fs.pipe({"/first": b"123456", "/second": b"abc"})

    with fs.open("/first", "rb", cache_type="none") as file:
        file.seek(1)
        with pytest.raises(OSError) as exc_info:
            file.read()
        assert exc_info.value.errno == errno.EFBIG

    with fs.open("/first", "rb", cache_type="blockcache", block_size=2) as file:
        with pytest.raises(OSError) as exc_info:
            file.read(5)
        assert exc_info.value.errno == errno.EFBIG

    with fs.open("/first", "rb", cache_type="readahead", block_size=8) as file:
        assert file.read(1) == b"1"
        assert len(file.cache.cache) <= 4
        with pytest.raises(OSError) as exc_info:
            file.read(5)
        assert exc_info.value.errno == errno.EFBIG

    with pytest.raises(OSError) as exc_info:
        fs.cat_file("/first", 0, 5)
    assert exc_info.value.errno == errno.EFBIG
    with pytest.raises(OSError) as exc_info:
        fs.cat(["/first", "/second"])
    assert exc_info.value.errno == errno.EFBIG
    with pytest.raises(OSError) as exc_info:
        fs.cat_ranges(["/first", "/second"], [0, 0], [3, 3])
    assert exc_info.value.errno == errno.EFBIG
    fs.close()


def test_directory_entry_and_path_byte_limits_are_exposed(tmp_path):
    entry_limited = _dummy(tmp_path / "entry-limit", directory_max_entries=2)
    entry_limited.pipe({"/a": b"", "/b": b"", "/c": b""})
    with pytest.raises(OSError) as exc_info:
        entry_limited.ls("/")
    assert exc_info.value.errno == errno.EFBIG
    entry_limited.close()

    path_limited = _dummy(tmp_path / "path-limit", directory_max_path_bytes=2)
    path_limited.pipe_file("/long-name", b"")
    with pytest.raises(OSError) as exc_info:
        path_limited.ls("/")
    assert exc_info.value.errno == errno.EFBIG
    path_limited.close()


def test_walk_depth_limit_is_exposed(tmp_path):
    fs = _dummy(tmp_path / "walk-limit", walk_max_depth=1)
    fs.makedirs("/one/two", exist_ok=True)
    fs.pipe_file("/one/two/file", b"data")

    with pytest.raises(OSError) as exc_info:
        list(fs.walk("/"))
    assert exc_info.value.errno == errno.EFBIG
    with pytest.raises(OSError) as exc_info:
        fs.find("/")
    assert exc_info.value.errno == errno.EFBIG
    fs.close()


def test_per_call_maxdepth_stops_native_traversal_before_materialization(
    tmp_path, monkeypatch
):
    fs = _dummy(tmp_path / "shallow-walk", walk_max_depth=128)
    fs.makedirs("/one/two/three", exist_ok=True)
    fs.pipe_file("/one/two/three/file", b"data")
    calls = []
    original = fs._client.walk

    def recording_walk(root, sort=True, max_depth=None):
        calls.append(max_depth)
        return original(root, sort=sort, max_depth=max_depth)

    monkeypatch.setattr(fs._client, "walk", recording_walk)
    walked = list(fs.walk("/", maxdepth=2, topdown=False))
    assert [directory for directory, _, _ in walked] == ["/one", "/"]
    assert calls == [1]
    fs.close()


@pytest.mark.parametrize("cache_type", ["none", "readahead", "mmap"])
def test_failed_close_retains_descriptor_for_retry(tmp_path, monkeypatch, cache_type):
    fs = _dummy(tmp_path / "close-retry")
    fs.pipe_file("/file", b"data")
    file = fs.open("/file", "rb", cache_type=cache_type)
    assert file.read(1) == b"d"
    descriptor = file._fd
    original = fs._client.close
    attempts = 0

    def fail_once(fd):
        nonlocal attempts
        attempts += 1
        if attempts == 1:
            raise ConnectionError("injected close failure")
        return original(fd)

    monkeypatch.setattr(fs._client, "close", fail_once)
    with pytest.raises(ConnectionError, match="injected close failure"):
        file.close()
    assert not file.closed
    assert file._fd == descriptor
    assert file.read(1) == b"a"
    file.close()
    assert file.closed
    assert attempts == 2
    fs.close()


def test_authentication_configuration_is_validated_without_network(tmp_path):
    with pytest.raises(ValueError, match="auth must be explicitly set"):
        fs_module.Nfs4FileSystem(host="unused", skip_instance_cache=True)

    with pytest.raises(ValueError, match="auth must be explicitly set"):
        fs_module._native.NfsClient("unused")

    with pytest.raises(ValueError, match="NFS-only"):
        _dummy(tmp_path / "secure", auth="krb5i")
    with pytest.raises(ValueError, match="auth"):
        _dummy(tmp_path / "secure", auth="unknown")
    with pytest.raises(ValueError, match="service_principal requires"):
        fs_module.Nfs4FileSystem(
            host="unused",
            auth="auth_sys",
            service_principal="nfs@server.example",
            skip_instance_cache=True,
        )


def test_copy_larger_than_read_limit_uses_bounded_extents(tmp_path):
    fs = _dummy(tmp_path / "chunked-copy", read_all_max_total_bytes=4)
    payload = b"a" * (16 * 1024 * 1024) + b"tail"
    fs.pipe_file("/source", payload)
    fs.pipe_file("/destination", b"stale-data-that-must-be-truncated")

    fs.cp_file("/source", "/destination")

    assert fs.size("/destination") == len(payload)
    assert fs.cat_file("/destination", 0, 4) == b"aaaa"
    assert fs.cat_file("/destination", len(payload) - 4) == b"tail"
    fs.close()


@pytest.mark.parametrize("destination", ["/source", "/alias"])
def test_chunked_copy_rejects_same_file_and_preserves_contents(tmp_path, destination):
    root = tmp_path / "same-file-copy"
    fs = _dummy(root, read_all_max_total_bytes=4)
    payload = b"a" * (16 * 1024 * 1024) + b"tail"
    fs.pipe_file("/source", payload)
    if destination == "/alias":
        os.link(root / "source", root / "alias")

    with pytest.raises(shutil.SameFileError):
        fs.cp_file("/source", destination)

    assert fs.size("/source") == len(payload)
    assert fs.cat_file("/source", 0, 4) == b"aaaa"
    assert fs.cat_file("/source", len(payload) - 4) == b"tail"
    fs.close()


def test_bulk_writes_are_bounded_by_items_and_bytes(tmp_path):
    fs = _dummy(
        tmp_path / "bounded",
        batch_size=2,
        max_batch_bytes=7,
        transfer_chunk_size=4,
    )
    calls = []
    original = fs._client.write_many

    def recording_write_many(paths, values, truncate=True):
        calls.append((len(paths), sum(len(value) for value in values)))
        return original(paths, values, truncate)

    fs._client.write_many = recording_write_many
    fs.pipe({f"/f{i}": b"abc" for i in range(5)})
    assert calls == [(2, 6), (2, 6), (1, 3)]
    assert all(items <= 2 and size <= 7 for items, size in calls)

    chunks = []
    original_pwrite = fs._client.pwrite

    def recording_pwrite(fd, data, offset):
        chunks.append(len(data))
        return original_pwrite(fd, data, offset)

    fs._client.pwrite = recording_pwrite
    fs.pipe_file("/large", b"x" * 17)
    assert chunks == [4, 4, 4, 4, 1]
    fs.close()


def test_bulk_reads_are_bounded_by_items_and_bytes(tmp_path):
    fs = _dummy(
        tmp_path / "bounded-reads",
        batch_size=2,
        max_batch_bytes=7,
        transfer_chunk_size=4,
    )
    fs.pipe({f"/f{i}": b"abc" for i in range(5)})
    calls = []
    original = fs._client.read_all_many

    def recording_read_all_many(paths, max_total_bytes=None):
        calls.append(len(paths))
        if max_total_bytes is None:
            return original(paths)
        return original(paths, max_total_bytes)

    fs._client.read_all_many = recording_read_all_many
    result = fs.cat([f"/f{i}" for i in range(5)])
    assert result == {f"/f{i}": b"abc" for i in range(5)}
    assert calls == [2, 2, 1]

    range_calls = []
    original_ranges = fs._client.read_many

    def recording_read_many(paths, starts, ends):
        range_calls.append(len(paths))
        return original_ranges(paths, starts, ends)

    fs._client.read_many = recording_read_many
    ranges = fs.cat_ranges([f"/f{i}" for i in range(5)], 0, 3)
    assert ranges == [b"abc"] * 5
    assert range_calls == [2, 2, 1]

    fs.pipe_file("/large", b"x" * 17)
    calls.clear()
    assert fs.cat(["/large"]) == {"/large": b"x" * 17}
    assert calls == []
    fs.close()


def test_large_put_and_get_stream_in_bounded_chunks(tmp_path):
    fs = _dummy(
        tmp_path / "remote",
        max_batch_bytes=1024,
        transfer_chunk_size=257,
    )
    source = tmp_path / "source.bin"
    target = tmp_path / "target.bin"
    payload = os.urandom(4097)
    source.write_bytes(payload)

    writes = []
    original_pwrite = fs._client.pwrite

    def recording_pwrite(fd, data, offset):
        writes.append(len(data))
        return original_pwrite(fd, data, offset)

    fs._client.pwrite = recording_pwrite
    fs.put(str(source), "/large.bin")
    assert writes and max(writes) <= 257

    reads = []
    original_pread = fs._client.pread

    def recording_pread(fd, length, offset):
        reads.append(length)
        return original_pread(fd, length, offset)

    fs._client.pread = recording_pread
    fs.get("/large.bin", str(target))
    assert reads and max(reads) <= 257
    assert target.read_bytes() == payload
    fs.close()


def test_streaming_get_uses_read_limit_as_its_chunk_budget(tmp_path):
    fs = _dummy(
        tmp_path / "stream-read-limit",
        read_all_max_total_bytes=4,
        transfer_chunk_size=64,
    )
    payload = b"streamed-payload"
    fs.pipe_file("/large", payload)
    target = tmp_path / "streamed.bin"
    requests = []
    original = fs._client.pread

    def recording_pread(fd, length, offset):
        requests.append(length)
        return original(fd, length, offset)

    fs._client.pread = recording_pread
    fs.get("/large", str(target))
    assert target.read_bytes() == payload
    assert requests and max(requests) <= 4
    fs.close()


def test_transaction_spills_to_disk_and_cleans_staging_files(tmp_path):
    fs = _dummy(tmp_path / "transaction", transaction_spool_threshold=32)
    with fs.transaction:
        file = fs.open("/large.bin", "wb")
        file.write(b"x" * 128)
        assert file._spool._rolled
        file.close()
        assert not fs.exists("/large.bin")
    assert fs.cat_file("/large.bin") == b"x" * 128
    assert not any(".nfs4fs-txn-" in path for path in fs.find("/"))
    fs.close()


def test_create_mode_is_atomic_between_independent_clients(tmp_path):
    root = tmp_path / "exclusive"
    first = _dummy(root)
    second = _dummy(root)
    barrier = threading.Barrier(2)

    def create(fs, value):
        barrier.wait()
        try:
            fs.pipe_file("/winner", value, mode="create")
            return value
        except FileExistsError:
            return None

    with ThreadPoolExecutor(max_workers=2) as pool:
        results = list(pool.map(create, (first, second), (b"one", b"two")))
    winners = [value for value in results if value is not None]
    assert len(winners) == 1
    assert first.cat_file("/winner") == winners[0]
    first.close()
    second.close()


def test_close_releases_session_and_evicts_fsspec_cache(tmp_path):
    options = {"backend": "dummy", "dummy_root": str(tmp_path / "cache")}
    first = fsspec.filesystem("nfs4", **options)
    assert fsspec.filesystem("nfs4", **options) is first
    first.close()
    assert first.closed
    with pytest.raises(ValueError, match="closed"):
        first.exists("/anything")
    second = fsspec.filesystem("nfs4", **options)
    assert second is not first
    second.close()


def test_context_manager_closes_filesystem(tmp_path):
    fs = _dummy(tmp_path / "context")
    with fs as entered:
        assert entered is fs
        fs.pipe_file("/file", b"data")
    assert fs.closed


def test_pid_change_rebuilds_session_before_use(tmp_path, monkeypatch):
    fs = _dummy(tmp_path / "fork")
    starting_generation = fs._client.generation
    parent_pid = os.getpid()
    monkeypatch.setattr(engine_module.os, "getpid", lambda: parent_pid + 1)
    assert not fs.exists("/missing")
    assert fs._client.generation == starting_generation + 1
    fs.close()


@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires os.fork")
def test_inherited_filesystem_reconnects_in_child_without_harming_parent(tmp_path):
    # Fork in a fresh interpreter. Forking this long-lived pytest process after
    # RPC libraries have created helper threads is itself outside POSIX's safe
    # fork contract and can deadlock before nfs4fs gets control.
    code = r"""
import os
import signal
import sys
import threading
import fsspec
import nfs4fs

fs = fsspec.filesystem(
    "nfs4", backend="dummy", dummy_root=sys.argv[1], skip_instance_cache=True
)
fs.pipe_file("/file", b"from-parent")
read_fd, write_fd = os.pipe()
locked = threading.Event()
release = threading.Event()

def hold_cache_locks():
    with fs._dircache_lock, fs._persistent_cache_lock:
        locked.set()
        release.wait()

thread = threading.Thread(target=hold_cache_locks)
thread.start()
try:
    assert locked.wait(5)
    pid = os.fork()
    if pid == 0:
        signal.alarm(5)
        os.close(read_fd)
        try:
            assert fs.ls("/", detail=False) == ["nfs4:///file"]
            fs.pipe_file("/child", b"child")
            os.write(write_fd, fs.cat_file("/file"))
            fs.close()
        except BaseException:
            os._exit(1)
        os._exit(0)
    os.close(write_fd)
    assert os.read(read_fd, 64) == b"from-parent"
    _, status = os.waitpid(pid, 0)
    assert os.waitstatus_to_exitcode(status) == 0
finally:
    release.set()
    thread.join()
assert fs.cat_file("/file") == b"from-parent"
assert fs.cat_file("/child") == b"child"
fs.close()
"""
    subprocess.run(
        [sys.executable, "-c", code, str(tmp_path / "real-fork")],
        check=True,
        timeout=10,
    )


class _FakeNativeClient:
    instances = []
    fail_reads = True
    fail_writes = True

    def read_all_many(self, paths, max_total_bytes=None):
        pytest.fail("this recovery test must not read file contents")

    def __init__(self, *args):
        self.shutdown_calls = 0
        self.abandon_calls = 0
        self.read_calls = 0
        self.write_calls = 0
        type(self).instances.append(self)

    def shutdown(self):
        self.shutdown_calls += 1

    def _abandon_after_fork(self):
        self.abandon_calls += 1

    def exists_many(self, paths):
        self.read_calls += 1
        if type(self).fail_reads:
            type(self).fail_reads = False
            raise ConnectionError("injected read failure")
        return [False] * len(paths)

    def write_many(self, paths, values, truncate=True):
        self.write_calls += 1
        if type(self).fail_writes:
            type(self).fail_writes = False
            raise ConnectionError("injected ambiguous write failure")
        return [len(value) for value in values]


def test_safe_read_reconnects_once_but_mutation_is_never_replayed(
    tmp_path, monkeypatch
):
    _FakeNativeClient.instances = []
    _FakeNativeClient.fail_reads = True
    _FakeNativeClient.fail_writes = True
    monkeypatch.setattr(fs_module._native, "NfsClient", _FakeNativeClient)
    fs = fs_module.Nfs4FileSystem(
        backend="dummy", dummy_root=str(tmp_path), skip_instance_cache=True
    )

    assert not fs.exists("/missing")
    assert len(_FakeNativeClient.instances) == 2
    assert _FakeNativeClient.instances[0].shutdown_calls == 1

    with pytest.raises(ConnectionError, match="ambiguous write"):
        fs.pipe_file("/file", b"payload")
    assert len(_FakeNativeClient.instances) == 2
    assert _FakeNativeClient.instances[-1].write_calls == 1
    fs.close()


def test_auto_reconnect_can_be_disabled(tmp_path, monkeypatch):
    _FakeNativeClient.instances = []
    _FakeNativeClient.fail_reads = True
    monkeypatch.setattr(fs_module._native, "NfsClient", _FakeNativeClient)
    fs = fs_module.Nfs4FileSystem(
        backend="dummy",
        dummy_root=str(tmp_path),
        auto_reconnect=False,
        skip_instance_cache=True,
    )
    with pytest.raises(ConnectionError, match="injected read failure"):
        fs.exists("/missing")
    assert len(_FakeNativeClient.instances) == 1
    fs.close()


@pytest.mark.skipif(sys.platform != "linux", reason="requires a POSIX FIFO")
def test_blocking_native_call_releases_the_gil(tmp_path):
    """A blocked Rust open must not prevent another Python thread running."""
    root = tmp_path / "gil"
    root.mkdir()
    fifo = root / "fifo"
    os.mkfifo(fifo)
    fs = _dummy(root)
    writer = subprocess.Popen(
        [
            sys.executable,
            "-c",
            "import sys,time; time.sleep(.25); open(sys.argv[1], 'wb').close()",
            str(fifo),
        ]
    )
    stop = threading.Event()
    counter = [0]

    def spin():
        while not stop.is_set():
            counter[0] += 1

    thread = threading.Thread(target=spin)
    thread.start()
    try:
        fd = fs._client.open("/fifo", "rb")
        fs._client.close(fd)
    finally:
        stop.set()
        thread.join(timeout=2)
        writer.wait(timeout=2)
        fs.close()
    assert counter[0] > 100


def test_connection_pool_overlaps_independent_native_operations():
    barrier = threading.Barrier(2)

    class BlockingNative:
        def __init__(self, *args):
            pass

        def stat_many(self, paths):
            barrier.wait(timeout=2)
            return ([{"size": 0}], {})

        def shutdown(self):
            pass

    native_module = type("NativeModule", (), {"NfsClient": BlockingNative})
    pool = engine_module._ClientPool(native_module, (), size=2)
    with ThreadPoolExecutor(max_workers=2) as executor:
        futures = [executor.submit(pool.stat_many, [f"/file-{i}"]) for i in range(2)]
        assert [future.result(timeout=3) for future in futures] == [
            ([{"size": 0}], {}),
            ([{"size": 0}], {}),
        ]
    pool.shutdown()


def test_connection_pool_pins_descriptors_while_overlapping_reads():
    barrier = threading.Barrier(2)
    created = []

    class BlockingNative:
        def __init__(self, *args):
            self.identity = len(created)
            created.append(self)

        def open(self, path, mode):
            return 100 + self.identity

        def pread(self, fd, length, offset):
            assert fd == 100 + self.identity
            barrier.wait(timeout=2)
            return bytes([self.identity])

        def close(self, fd):
            assert fd == 100 + self.identity

        def shutdown(self):
            pass

    native_module = type("NativeModule", (), {"NfsClient": BlockingNative})
    pool = engine_module._ClientPool(native_module, (), size=2)
    descriptors = [pool.open(f"/file-{i}", "rb") for i in range(2)]
    with ThreadPoolExecutor(max_workers=2) as executor:
        futures = [executor.submit(pool.pread, fd, 1, 0) for fd in descriptors]
        assert {future.result(timeout=3) for future in futures} == {b"\x00", b"\x01"}
    for fd in descriptors:
        pool.close(fd)
    pool.shutdown()


def test_reconnect_of_one_pool_session_preserves_other_session_descriptors():
    created = []

    class FailingPathNative:
        def __init__(self, *args):
            self.identity = len(created)
            self.fail_stat = self.identity == 1
            self.shutdown_calls = 0
            self.writes = []
            created.append(self)

        def open(self, path, mode):
            return 100 + self.identity

        def stat_many(self, paths):
            if self.fail_stat:
                self.fail_stat = False
                raise ConnectionError("injected path failure")
            return ([{"size": 0}], {})

        def pwrite(self, fd, data, offset):
            self.writes.append((fd, bytes(data), offset))
            return len(data)

        def close(self, fd):
            pass

        def shutdown(self):
            self.shutdown_calls += 1

    native_module = type("NativeModule", (), {"NfsClient": FailingPathNative})
    pool = engine_module._ClientPool(native_module, (), size=2)
    descriptor = pool.open("/writer", "wb")

    assert pool.stat_many(["/path-op"]) == ([{"size": 0}], {})
    assert pool.descriptor_valid(descriptor)
    assert pool.pwrite(descriptor, b"safe", 0) == 4
    assert created[0].shutdown_calls == 0
    assert created[1].shutdown_calls == 1
    pool.close(descriptor)
    pool.shutdown()


def test_reconnect_waits_for_inflight_native_operation():
    entered = threading.Event()
    release = threading.Event()
    shutdown_called = threading.Event()

    class BlockingNative:
        def __init__(self, *args):
            self.identity = 0

        def stat_many(self, paths):
            entered.set()
            assert release.wait(timeout=3)
            return ([{"size": 0}], {})

        def shutdown(self):
            shutdown_called.set()

    native_module = type("NativeModule", (), {"NfsClient": BlockingNative})
    pool = engine_module._ClientPool(native_module, (), size=1)
    with ThreadPoolExecutor(max_workers=2) as executor:
        operation = executor.submit(pool.stat_many, ["/file"])
        assert entered.wait(timeout=2)
        reconnect = executor.submit(pool.reconnect)
        assert not shutdown_called.wait(timeout=0.1)
        release.set()
        assert operation.result(timeout=3) == ([{"size": 0}], {})
        reconnect.result(timeout=3)
    assert shutdown_called.is_set()
    pool.shutdown()


def test_concurrent_post_fork_recovery_rebuilds_each_session_once(monkeypatch):
    first_replacement_started = threading.Event()
    second_replacement_started = threading.Event()
    release_replacement = threading.Event()
    created = []
    created_lock = threading.Lock()

    class BlockingReconnectNative:
        def __init__(self, *args):
            with created_lock:
                self.identity = len(created)
                created.append(self)
            self.abandon_calls = 0
            if self.identity == 1:
                first_replacement_started.set()
                assert release_replacement.wait(timeout=3)
            elif self.identity > 1:
                second_replacement_started.set()
                assert release_replacement.wait(timeout=3)

        def _abandon_after_fork(self):
            self.abandon_calls += 1

        def shutdown(self):
            pass

    native_module = type("NativeModule", (), {"NfsClient": BlockingReconnectNative})
    pool = engine_module._ClientPool(native_module, (), size=1)
    parent_pid = os.getpid()
    monkeypatch.setattr(engine_module.os, "getpid", lambda: parent_pid + 1)
    try:
        with ThreadPoolExecutor(max_workers=2) as executor:
            first = executor.submit(pool.ensure_ready)
            assert first_replacement_started.wait(timeout=2)
            second = executor.submit(pool.ensure_ready)
            raced = second_replacement_started.wait(timeout=0.2)
            release_replacement.set()
            first.result(timeout=3)
            second.result(timeout=3)

        assert not raced, "post-fork recovery created clients concurrently"
        assert len(created) == 2
        assert created[0].abandon_calls == 1
    finally:
        release_replacement.set()
        pool.shutdown()


def test_writable_handle_is_never_reopened_after_reconnect(tmp_path):
    fs = _dummy(tmp_path / "writer-reconnect", connection_pool_size=2)
    writer = fs.open("/writer", "wb", cache_type="none")
    assert writer.write(b"abc") == 3

    fs._client.reconnect()
    with pytest.raises(ConnectionError, match="session reconnects"):
        writer.write(b"def")
    writer.close()

    assert fs.cat_file("/writer") == b"abc"
    fs.close()


def test_bracketed_export_path_with_two_leading_slashes(tmp_path):
    with _dummy(tmp_path / "bracketed-path") as fs:
        fs.makedirs("/[report]")
        fs.pipe_file("/[report]/file", b"report")
        assert fs.cat_file("//[report]/file") == b"report"


@pytest.mark.parametrize("symlinks", [False, True])
def test_paired_copy_keeps_repeated_destinations_in_order(tmp_path, symlinks):
    with _dummy(tmp_path / "repeated-copy", read_all_max_total_bytes=8) as fs:
        fs.pipe_file("/large", b"L" * 64)
        fs.pipe_file("/small", b"last")
        fs.copy(["/large", "/small"], ["/out", "/out"], symlinks=symlinks)
        assert fs.cat_file("/out") == b"last"


def test_expanded_copy_keeps_repeated_destinations_in_order(tmp_path):
    with _dummy(tmp_path / "flattened-copy", read_all_max_total_bytes=8) as fs:
        for directory in ("/a", "/b", "/out"):
            fs.mkdir(directory)
        fs.pipe_file("/a/file", b"L" * 64)
        fs.pipe_file("/b/file", b"last")
        fs.copy(["/a/file", "/b/file"], "/out/")
        assert fs.cat_file("/out/file") == b"last"


@pytest.mark.parametrize("error_type", [OSError, ValueError])
def test_append_reports_committed_bytes_when_cache_eviction_fails(tmp_path, error_type):
    class Cache:
        pass

    with _dummy(tmp_path / "append-eviction") as fs:
        fs.pipe_file("/file", b"prefix")
        with fs.open("/file", "ab", cache_type="none") as stream:
            calls = 0

            def invalidate(_cache, _paths, **_kwargs):
                nonlocal calls
                calls += 1
                if calls == 2:
                    raise error_type("injected eviction failure")

            cache = Cache()
            fs._register_persistent_cache(cache, invalidate)
            with pytest.raises(error_type, match="injected eviction failure") as exc:
                stream.write(b"suffix")
            assert exc.value.bytes_written == 6
            with pytest.raises(ConnectionError, match="write handle is unusable"):
                stream.write(b"suffix")
        assert fs.cat_file("/file") == b"prefixsuffix"


@pytest.mark.parametrize("symlinks", [False, True])
def test_paired_copy_preserves_buffered_source_alias(tmp_path, symlinks):
    root = tmp_path / "alias-source"
    with _dummy(root) as fs:
        fs.pipe_file("/source", b"new")
        fs.pipe_file("/middle", b"old")
        os.link(root / "middle", root / "alias")
        fs.copy(["/source", "/alias"], ["/middle", "/out"], symlinks=symlinks)
        assert fs.cat_file("/middle") == b"new"
        assert fs.cat_file("/out") == b"old"


@pytest.mark.parametrize("link", ["hardlink", "symlink"])
def test_paired_copy_keeps_aliased_destinations_in_order(tmp_path, link):
    root = tmp_path / "alias-destination"
    with _dummy(root, read_all_max_total_bytes=8) as fs:
        fs.pipe_file("/large", b"L" * 64)
        fs.pipe_file("/small", b"last")
        fs.pipe_file("/out", b"original")
        if link == "hardlink":
            os.link(root / "out", root / "alias")
        else:
            fs.symlink("out", "/alias")
        fs.copy(["/large", "/small"], ["/out", "/alias"], symlinks=True)
        assert fs.cat_file("/out") == b"last"
        assert fs.cat_file("/alias") == b"last"


@pytest.mark.parametrize("symlinks", [False, True])
@pytest.mark.parametrize("create_parent", [False, True])
def test_paired_copy_orders_new_destinations_under_aliased_parents(
    tmp_path, symlinks, create_parent
):
    root = tmp_path / "alias-parent"
    with _dummy(root, read_all_max_total_bytes=8, auto_mkdir=create_parent) as fs:
        fs.mkdir("/real")
        fs.symlink("real", "/alias")
        with (root / "large").open("wb") as file:
            file.truncate((16 << 20) + 1)
        fs.pipe_file("/small", b"last")
        leaf = "new/out" if create_parent else "out"
        fs.copy(
            ["/large", "/small"], [f"/alias/{leaf}", f"/real/{leaf}"], symlinks=symlinks
        )
        assert fs.cat_file(f"/real/{leaf}") == b"last"


@pytest.mark.parametrize("symlinks", [False, True])
def test_paired_copy_orders_dangling_destinations_with_one_target(tmp_path, symlinks):
    root = tmp_path / "dangling-alias"
    with _dummy(root, read_all_max_total_bytes=8) as fs:
        fs.symlink("target", "/left")
        fs.symlink("target", "/right")
        with (root / "large").open("wb") as file:
            file.truncate((16 << 20) + 1)
        fs.pipe_file("/small", b"last")
        fs.copy(["/large", "/small"], ["/left", "/right"], symlinks=symlinks)
        assert fs.cat_file("/target") == b"last"


def test_paired_copy_orders_alias_created_by_an_earlier_pair(tmp_path):
    with _dummy(tmp_path / "new-alias", read_all_max_total_bytes=8) as fs:
        fs.pipe_file("/existing", b"old")
        fs.pipe_file("/large", b"L" * 64)
        fs.pipe_file("/small", b"last")
        fs.symlink("existing", "/src-link")
        fs.copy(
            ["/src-link", "/large", "/small"],
            ["/new-link", "/new-link", "/existing"],
            symlinks=True,
        )
        assert fs.cat_file("/existing") == b"last"
        assert fs.readlink("/new-link") == "existing"


@pytest.mark.parametrize("auto_mkdir", [False, True])
def test_paired_copy_creates_link_before_writing_through_it(tmp_path, auto_mkdir):
    with _dummy(tmp_path / "new-directory-alias", auto_mkdir=auto_mkdir) as fs:
        fs.mkdir("/destination")
        fs.pipe_file("/small", b"data")
        fs.symlink("destination", "/source-link")

        fs.copy(
            ["/source-link", "/small"],
            ["/new-link", "/new-link/out"],
            symlinks=True,
        )

        assert fs.readlink("/new-link") == "destination"
        assert fs.cat_file("/destination/out") == b"data"


@pytest.mark.parametrize("prepend_link", [False, True])
def test_link_preserving_copy_does_not_split_an_ordinary_file_batch(
    tmp_path, prepend_link
):
    with _dummy(tmp_path / "ordinary-snapshot", batch_size=1) as fs:
        fs.pipe_file("/a", b"first")
        fs.pipe_file("/b", b"second")
        sources, destinations = ["/a", "/b"], ["/b", "/c"]
        if prepend_link:
            fs.symlink("a", "/source-link")
            sources.insert(0, "/source-link")
            destinations.insert(0, "/copied-link")

        fs.copy(sources, destinations, symlinks=True)

        assert fs.cat_file("/b") == b"first"
        assert fs.cat_file("/c") == b"second"
        if prepend_link:
            assert fs.readlink("/copied-link") == "a"


def test_paired_copy_reprobes_after_identity_batch_creates_link(tmp_path):
    root = tmp_path / "new-identity-alias"
    with _dummy(root, read_all_max_total_bytes=8) as fs:
        fs.pipe_file("/target", b"old")
        fs.pipe_file("/small", b"last")
        fs.symlink("pending", "/alias")
        fs.symlink("target", "/source-link")
        with (root / "large").open("wb") as file:
            file.truncate((16 << 20) + 1)
        fs.copy(
            ["/source-link", "/large", "/small"],
            ["/pending", "/alias", "/target"],
            symlinks=True,
        )
        assert fs.readlink("/pending") == "target"
        assert fs.cat_file("/target") == b"last"


def test_paired_copy_preserves_exceptions_from_callbacks(tmp_path):
    from fsspec.callbacks import Callback

    failure = OSError("callback failed")
    failure.index = 0

    class FailingCallback(Callback):
        def relative_update(self, inc=1):
            super().relative_update(inc)
            if self.value == 2:
                raise failure

    with _dummy(tmp_path / "copy-callback") as fs:
        fs.pipe_file("/first", b"first")
        fs.pipe_file("/second", b"second")
        with pytest.raises(OSError) as exc:
            fs.copy(["/first", "/second"], ["/out", "/out"], callback=FailingCallback())
        assert exc.value is failure
        assert failure.index == 0
        assert failure.filename is None


def test_append_can_retry_when_cache_preflight_fails(tmp_path):
    class Cache:
        pass

    with _dummy(tmp_path / "append-preflight") as fs:
        fs.pipe_file("/file", b"prefix")
        with fs.open("/file", "ab", cache_type="none") as stream:
            calls = 0

            def invalidate(_cache, _paths, **_kwargs):
                nonlocal calls
                calls += 1
                if calls == 1:
                    raise TimeoutError("injected preflight failure")

            cache = Cache()
            fs._register_persistent_cache(cache, invalidate)
            with pytest.raises(TimeoutError, match="injected preflight failure"):
                stream.write(b"suffix")
            assert stream.write(b"suffix") == 6
        assert fs.cat_file("/file") == b"prefixsuffix"


@pytest.mark.parametrize("port", [None, 2049])
def test_ipv6_url_uses_brackets_only_for_explicit_port(tmp_path, port):
    literal = "::1"
    authority = f"[{literal}]:{port}" if port is not None else f"[{literal}]"
    host = authority if port is not None else literal
    url = f"nfs4://{authority}/file"
    with _dummy(tmp_path / "ipv6", host=host) as fs:
        assert type(fs)._url_authority(url) == host
        fs.pipe_file("/file", b"ipv6")
        assert fs.cat_file(url) == b"ipv6"
        assert fs.cat_file(url.replace("::1", "0:0:0:0:0:0:0:1")) == b"ipv6"
        different_port = ":" + str(2048 if port is not None else 2049)
        with pytest.raises(ValueError, match="authority"):
            fs.cat_file(f"nfs4://[::1]{different_port}/file")


def test_ipv6_url_scope_remains_part_of_authority(tmp_path):
    with _dummy(tmp_path / "ipv6-scope", host="fe80::1%ScopeA") as fs:
        fs.pipe_file("/file", b"ipv6")
        escaped = "nfs4://[fe80:0:0:0:0:0:0:1%25ScopeA]/file"
        assert type(fs)._url_authority(escaped) == "fe80:0:0:0:0:0:0:1%ScopeA"
        assert fs.cat_file(escaped) == b"ipv6"
        assert fs.cat_file("nfs4://[fe80::1%ScopeA]/file") == b"ipv6"
        with pytest.raises(ValueError, match="authority"):
            fs.cat_file("nfs4://[fe80::1%scopea]/file")


def test_ipv6_url_accepts_raw_numeric_scope(tmp_path):
    with _dummy(tmp_path / "ipv6-numeric-scope", host="fe80::1%25") as fs:
        url = "nfs4://[fe80::1%25]/file"
        assert type(fs)._url_authority(url) == "fe80::1%25"
        fs.pipe_file("/file", b"ipv6")
        assert fs.cat_file(url) == b"ipv6"


def test_fsspec_url_to_fs_accepts_expanded_ipv6_literal(tmp_path):
    literal = "0:0:0:0:0:0:0:1"
    fs, path = fsspec.core.url_to_fs(
        f"nfs4://[{literal}]/file",
        backend="dummy",
        dummy_root=str(tmp_path),
        skip_instance_cache=True,
    )
    with fs:
        assert fs.host == literal
        assert path == "/file"


def test_instance_rejects_url_for_different_server(tmp_path):
    fs = _dummy(tmp_path / "url-authority", host="server-a")
    fs.pipe_file("/file", b"on server A")
    assert fs.cat_file("nfs4://server-a/file") == b"on server A"
    with pytest.raises(ValueError, match="authority"):
        fs.cat_file("nfs4://server-b/file")
    with pytest.raises(ValueError, match="authority"):
        fs.open("nfs4://server-b/file", "rb")
    with pytest.raises(ValueError, match="authority"):
        fs.glob("nfs4://server-b/*")
    with pytest.raises(ValueError, match="authority"):
        fs.copy("nfs4://server-b/file", "/copy")
    with pytest.raises(ValueError, match="authority"):
        fs.get("nfs4://server-b/file", str(tmp_path / "download"))
    cache = fsspec.filesystem(
        "blockcache",
        fs=fs,
        cache_storage=str(tmp_path / "cache"),
        skip_instance_cache=True,
    )
    with pytest.raises(ValueError, match="authority"):
        cache.cat_file("nfs4://server-b/file")
    fs.close()


def test_root_prefix_is_not_a_symlink_security_boundary(tmp_path):
    shared_root = tmp_path / "shared-export"
    base = _dummy(shared_root)
    base.pipe_file("/outside", b"outside scope")
    base.mkdir("/scope")
    scoped = _dummy(shared_root, root="scope")
    scoped.symlink("../outside", "/link")

    # A server resolves this link outside the client-side root prefix.
    assert scoped.cat_file("/link") == b"outside scope"
    assert "not a security boundary" in " ".join(
        engine_module.VfsiFileSystem.__doc__.split()
    )
    scoped.close()
    base.close()


def test_put_bounds_actual_local_read_after_size_changes(tmp_path, monkeypatch):
    fs = _dummy(tmp_path / "bounded-put", max_batch_bytes=4)
    source = tmp_path / "upload"
    source.write_bytes(b"12345678")
    original_stat = os.stat
    original_open = builtins.open

    def stale_stat(path, *args, **kwargs):
        result = original_stat(path, *args, **kwargs)
        if isinstance(path, int) or os.fspath(path) != str(source):
            return result
        fields = list(result)
        fields[6] = 1  # st_size
        return os.stat_result(fields)

    class BoundedReader:
        def __init__(self, file):
            self.file = file

        def close(self):
            return self.file.close()

        def fileno(self):
            return self.file.fileno()

        def read(self, size=-1):
            assert 0 < size <= fs.max_batch_bytes + 1
            return self.file.read(size)

    def checked_open(path, *args, **kwargs):
        file = original_open(path, *args, **kwargs)
        return BoundedReader(file) if os.fspath(path) == str(source) else file

    monkeypatch.setattr(os, "stat", stale_stat)
    monkeypatch.setattr(builtins, "open", checked_open)
    fs.put(str(source), "/uploaded")
    assert fs.cat_file("/uploaded") == b"12345678"
    fs.close()


def test_put_keeps_small_uploads_vectorized(tmp_path):
    fs = _dummy(tmp_path / "vectorized-put", max_batch_bytes=8, batch_size=4)
    source_a = tmp_path / "a"
    source_b = tmp_path / "b"
    source_a.write_bytes(b"abc")
    source_b.write_bytes(b"def")
    calls = []
    original = fs._client.write_many

    def recording_write_many(paths, values, truncate=True):
        calls.append((list(paths), [len(value) for value in values]))
        return original(paths, values, truncate)

    fs._client.write_many = recording_write_many
    fs.put([str(source_a), str(source_b)], ["/a", "/b"])
    assert calls == [(["/a", "/b"], [3, 3])]
    assert fs.cat(["/a", "/b"]) == {"/a": b"abc", "/b": b"def"}
    fs.close()


@pytest.mark.parametrize("operation", ["get", "put"])
def test_explicit_transfer_lists_reject_length_mismatch(tmp_path, operation):
    fs = _dummy(tmp_path / "mismatched-transfers")
    local_a = tmp_path / "a"
    local_b = tmp_path / "b"
    local_a.write_bytes(b"a")
    local_b.write_bytes(b"b")
    fs.pipe({"/a": b"remote-a", "/b": b"remote-b"})
    if operation == "get":
        with pytest.raises(ValueError, match="equal length"):
            fs.get(["/a", "/b"], [str(local_a)])
        assert local_a.read_bytes() == b"a"
    else:
        with pytest.raises(ValueError, match="equal length"):
            fs.put([str(local_a), str(local_b)], ["/a"])
        assert fs.cat_file("/a") == b"remote-a"
    fs.close()


def test_update_handle_truncate_keeps_original_inode_after_rename(tmp_path):
    fs = _dummy(tmp_path / "pinned-truncate")
    fs.pipe({"/original": b"abcdefgh", "/replacement": b"xyz"})
    with fs.open("/original", "r+b") as file:
        fs.mv("/original", "/moved")
        fs.mv("/replacement", "/original")
        file.truncate(3)
        assert file.read(3) == b"abc"
    assert fs.cat_file("/moved") == b"abc"
    assert fs.cat_file("/original") == b"xyz"
    fs.close()


def test_failed_descriptor_truncate_does_not_replay(tmp_path, monkeypatch):
    fs = _dummy(tmp_path / "ambiguous-truncate")
    fs.pipe_file("/file", b"abcdef")
    calls = []

    def ambiguous_truncate(fd, size):
        calls.append((fd, size))
        raise ConnectionError("injected transport failure")

    with fs.open("/file", "r+b") as file:
        monkeypatch.setattr(fs._client, "ftruncate", ambiguous_truncate)
        with pytest.raises(ConnectionError, match="injected"):
            file.truncate(2)
        with pytest.raises(ConnectionError, match="unusable"):
            file.truncate(2)
    assert len(calls) == 1
    fs.close()


def test_open_many_rejects_bad_sizes_before_truncating(tmp_path):
    fs = _dummy(tmp_path / "open-many-validation")
    fs.pipe_file("/existing", b"preserve me")
    request = SimpleNamespace(path="/existing", mode="wb")
    with pytest.raises(ValueError, match="sizes must have one entry"):
        fs.open_many([request], sizes=[])
    assert fs.cat_file("/existing") == b"preserve me"
    fs.close()


@pytest.mark.parametrize("stage", ["owner_lock", "native_shutdown"])
def test_filesystem_close_retries_interrupted_shutdown(tmp_path, monkeypatch, stage):
    fs = _dummy(tmp_path / "close-retry", connection_pool_size=2)
    pool = fs._client
    first, second = pool._clients
    lock = pool._client_locks[0]
    native = first._native
    attempts = 0
    cancellation = KeyboardInterrupt("session shutdown interrupted")

    def interrupt_once():
        nonlocal attempts
        attempts += 1
        if attempts == 1:
            raise cancellation

    class InterruptedLock:
        def __enter__(self):
            interrupt_once()
            return lock.__enter__()

        def __exit__(self, *args):
            return lock.__exit__(*args)

    def interrupt_native_shutdown():
        interrupt_once()
        native.shutdown()

    if stage == "owner_lock":
        monkeypatch.setattr(
            pool, "_client_locks", [InterruptedLock(), pool._client_locks[1]]
        )
    else:
        first._session = first._session._replace(
            native=SimpleNamespace(shutdown=interrupt_native_shutdown)
        )

    with pytest.raises(KeyboardInterrupt) as caught:
        fs.close()
    assert caught.value is cancellation
    assert fs.closed
    assert not first.closed
    assert second.closed
    with pytest.raises(ValueError, match="filesystem is closed"):
        fs.info("/")

    fs.close()
    fs.close()
    assert first.closed
    assert attempts == 2


@pytest.mark.parametrize("operation", ["open", "open_many", "open_many_independent"])
def test_shutdown_rejects_inflight_open_registration(operation):
    entered = threading.Event()
    release = threading.Event()
    registry_cleared = threading.Event()
    shutdown_called = threading.Event()

    class BlockingNative:
        def __init__(self, *args):
            pass

        def open(self, *args, **kwargs):
            entered.set()
            assert release.wait(timeout=5)
            return 17

        def open_many(self, paths, modes):
            return [self.open() for _ in paths]

        def close(self, fd):
            assert fd == 17

        def shutdown(self):
            shutdown_called.set()

    class ObservedDescriptors(dict):
        def clear(self):
            super().clear()
            registry_cleared.set()

    native_module = SimpleNamespace(NfsClient=BlockingNative)
    pool = engine_module._ClientPool(native_module, (), size=1)
    pool._fds = ObservedDescriptors()
    args = ("/file", "rb") if operation == "open" else (["/file"], ["rb"])
    try:
        with ThreadPoolExecutor(max_workers=2) as executor:
            opening = executor.submit(getattr(pool, operation), *args)
            try:
                assert entered.wait(timeout=3)
                closing = executor.submit(pool.shutdown)
                assert registry_cleared.wait(timeout=3)
                assert pool.closed
                assert not shutdown_called.is_set()
            finally:
                release.set()
            closing.result(timeout=5)
            with pytest.raises(ValueError, match="filesystem is closed"):
                opening.result(timeout=5)
        assert shutdown_called.is_set()
        assert not pool._fds
        assert not pool._deferred_close
    finally:
        release.set()
        pool.shutdown()


@pytest.mark.parametrize("alias", ["path", "hardlink"])
@pytest.mark.parametrize("buffered_first", [False, True])
def test_mixed_size_copy_reads_both_sources_before_buffered_write(
    tmp_path, alias, buffered_first
):
    small = b"new"
    large = b"previous" * 3
    with _dummy(tmp_path / "mixed-copy", read_all_max_total_bytes=8) as fs:
        fs.pipe_file("/small", small)
        fs.pipe_file("/middle", large)
        destination = "/middle"
        if alias == "hardlink":
            destination = "/alias"
            fs.hardlink("/middle", destination)
        pairs = [("/small", destination), ("/middle", "/out")]
        if not buffered_first:
            pairs.reverse()
        sources, destinations = zip(*pairs)
        fs.copy(sources, destinations)
        assert fs.cat_file("/middle") == small
        assert (tmp_path / "mixed-copy" / "out").read_bytes() == large


@pytest.mark.parametrize("limit", [8, 128])
@pytest.mark.parametrize("alias", ["path", "hardlink", "symlink"])
@pytest.mark.parametrize("preserve_links", [False, True])
def test_paired_copy_prepares_aliased_source_parent_before_writes(
    tmp_path, limit, alias, preserve_links
):
    root = tmp_path / "aliased-upload"
    previous = b"old" * 9
    with _dummy(root, read_all_max_total_bytes=limit, auto_mkdir=True) as fs:
        fs.pipe_file("/small", b"new")
        fs.pipe_file("/middle", previous)
        fs.pipe_file("/independent", b"good")
        destination = "/middle"
        if alias == "hardlink":
            destination = "/alias"
            fs.hardlink("/middle", destination)
        elif alias == "symlink":
            destination = "/alias"
            fs.symlink("middle", destination)
        fs.copy(
            ["/small", "/middle", "/independent"],
            [destination, "/missing/backup", "/other"],
            symlinks=preserve_links,
        )
        assert (root / "missing/backup").read_bytes() == previous
        assert fs.cat_file("/middle") == b"new"
        assert fs.cat_file("/other") == b"good"


@pytest.mark.parametrize("indirect", [False, True])
def test_paired_copy_does_not_retry_a_missing_source_created_by_sibling(
    dummy_fs, indirect
):
    fs = dummy_fs
    fs.auto_mkdir = True
    fs.pipe_file("/new", b"new")
    source = "/stage"
    if indirect:
        source = "/alias"
        fs.symlink("stage", source)
    with pytest.raises(FileNotFoundError) as caught:
        fs.copy(["/new", source], ["/stage", "/out/result"])
    assert caught.value.index == 1
    assert not fs.exists("/out")
    assert fs.cat_file("/stage") == b"new"


@pytest.mark.parametrize(
    "names",
    [
        ("MiXeD", "mixed"),
        ("CAFÉ", "cafe\u0301"),
        ("same\u034f", "same"),
        ("same\u2064", "same"),
        ("a\u0315\u0300", "a\u0300\u0315"),
    ],
)
def test_paired_copy_preserves_order_for_case_equivalent_new_destinations(
    tmp_path, monkeypatch, names
):
    from unicodedata import normalize

    root = tmp_path / "casefold-copy"
    with _dummy(root, read_all_max_total_bytes=8) as fs:
        fs.mkdir("/out")
        fs.pipe_file("/small", b"first")
        payload = b"last" * 10
        fs.pipe_file("/large", payload)
        native = fs._client.copy_many
        calls = []

        def normalize_destination(path):
            path = path.replace("\u034f", "").replace("\u2064", "")
            return normalize("NFD", path.casefold())

        def casefold_copy(pairs):
            calls.append(pairs)
            return native([(src, normalize_destination(dst)) for src, dst in pairs])

        monkeypatch.setattr(fs._client, "copy_many", casefold_copy)
        monkeypatch.setattr(fs, "_native_has_casefold_probe", True)
        monkeypatch.setattr(
            fs._client, "_directory_ignores_case", lambda path: path == "/out"
        )
        first, second = [f"/out/{name}" for name in names]
        fs.copy(["/small", "/large"], [first, second])
        assert calls == [[("/small", first)], [("/large", second)]]
        assert (
            root / normalize_destination(second).lstrip("/")
        ).read_bytes() == payload


@pytest.mark.parametrize("preserve_links", [False, True])
def test_casefold_ordering_does_not_reopen_initially_missing_source(
    dummy_fs, preserve_links
):
    fs = dummy_fs
    fs.mkdir("/out")
    fs.pipe_file("/source", b"new")
    with pytest.raises(FileNotFoundError) as caught:
        fs.copy(
            ["/source", "/out/MiXeD"],
            ["/out/MiXeD", "/out/mixed"],
            symlinks=preserve_links,
        )
    assert caught.value.index == 1
    assert fs.cat_file("/out/MiXeD") == b"new"
    assert not fs.exists("/out/mixed")


@pytest.mark.parametrize("operation", ["copy", "append"])
def test_unknown_nfs_case_policy_rejects_ambiguous_destinations(
    dummy_fs, monkeypatch, operation
):
    fs = dummy_fs
    fs.mkdir("/out")
    fs.pipe_file("/source", b"source")

    def missing_case_policy(path):
        raise NotImplementedError("server did not report case sensitivity")

    monkeypatch.setattr(fs, "backend", "nfs")
    monkeypatch.setattr(fs._client, "_directory_ignores_case", missing_case_policy)
    with pytest.raises(
        NotImplementedError, match="did not report case sensitivity"
    ) as rejected:
        if operation == "copy":
            fs.copy(["/source", "/source"], ["/out/NEW", "/out/new"])
        else:
            with fs.transaction:
                with fs.open("/out/NEW", "ab") as first:
                    first.write(b"first")
                with fs.open("/out/new", "ab") as second:
                    second.write(b"second")
    if operation == "copy":
        assert rejected.value.index == 0
    assert not fs.ls("/out")
    assert fs.cat_file("/source") == b"source"


@pytest.mark.parametrize("missing_source", [False, True])
def test_copy_does_not_probe_case_policy_for_independent_destinations(
    dummy_fs, monkeypatch, missing_source
):
    fs = dummy_fs
    fs.mkdir("/left")
    fs.mkdir("/right")
    fs.pipe_file("/source", b"source")

    def unexpected_probe(path):
        pytest.fail(f"independent copies queried case sensitivity for {path}")

    monkeypatch.setattr(fs, "backend", "nfs")
    monkeypatch.setattr(fs._client, "_directory_ignores_case", unexpected_probe)
    second_source = "/absent" if missing_source else "/source"
    second_destination = "/left/new" if missing_source else "/right/new"
    fs.copy(
        ["/source", second_source], ["/left/NEW", second_destination], on_error="ignore"
    )
    assert fs.cat_file("/left/NEW") == b"source"
    if missing_source:
        assert not fs.exists(second_destination)
    else:
        assert fs.cat_file(second_destination) == b"source"


@pytest.mark.parametrize("preserve_links", [False, True])
@pytest.mark.parametrize("on_error", ["ignore", "raise"])
def test_copy_skips_fifo_before_probing_nfs_case_policy(
    dummy_fs, tmp_path, monkeypatch, preserve_links, on_error
):
    fs = dummy_fs
    fs.mkdir("/out")
    fs.pipe_file("/source", b"payload")
    os.mkfifo(tmp_path / "root" / "fifo")
    probes = []

    def missing_case_policy(path):
        probes.append(path)
        raise NotImplementedError("server did not report case sensitivity")

    monkeypatch.setattr(fs, "backend", "nfs")
    monkeypatch.setattr(fs._client, "_directory_ignores_case", missing_case_policy)

    def copy():
        fs.copy(
            ["/source", "/fifo"],
            ["/out/NEW", "/out/new"],
            symlinks=preserve_links,
            on_error=on_error,
        )

    if on_error == "raise":
        with pytest.raises(FileNotFoundError) as caught:
            copy()
        assert caught.value.index == 1
    else:
        copy()
    assert not probes
    assert fs.cat_file("/out/NEW") == b"payload"
    assert not fs.exists("/out/new")


@pytest.mark.parametrize("source_kind", ["directory", "not-a-directory"])
@pytest.mark.parametrize("on_error", ["ignore", "raise"])
def test_copy_leaves_native_source_errors_in_charge_of_rejected_pairs(
    dummy_fs, monkeypatch, source_kind, on_error
):
    fs = dummy_fs
    fs.mkdir("/out")
    fs.pipe_file("/source", b"source")
    if source_kind == "directory":
        fs.mkdir("/directory")
        invalid_source = "/directory"
        expected = IsADirectoryError
    else:
        invalid_source = "/source/child"
        expected = NotADirectoryError

    def unexpected_case_probe(path):
        pytest.fail(f"rejected source probed case sensitivity for {path}")

    monkeypatch.setattr(fs, "backend", "nfs")
    monkeypatch.setattr(fs._client, "_directory_ignores_case", unexpected_case_probe)
    callback = fsspec.callbacks.Callback()

    def copy():
        fs.copy(
            ["/source", invalid_source],
            ["/out/NEW", "/out/new"],
            on_error=on_error,
            callback=callback,
        )

    if on_error == "raise":
        with pytest.raises(expected) as caught:
            copy()
        assert caught.value.index == 1
    else:
        copy()
    assert callback.size == callback.value == 2
    assert fs.cat_file("/out/NEW") == b"source"
    assert not fs.exists("/out/new")


@pytest.mark.parametrize("alias", ["hardlink", "symlink"])
def test_ignored_source_does_not_split_buffered_copies_at_existing_alias(
    dummy_fs, tmp_path, alias
):
    fs = dummy_fs
    fs.pipe({"/source": b"new", "/middle": b"old"})
    getattr(fs, alias)("/middle", "/alias")
    os.mkfifo(tmp_path / "root" / "fifo")
    callback = fsspec.callbacks.Callback()
    fs.copy(
        ["/source", "/fifo", "/middle"],
        ["/middle", "/alias", "/observed"],
        on_error="ignore",
        callback=callback,
    )
    assert callback.size == callback.value == 3
    assert fs.cat_file("/middle") == b"new"
    assert fs.cat_file("/observed") == b"old"


@pytest.mark.parametrize("initially_fifo", [False, True])
def test_copy_rechecks_case_policy_after_source_becomes_viable_in_later_wave(
    dummy_fs, tmp_path, monkeypatch, initially_fifo
):
    fs = dummy_fs
    fs.mkdir("/out")
    fs.pipe({"/source": b"source", "/existing": b"old"})
    fs.hardlink("/existing", "/alias")
    first_destination = "/created"
    if initially_fifo:
        root = tmp_path / "root"
        os.mkfifo(root / "created")
        first_destination = "/replacement"
        native_copy = fs._client.copy_many

        def replace_fifo_after_copy(pairs):
            outcomes = native_copy(pairs)
            if ("/source", first_destination) in pairs:
                (root / "replacement").replace(root / "created")
            return outcomes

        monkeypatch.setattr(fs._client, "copy_many", replace_fifo_after_copy)

    def missing_case_policy(path):
        raise NotImplementedError("server did not report case sensitivity")

    monkeypatch.setattr(fs, "backend", "nfs")
    monkeypatch.setattr(fs._client, "_directory_ignores_case", missing_case_policy)
    with pytest.raises(
        NotImplementedError, match="did not report case sensitivity"
    ) as rejected:
        fs.copy(
            ["/source", "/source", "/source", "/created", "/source"],
            [first_destination, "/existing", "/alias", "/out/NEW", "/out/new"],
        )
    assert rejected.value.index == 3
    assert fs.cat_file("/created") == b"source"
    assert not fs.ls("/out")


def test_case_sensitive_destination_spellings_preserve_buffered_sources(dummy_fs):
    fs = dummy_fs
    fs.mkdir("/out")
    fs.pipe({"/new": b"new", "/middle": b"old", "/unrelated": b"x"})
    fs.copy(
        ["/new", "/unrelated", "/middle"],
        ["/middle", "/out/NAME", "/out/name"],
    )
    assert fs.cat_file("/middle") == b"new"
    assert fs.cat_file("/out/NAME") == b"x"
    assert fs.cat_file("/out/name") == b"old"


@pytest.mark.parametrize(
    "first, second",
    [
        ("/out/missing/MiXeD", "/out/missing/mixed"),
        ("/out/MISSING/MiXeD", "/out/missing/mixed"),
        ("/out/MISSING/mixed", "/out/missing/mixed"),
    ],
)
def test_case_equivalent_copy_destinations_inherit_auto_created_parent_policy(
    tmp_path, monkeypatch, first, second
):
    root = tmp_path / "casefold-missing-parent"
    with _dummy(root, read_all_max_total_bytes=8, auto_mkdir=True) as fs:
        fs.mkdir("/out")
        fs.pipe_file("/small", b"first")
        payload = b"last" * 10
        fs.pipe_file("/large", payload)
        native = fs._client.copy_many

        def casefold_copy(pairs):
            return native([(src, dst.lower()) for src, dst in pairs])

        def case_insensitive(path):
            if not fs.exists(path):
                raise FileNotFoundError(errno.ENOENT, "missing parent", path)
            return path == "/out" or path.startswith("/out/")

        ensure_dirs = fs._ensure_dirs

        def casefold_ensure_dirs(paths, *args, **kwargs):
            return ensure_dirs([path.lower() for path in paths], *args, **kwargs)

        monkeypatch.setattr(fs._client, "copy_many", casefold_copy)
        monkeypatch.setattr(fs._client, "_directory_ignores_case", case_insensitive)
        monkeypatch.setattr(fs, "_ensure_dirs", casefold_ensure_dirs)
        fs.copy(["/small", "/large"], [first, second])
        assert (root / "out/missing/mixed").read_bytes() == payload


def test_invalid_utf8_spellings_are_opaque_in_casefold_ordering(dummy_fs, monkeypatch):
    fs = dummy_fs
    fs.mkdir("/out")
    fs.pipe({"/new": b"new", "/middle": b"old", "/unrelated": b"x"})
    monkeypatch.setattr(fs._client, "_directory_ignores_case", lambda path: True)
    upper = os.fsdecode(b"/out/NAME\xff")
    lower = os.fsdecode(b"/out/name\xff")
    fs.copy(["/new", "/unrelated", "/middle"], ["/middle", upper, lower])
    assert fs.cat_file(lower) == b"old"
    assert fs.cat_file(upper) == b"x"


@pytest.mark.parametrize(
    "first, second",
    [
        ("same\u1806", "same"),
        ("α\u0345\u0301", "α\u0301\u0345"),
        ("a\u0315\u034f\u0300", "a\u0300\u0315"),
        ("\ua7c7", "\ua7c8"),
    ],
)
def test_ext4_distinct_unicode_spellings_preserve_casefold_source_snapshot(
    dummy_fs, monkeypatch, first, second
):
    fs = dummy_fs
    fs.mkdir("/out")
    fs.pipe({"/new": b"new", "/middle": b"old", "/unrelated": b"x"})
    monkeypatch.setattr(fs._client, "_directory_ignores_case", lambda path: True)
    distinct = f"/out/{first}"
    destination = f"/out/{second}"
    fs.copy(["/new", "/unrelated", "/middle"], ["/middle", distinct, destination])
    assert fs.cat_file(distinct) == b"x"
    assert fs.cat_file(destination) == b"old"


def test_nfs_casefold_copy_uses_protocol_mapping_without_normalizing():
    from vfsi_fsspec._fs import _casefold_copy_name

    assert _casefold_copy_name("SoFT\u00ad", linux=False) == "soft"
    assert _casefold_copy_name("CAFÉ", linux=False) == "café"
    assert _casefold_copy_name("CAFE\u0301", linux=False) == "cafe\u0301"


@pytest.mark.parametrize("alias", ["same", "parent", "hardlink", "dangling"])
def test_mixed_size_copy_replaces_full_shared_destination(tmp_path, alias):
    with _dummy(tmp_path / "size-copy", read_all_max_total_bytes=8) as fs:
        extent = 16 << 20
        with fs.open("/large", "wb") as file:
            file.truncate(extent + 1)
        fs.pipe_file("/small", b"last")
        if alias == "parent":
            fs.mkdir("/dest")
            fs.symlink("/dest", "/through")
            paths = ["/dest/file", "/through/file"]
        elif alias == "hardlink":
            fs.pipe_file("/out", b"original")
            fs.hardlink("/out", "/other")
            paths = ["/out", "/other"]
        elif alias == "dangling":
            fs.symlink("/out", "/left")
            fs.symlink("/out", "/right")
            paths = ["/left", "/right"]
        else:
            paths = ["/out", "/out"]
        fs.copy(["/large", "/small"], paths)
        assert fs.info(paths[1])["size"] == 4
        assert fs.cat_file(paths[1]) == b"last"


def test_mixed_size_copy_retains_buffered_source_snapshot(tmp_path):
    with _dummy(tmp_path / "copy-snapshot", read_all_max_total_bytes=64) as fs:
        with fs.open("/large", "wb") as file:
            file.truncate((16 << 20) + 1)
        fs.pipe({"/small": b"last", "/target": b"original"})
        fs.copy(
            ["/small", "/target", "/large"],
            ["/target", "/observed", "/target"],
        )
        assert fs.info("/target")["size"] == (16 << 20) + 1
        assert fs.cat_file("/observed") == b"original"


def test_known_copy_failure_does_not_skip_other_destination_writes(tmp_path):
    with _dummy(tmp_path / "copy-siblings", read_all_max_total_bytes=64) as fs:
        size = (16 << 20) + 1
        with fs.open("/large", "wb") as file:
            file.truncate(size)
        fs.pipe_file("/small", b"independent")
        with pytest.raises(FileNotFoundError) as caught:
            fs.copy(
                ["/absent", "/large", "/small"],
                ["/target", "/target", "/observed"],
            )
        assert caught.value.index == 0
        assert fs.info("/target")["size"] == size
        assert fs.cat_file("/observed") == b"independent"


@pytest.mark.parametrize("vector", [False, True])
@pytest.mark.skipif(not hasattr(os, "mkfifo"), reason="requires FIFO support")
def test_native_interrupted_open_releases_unpublished_descriptors(tmp_path, vector):
    os.mkfifo(tmp_path / "fifo")
    code = """
import errno
import os
import signal
import sys
import threading
import time

from nfs4fs import Nfs4FileSystem

root, vector = sys.argv[1:]
fifo = os.path.join(root, "fifo")
main = threading.get_ident()
writer_opened = threading.Event()

def interrupt_open():
    time.sleep(0.1)
    signal.pthread_kill(main, signal.SIGINT)
    deadline = time.monotonic() + 2
    while True:
        try:
            fd = os.open(fifo, os.O_WRONLY | os.O_NONBLOCK)
        except OSError as error:
            if error.errno != errno.ENXIO or time.monotonic() >= deadline:
                raise
            time.sleep(0.01)
        else:
            os.close(fd)
            writer_opened.set()
            return

with Nfs4FileSystem(backend="dummy", dummy_root=root) as fs:
    native = fs._client._clients[0]._native

    def handle_interrupt(_signum, _frame):
        assert native.stat("/")["type"] == "directory"
        raise KeyboardInterrupt

    signal.signal(signal.SIGINT, handle_interrupt)
    writer = threading.Thread(target=interrupt_open, daemon=True)
    writer.start()
    try:
        if vector == "True":
            native.open_many(["/fifo"], ["rb"])
        else:
            native.open("/fifo", "rb")
    except KeyboardInterrupt:
        pass
    else:
        raise AssertionError("OPEN did not surface KeyboardInterrupt")
    writer.join(2)
    assert writer_opened.is_set()
    try:
        fd = os.open(fifo, os.O_WRONLY | os.O_NONBLOCK)
    except OSError as error:
        assert error.errno == errno.ENXIO
    else:
        os.close(fd)
        raise AssertionError("unpublished descriptor still owns the FIFO")
"""
    subprocess.run(
        [sys.executable, "-c", code, str(tmp_path), str(vector)],
        check=True,
        timeout=8,
    )
