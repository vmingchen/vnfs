"""Opt-in Linux cache tests against a private export with persistent handles."""

import os
import tempfile

import fsspec
import pytest
from fsspec.core import OpenFile
from nfs4fs import Nfs4FileSystem, _native

from ._servers import nfs_fixture_root


@pytest.fixture
def native_fs(nfs_parameters):
    host, minor = nfs_parameters
    with Nfs4FileSystem(
        host=host,
        auth="auth_sys",
        minor_version=minor,
        root=nfs_fixture_root("native"),
        cache_engine="native",
        skip_instance_cache=True,
    ) as fs:
        fs.mkdir("/", create_parents=True)
        try:
            yield fs
        finally:
            fs.rm("/", recursive=True)


@pytest.mark.skipif(
    not os.environ.get("VFSI_CACHE_TEST_DISK"),
    reason="requires a local disk cache and persistent NFS handles",
)
def test_native_sparse_cache(nfs_parameters):
    host, minor = nfs_parameters
    root = nfs_fixture_root("cache")
    with (
        tempfile.TemporaryDirectory(dir=os.environ["VFSI_CACHE_TEST_DISK"]) as d,
        Nfs4FileSystem(
            host=host,
            root=root,
            auth="auth_sys",
            minor_version=minor,
            connection_pool_size=2,
            cache_dir=d + "/cache",
            cache_max_bytes=1048576,
            skip_instance_cache=True,
        ) as fs,
    ):
        fs.mkdir("/", create_parents=True)
        try:
            for name in ("a", "b"):
                with fs.open(name, "wb") as f:
                    f.write(name.encode() * 8192)
            with fs.open("a", "rb", block_size=4096) as f:
                assert f.read(4096) == b"a" * 4096
            assert fs.data_cache_stats()["source_reads"] == 1
            files = fs.open_many([OpenFile(fs, name, mode="rb") for name in ("a", "b")])
            try:
                for name, f in zip((b"a", b"b"), files):
                    buf = bytearray(4096)
                    assert f.readinto(buf) == len(buf)
                    assert buf == name * 4096
                    f.seek(0)
                    assert f.read(1) == name
            finally:
                for f in files:
                    f.close()
            stats = fs.data_cache_stats()
            assert stats["source_reads"] == 2
            assert stats["hits"] >= 1
            assert stats["objects"] == 2
            assert stats["stored_bytes"] >= 8192
            assert stats["scan_bypasses"] == 0
            with fs.open("a", "rb", cache_type="none") as f:
                assert f.read(4096) == b"a" * 4096
            assert fs.data_cache_stats() == stats
            fs.invalidate_cache()
            assert fs.data_cache_stats() == stats
            fs.clear_data_cache("a")
            with fs.open("a", "rb") as f:
                assert f.read(4096) == b"a" * 4096
            assert fs.data_cache_stats()["source_reads"] == 3
            with fs.open("a", "wb", cache_type="none", write_buffering=True) as f:
                f.write(b"c" * 8192)
                f.flush()
            with fs.open("a", "rb") as f:
                assert f.read() == b"c" * 8192
            assert fs.cat("a") == b"c" * 8192
            assert fs.cat_ranges(["a", "b"], [0, 0], [1, 1]) == [b"c", b"b"]
            with fs.transaction:
                with fs.open("a", "wb") as f:
                    f.write(b"d" * 8192)
            with fs.open("a", "rb") as f:
                assert f.read() == b"d" * 8192
            with pytest.raises(ValueError, match="stack"):
                fsspec.filesystem("blockcache", fs=fs, cache_storage=d + "/persistent")
            fs.clear_data_cache()
            assert fs.data_cache_stats()["disk_bytes"] == 0
        finally:
            fs.rm("/", recursive=True)


@pytest.mark.skipif(
    not os.environ.get("VFSI_CACHE_TEST_DISK"),
    reason="requires a local disk cache and persistent NFS handles",
)
def test_native_store_owner_and_restart(nfs_parameters):
    host, minor = nfs_parameters
    with tempfile.TemporaryDirectory(dir=os.environ["VFSI_CACHE_TEST_DISK"]) as d:

        def connect():
            return Nfs4FileSystem(
                host=host,
                auth="auth_sys",
                minor_version=minor,
                cache_dir=d + "/cache",
                cache_max_bytes=1048576,
                skip_instance_cache=True,
            )

        with connect() as first, connect() as other:
            assert first.data_cache_stats()["busy_store"] == 0
            assert other.data_cache_stats()["busy_store"] == 1
        # Closed Python objects can outlive the pool and must drop the lock.
        with connect() as fresh:
            assert fresh.data_cache_stats()["busy_store"] == 0
            assert fresh.data_cache_stats()["disk_bytes"] == 0


@pytest.mark.skipif(
    not os.environ.get("VFSI_CACHE_TEST_DISK"), reason="needs disk storage"
)
@pytest.mark.parametrize("offset", [0, 701])
def test_native_group_aligned_fill_and_warm_reopen(nfs_parameters, offset):

    host, minor = nfs_parameters
    with (
        tempfile.TemporaryDirectory(dir=os.environ["VFSI_CACHE_TEST_DISK"]) as d,
        Nfs4FileSystem(
            host=host,
            minor_version=minor,
            auth="auth_sys",
            root=nfs_fixture_root("aligned"),
            cache_engine="native",
            cache_dir=d + "/store",
            cache_max_bytes=1 << 20,
            block_size=4096,
            skip_instance_cache=True,
        ) as fs,
    ):
        fs.mkdir("/", create_parents=True)
        try:
            payload = {
                f"/file-{i}": bytes([i]) + bytes(range(251)) * 50 for i in range(8)
            }
            fs.pipe(payload)
            for expected in [1, 0]:
                files = fs.open_many([OpenFile(fs, p, mode="rb") for p in payload])
                try:
                    _native.rpc_stats_py()
                    for f, data in zip(files, payload.values()):
                        f.seek(offset)
                        assert f.read(128) == data[offset : offset + 128]
                        f.seek(offset)
                        assert f.read(128) == data[offset : offset + 128]
                    assert _native.rpc_stats_py()[0] == expected
                    assert not files[0]._buffer_group._ranges
                finally:
                    fs.commit_many(files)
                assert fs.buffer_stats()["retained_bytes"] == 0
            stats = fs.data_cache_stats()
            assert stats["source_reads"] == 8
            assert stats["stored_bytes"] == 8 * 4096
            assert stats["hits"] == 8
            assert fs.buffer_stats()["group_hits"] == 14
            assert fs.buffer_stats()["hits"] == 16
        finally:
            fs.rm("/", recursive=True)


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache"), reason="native Linux reads"
)
def test_memory_lifetime_and_explicit_bypass(native_fs):
    fs = native_fs
    assert fs.cache_engine == "native"
    fs.pipe_file("/a", b"x" * 20000)
    with fs.open("/a", "rb", block_size=4096) as f:
        assert f.read(10) == b"x" * 10
        assert fs.buffer_stats()["retained_bytes"] == 4096
        fs.mv("/a", "/original")
        fs.pipe_file("/a", b"y" * 20000)
        f.seek(4100)
        assert f.read(1) == b"x"
    assert fs.buffer_stats()["retained_bytes"] == 0
    stats = fs.buffer_stats()
    with fs.open("/a", "rb", cache_type="none") as f:
        assert f.read(8) == b"y" * 8
    assert fs.buffer_stats() == stats
    with fs.open("/a", "rb") as f:
        assert f.read(8) == b"y" * 8
    assert fs.data_cache_stats() == {}


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache"), reason="native Linux reads"
)
def test_group_budgets_and_sibling_errors(native_fs, monkeypatch):
    fs = native_fs
    fs.block_size = 4096
    fs.max_batch_bytes = 8192
    paths = [f"/b{i}" for i in range(4)]
    for i, path in enumerate(paths):
        fs.pipe_file(path, bytes([i]) * 8192)
    files = fs.open_many([OpenFile(fs, p, mode="rb") for p in paths])
    original = fs._client.preadv
    calls = []

    def fail_once(fds, offsets, lengths):
        calls.append(list(lengths))
        results = list(original(fds, offsets, lengths))
        if len(calls) == 1:
            results[1] = PermissionError(13, "speculative read failed")
        return results

    monkeypatch.setattr(fs._client, "preadv", fail_once)
    try:
        for i, file in enumerate(files):
            assert file.read(128) == bytes([i]) * 128
            assert file._buffer_group._native_group.retained_bytes <= 8192
        assert calls == [[4096, 4096], [4096, 4096], [4096]]
    finally:
        fs.commit_many(files)
    assert fs.buffer_stats()["retained_bytes"] == 0


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache"), reason="native Linux reads"
)
def test_native_window_partial_error_preserves_cursor(native_fs, monkeypatch):
    fs = native_fs
    fs.pipe_file("/p", b"abcd" * 4096)
    with fs.open("/p", "rb", block_size=4096) as f:
        assert f.read(4090) == b"abcd" * 1022 + b"ab"

        def fail(start, end):
            assert start == 4096
            error = OSError(5, "suffix")
            error.read_offset = start
            error.read_prefix = b"ab"
            raise error

        monkeypatch.setattr(f, "_fetch_range", fail)
        with pytest.raises(OSError) as failure:
            f.read(10)
        assert f.tell() == 4090
        assert failure.value.read_offset == 4090
        assert failure.value.read_prefix == b"cdabcdab"


def test_engine_selection_and_limits(tmp_path):
    with pytest.raises(ValueError, match="cache_engine"):
        Nfs4FileSystem(auth="auth_sys", host="localhost", cache_engine="invalid")
    with pytest.raises(ValueError, match="cache_memory_bytes"):
        Nfs4FileSystem(auth="auth_sys", host="localhost", cache_memory_bytes=0)
    with pytest.raises(ValueError, match="native buffering"):
        Nfs4FileSystem(backend="dummy", dummy_root=tmp_path, cache_engine="native")
    with Nfs4FileSystem(
        backend="dummy", dummy_root=tmp_path, skip_instance_cache=True
    ) as fs:
        assert fs.cache_engine == "python"
        assert fs.buffer_stats() == {}


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache"), reason="native Linux reads"
)
def test_cancelled_batch_can_retry(native_fs, monkeypatch):
    fs = native_fs
    fs.pipe({"/a": b"a" * 8192, "/b": b"b" * 8192})
    files = fs.open_many([OpenFile(fs, p, mode="rb") for p in ["/a", "/b"]])

    def cancel(*args):
        raise KeyboardInterrupt()

    try:
        with monkeypatch.context() as patch:
            patch.setattr(fs._client, "preadv", cancel)
            with pytest.raises(KeyboardInterrupt):
                files[0].read(5)
        assert [f.tell() for f in files] == [0, 0]
        assert fs.buffer_stats()["retained_bytes"] == 0
        assert [f.read(5) for f in files] == [b"aaaaa", b"bbbbb"]
    finally:
        fs.commit_many(files)


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache"), reason="native Linux reads"
)
@pytest.mark.parametrize("engine", ["native", "python"])
def test_read_engine_pressure_and_reopen(nfs_parameters, engine):
    host, minor = nfs_parameters
    with Nfs4FileSystem(
        host=host,
        minor_version=minor,
        auth="auth_sys",
        root=nfs_fixture_root("pressure"),
        cache_engine=engine,
        cache_memory_bytes=4096,
        block_size=4096,
        skip_instance_cache=True,
    ) as fs:
        fs.mkdir("/", create_parents=True)
        try:
            fs.pipe({"/a": b"a" * 16384, "/b": b"b" * 16384})
            with fs.open("/a", "rb") as a, fs.open("/b", "rb") as b:
                for f, byte in [(a, b"a"), (b, b"b")]:
                    assert f.read(128) == byte * 128
                    assert f.read(4096) == byte * 4096
                    assert fs.buffer_stats().get("retained_bytes", 0) <= 4096
                if engine == "native":
                    assert fs.buffer_stats()["pressure"] > 0
                else:
                    assert fs.buffer_stats() == {}
            fs.pipe_file("/a", b"c" * 16384)
            with fs.open("/a", "rb") as a:
                assert a.read() == b"c" * 16384
                if engine == "native":
                    assert a.cache.window is None
        finally:
            fs.rm("/", recursive=True)


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache"), reason="native Linux reads"
)
def test_fork_hook_discards_windows_and_group_prefetch(native_fs):
    # Exercise the child hook in isolation. Sharing an open NFS descriptor
    # across a real fork with RPC helper threads is unsupported.
    fs = native_fs
    fs.pipe({"/a": b"a" * 8192, "/b": b"b" * 8192})
    files = fs.open_many([OpenFile(fs, p, mode="rb") for p in ["/a", "/b"]])
    try:
        assert files[0].read(1) == b"a"
        assert fs.buffer_stats()["retained_bytes"] == 16384
        group = files[0]._buffer_group
        assert group._native_group.retained_bytes == 8192
        fs._client._reset_locks_after_fork()
        assert fs.buffer_stats()["retained_bytes"] == 0
        assert group._native_group.retained_bytes == 0
        assert files[0].read(1) == b"a"
        assert fs.buffer_stats()["misses"] == 1
        assert files[1].read(1) == b"b"
    finally:
        fs.commit_many(files)


@pytest.mark.parametrize("engine", ["python", "native"])
def test_lru_and_listing_parity(nfs_parameters, engine):
    if engine == "native" and not hasattr(_native, "NativeMemoryCache"):
        pytest.skip("native Linux reads")
    host, minor = nfs_parameters
    options = {} if engine == "python" else {"cache_engine": engine}
    with Nfs4FileSystem(
        host=host,
        auth="auth_sys",
        minor_version=minor,
        root=nfs_fixture_root("lru"),
        skip_instance_cache=True,
        cache_type="blockcache",
        block_size=4096,
        cache_options={"maxblocks": 2},
        use_listings_cache=True,
        max_paths=2,
        **options,
    ) as fs:
        assert fs.cache_engine == engine
        fs.mkdir("/", create_parents=True)
        try:
            payload = bytes(range(251)) * 57
            fs.pipe({"/a": payload, "/b": payload[::-1]})
            infos = fs.ls("/", detail=True)
            infos[0]["size"] = 0
            assert fs.ls("/", detail=True)[0]["size"] == len(payload)
            fs.pipe_file("/new", b"x")
            assert "nfs4:///new" in fs.ls("/", detail=False)
            with fs.open("/a", "rb") as f:
                for offset in [0, 4096, 0, 8192, 0, 4096, 12288, 4089]:
                    f.seek(offset)
                    assert f.read(128) == payload[offset : offset + 128]
                if engine == "native":
                    assert f.cache.cache_info().currsize == 2
                    assert fs.buffer_stats()["hits"] == 2
                    assert fs.buffer_stats()["retained_bytes"] == 8192
            assert fs.buffer_stats().get("retained_bytes", 0) == 0
            files = fs.open_many([OpenFile(fs, p, mode="rb") for p in ["/a", "/b"]])
            try:
                _native.rpc_stats_py()
                for f, expected in zip(files, [payload, payload[::-1]]):
                    assert f.read(7) == expected[:7]
                assert _native.rpc_stats_py()[0] == 1
                for f, expected in zip(files, [payload, payload[::-1]]):
                    assert f.read() == expected[7:]
                if engine == "native":
                    assert fs.buffer_stats()["group_hits"] >= 1
            finally:
                fs.commit_many(files)
            fs.invalidate_cache("/")
            assert not fs.dircache
        finally:
            fs.rm("/", recursive=True)


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache"), reason="native Linux reads"
)
def test_listing_native_expiry_and_capacity(native_fs):
    from fsspec.dircache import DirCache
    from vfsi_fsspec._fs import _NativeListings

    pool = native_fs._memory_cache
    expired = _NativeListings(pool, DirCache(listings_expiry_time=0))
    expired["/dir"] = []
    assert "/dir" not in expired
    assert not expired
    cache = _NativeListings(pool, DirCache(max_paths=2))
    cache["/a"] = []
    cache["/b"] = []
    assert cache["/a"] == []
    cache["/c"] = []
    assert set(cache) == {"/a", "/c"}
    cache.clear()
    assert not cache


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache"), reason="native Linux reads"
)
def test_native_lru_short_fill_preserves_progress(native_fs, monkeypatch):
    fs = native_fs
    fs.pipe_file("/a", b"abcdefgh")
    with fs.open("/a", "rb", block_size=4, cache_type="blockcache") as f:
        f.seek(2)
        monkeypatch.setattr(
            f, "_read_cache_range", lambda start, end: b"abcd" if start == 0 else b"ef"
        )
        with pytest.raises(OSError) as failure:
            f.read(6)
        assert failure.value.read_prefix == b"cdef"
        assert failure.value.read_offset == 2
        assert f.tell() == 2
        assert fs.buffer_stats()["retained_bytes"] == 4


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache"), reason="native Linux reads"
)
def test_native_persistent_wrapper_sparse_reopen(native_fs, tmp_path):
    from fsspec.core import OpenFiles

    fs = native_fs
    fs.block_size = 4096
    payload = {"/one": b"01234567" * 1536, "/two": b"abcdefgh" * 1536}
    fs.pipe(payload)

    def wrapper():
        return fsspec.filesystem(
            "blockcache",
            fs=fs,
            cache_storage=str(tmp_path / "persistent"),
            check_files=True,
            skip_instance_cache=True,
        )

    def readers(cached):
        return OpenFiles(
            [OpenFile(cached, p, mode="rb") for p in payload], mode="rb", fs=cached
        )

    cached = wrapper()
    assert cached._metadata._save.keywords["store"] is fs._memory_cache
    assert cached._metadata._load.keywords["store"] is fs._memory_cache
    with readers(cached) as files:
        _native.rpc_stats_py()
        for f, data in zip(files, payload.values()):
            f.seek(4096)
            assert f.read(128) == data[4096:4224]
        assert _native.rpc_stats_py()[0] == 1
        assert fs.buffer_stats()["group_hits"] == 1
    reopened = wrapper()
    _native.rpc_stats_py()
    with readers(reopened) as files:
        # One validation, one grouped OPEN. No per-file size probes.
        assert _native.rpc_stats_py()[0] == 2
        for file in files:
            assert type(file.cache.cache).__name__ == "NativeBacking"
        _native.rpc_stats_py()
        for f, data in zip(files, payload.values()):
            f.seek(4096)
            assert f.read(128) == data[4096:4224]
        assert _native.rpc_stats_py()[0] == 0
        for f, data in zip(files, payload.values()):
            f.seek(0)
            assert f.read(len(data)) == data
    fs.pipe_file("/one", b"z" * 12288)
    with wrapper().open("/one", "rb") as f:
        assert f.read(128) == b"z" * 128


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache"), reason="native Linux reads"
)
def test_native_background_uses_shared_pool(native_fs):
    fs = native_fs
    data = bytes(range(251)) * 100
    fs.pipe_file("/bg", data)
    with fs.open(
        "/bg",
        "rb",
        block_size=4096,
        cache_type="background",
        cache_options={"maxblocks": 2},
    ) as f:
        assert f.read(5) == data[:5]
        f.cache._fetch_future.result(timeout=5)
        f.seek(4096)
        assert f.read(128) == data[4096:4224]
        assert f.cache.cache_info().currsize == 2
        assert fs.buffer_stats()["retained_bytes"] == 8192
        assert fs.buffer_stats()["hits"] == 1
    assert fs.buffer_stats()["retained_bytes"] == 0


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache"), reason="native Linux reads"
)
@pytest.mark.parametrize("first", ["native", "python"])
def test_persistent_cache_switch_engines(nfs_parameters, tmp_path, first):
    import json

    host, minor = nfs_parameters
    root = nfs_fixture_root("interchange")

    def connect(engine):
        return Nfs4FileSystem(
            host=host,
            auth="auth_sys",
            minor_version=minor,
            root=root,
            block_size=4096,
            cache_engine=engine,
            skip_instance_cache=True,
        )

    def wrap(fs):
        return fsspec.filesystem(
            "blockcache",
            fs=fs,
            cache_storage=str(tmp_path),
            check_files=True,
            skip_instance_cache=True,
        )

    data = bytes(range(251)) * 50
    with connect(first) as fs:
        fs.mkdir("/", create_parents=True)
        fs.pipe_file("/data", data)
        cache = wrap(fs)
        with cache.open("/data", "rb") as reader:
            assert reader.read(5) == data[:5]
            if first == "native":
                assert type(reader.cache.cache).__name__ == "NativeBacking"
        assert json.loads((tmp_path / "cache").read_bytes())["/data"]["blocks"] == [0]
    with connect("native" if first == "python" else "python") as fs:
        try:
            cache = wrap(fs)
            with cache.open("/data", "rb", block_size=8192) as reader:
                assert reader.blocksize == 4096
                _native.rpc_stats_py()
                assert reader.read(4096) == data[:4096]
                assert _native.rpc_stats_py()[0] == 0
                assert reader.read() == data[4096:]
            assert (
                json.loads((tmp_path / "cache").read_bytes())["/data"]["blocks"] is True
            )
            with wrap(fs).open("/data", "rb") as reader:
                assert reader.read() == data
            fs.pipe_file("/data", b"updated")
            with wrap(fs).open("/data", "rb") as reader:
                assert reader.read() == b"updated"
        finally:
            fs.rm("/", recursive=True)


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache"), reason="native Linux reads"
)
def test_native_persistent_partial_truncation_and_retirement(native_fs, tmp_path):
    fs = native_fs
    fs.block_size = 4096
    fs.pipe_file("/file", b"a" * 8192)
    cache = fsspec.filesystem(
        "blockcache", fs=fs, cache_storage=str(tmp_path), skip_instance_cache=True
    )
    with cache.open("/file", "rb") as old:
        assert old.read(5) == b"a" * 5
        backing = old.cache.location
        old_inode = os.stat(backing).st_ino
        cache.pop_from_cache("/file")
        assert not os.path.exists(backing)
        with cache.open("/file", "rb") as fresh:
            assert fresh.read(1) == b"a"
            assert os.stat(fresh.cache.location).st_ino != old_inode
            os.truncate(fresh.cache.location, 0)
            fresh.seek(0)
            with pytest.raises(OSError):
                fresh.read(1)
            assert fresh.tell() == 0
        old.seek(0)
        assert old.read(5) == b"a" * 5


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache"), reason="native Linux reads"
)
def test_native_index_atomic_failure_and_symlink(tmp_path):
    store = _native.NativeMemoryCache(4096)
    path = tmp_path / "cache"
    store.save_index(path, [b"{}"])

    def interrupted():
        yield b'{"incomplete"'
        raise KeyboardInterrupt()

    with pytest.raises(KeyboardInterrupt):
        store.save_index(path, interrupted())
    assert list(tmp_path.iterdir()) == [path]
    assert store.read_index(path)[0] == b"{}"
    alias = tmp_path / "alias"
    alias.symlink_to(path)
    with pytest.raises(OSError):
        store.read_index(alias)


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache"), reason="native Linux reads"
)
def test_persistent_cache_across_processes(nfs_parameters, tmp_path):
    import subprocess
    import sys
    import textwrap

    host, minor = nfs_parameters
    root = nfs_fixture_root("restart")
    script = textwrap.dedent("""
        import sys
        import fsspec
        from nfs4fs import _native
        host,minor,root,directory,expected=sys.argv[1:]
        fs=fsspec.filesystem("blockcache",target_protocol="nfs4",
            target_options=dict(host=host,auth="auth_sys",minor_version=int(minor) if minor else None,
                root=root,cache_engine="native",block_size=4096,skip_instance_cache=True),
            cache_storage=directory,check_files=True,skip_instance_cache=True)
        assert fs._metadata._save.keywords["store"] is fs.fs._memory_cache
        with fs.open("/source","rb") as f:
            _native.rpc_stats_py()
            assert f.read(4)==expected.encode()*4
            assert _native.rpc_stats_py()[0]==(0 if expected=="a" else 1)
        fs.fs.close()
    """)
    with Nfs4FileSystem(
        host=host,
        auth="auth_sys",
        minor_version=minor,
        root=root,
        block_size=4096,
        cache_engine="native",
        skip_instance_cache=True,
    ) as fs:
        fs.mkdir("/", create_parents=True)
        try:
            fs.pipe_file("/source", b"a" * 8192)
            cached = fsspec.filesystem(
                "blockcache",
                fs=fs,
                cache_storage=str(tmp_path),
                check_files=True,
                skip_instance_cache=True,
            )
            with cached.open("/source", "rb") as f:
                assert f.read(4) == b"aaaa"
            for expected in ["a", "b"]:
                if expected == "b":
                    # Mutate via an unrelated instance, with no registration
                    # for the first client's persistent wrapper.
                    with Nfs4FileSystem(
                        host=host,
                        auth="auth_sys",
                        minor_version=minor,
                        root=root,
                        skip_instance_cache=True,
                    ) as writer:
                        writer.pipe_file("/source", b"b" * 8192)
                subprocess.run(
                    [
                        sys.executable,
                        "-c",
                        script,
                        host,
                        str(minor) if minor is not None else "",
                        root,
                        str(tmp_path),
                        expected,
                    ],
                    check=True,
                    timeout=25,
                )
        finally:
            fs.rm("/", recursive=True)


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache"), reason="native Linux reads"
)
def test_native_cache_readonly_seed_and_empty_file(native_fs, tmp_path):
    fs = native_fs
    fs.pipe({"/data": b"seed", "/empty": b""})
    seed = tmp_path / "seed"
    writable = tmp_path / "writer"
    cache = fsspec.filesystem(
        "blockcache",
        fs=fs,
        cache_storage=str(seed),
        check_files=True,
        skip_instance_cache=True,
    )
    for path, expected in [("/empty", b""), ("/data", b"seed")]:
        with cache.open(path, "rb") as f:
            assert f.read() == expected
    before = {f.name: f.read_bytes() for f in seed.iterdir()}
    layered = fsspec.filesystem(
        "blockcache",
        fs=fs,
        cache_storage=[str(seed), str(writable)],
        check_files=True,
        skip_instance_cache=True,
    )
    for path, expected in [("/empty", b""), ("/data", b"seed")]:
        with layered.open(path, "rb") as f:
            assert f.read() == expected
    assert before == {f.name: f.read_bytes() for f in seed.iterdir()}


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache"), reason="native Linux reads"
)
@pytest.mark.parametrize("mode", ["first", "bytes", "all"])
@pytest.mark.parametrize("grouped", [False, True])
def test_native_read_modes(native_fs, mode, grouped):
    fs = native_fs
    fs.cache_type = mode
    fs.block_size = 16
    payload = {"/a": bytes(range(96)), "/b": b"b" * 96}
    fs.pipe(payload)
    files = (
        fs.open_many([OpenFile(fs, p, mode="rb") for p in payload])
        if grouped
        else [fs.open("/a", "rb", block_size=16)]
    )
    try:
        for file, expected in zip(files, payload.values()):
            assert type(file.cache).__name__.startswith("_Native")
            assert file.cache.name == mode
            for start, size in [
                (8, 3),
                (0, 8),
                (12, 12),
                (62, 5),
                (59, 6),
                (44, 25),
                (88, 20),
                (0, 96),
            ]:
                file.seek(start)
                assert file.read(size) == expected[start : start + size]
    finally:
        if grouped:
            fs.commit_many(files)
        else:
            files[0].close()
    assert fs.buffer_stats()["retained_bytes"] == 0


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache"), reason="native Linux reads"
)
def test_native_supplied_regions(native_fs):
    fs = native_fs
    fs.pipe_file("/a", b"x" * 8)
    with fs.open(
        "/a", "rb", cache_type="all", cache_options={"data": b"snapshot"}
    ) as f:
        assert f.read() == b"snapshot"
    for strict in (False, True):
        options = {"data": {(0, 2): b"ab", (4, 7): b"efg"}, "strict": strict}
        with fs.open("/a", "rb", cache_type="parts", cache_options=options) as f:
            assert f.cache.regions is not None
            assert f.read(2) == b"ab"
            with pytest.raises(ValueError):
                f.read(1)
            f.seek(1)
            if strict:
                with pytest.raises(ValueError):
                    f.read(5)
                assert f.tell() == 1
            else:
                assert f.read() == b"b\x00\x00efg\x00"


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache"), reason="native Linux reads"
)
@pytest.mark.parametrize("mode", ["first", "bytes"])
def test_native_incomplete_range(native_fs, mode, monkeypatch):
    fs = native_fs
    fs.pipe_file("/a", bytes(range(32)))
    with fs.open("/a", "rb", block_size=8, cache_type=mode) as f:
        if mode == "bytes":
            f.seek(8)
            assert f.read(1) == b"\x08"
        f.seek(1)
        monkeypatch.setattr(
            f, "_read_cache_range", lambda start, end: bytes(range(start, 4))
        )
        with pytest.raises(OSError) as exc:
            f.read(9)
        assert exc.value.read_offset == 1
        assert exc.value.read_prefix == bytes(range(1, 4))
        assert f.tell() == 1


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache")
    or "adaptive" not in fsspec.caching.caches,
    reason="requires native Linux reads and fsspec adaptive cache",
)
@pytest.mark.parametrize("grouped", [False, True])
def test_adaptive_speculation_is_bounded_and_retryable(native_fs, grouped, monkeypatch):
    fs = native_fs
    fs.block_size = 16
    fs.cache_type = "adaptive"
    data = bytes(range(128))
    fs.pipe_file("/a", data)
    files = (
        fs.open_many([OpenFile(fs, "/a", mode="rb")])
        if grouped
        else [
            fs.open("/a", "rb", block_size=16, cache_options={"max_prefetch_size": 20})
        ]
    )
    f = files[0]
    try:
        assert f.read(4) == data[:4]
        original = f._fetch_range
        calls = []

        def fail_once(lo, hi):
            if lo == 16 and not calls:
                calls.append((lo, hi))
                raise OSError("speculative failure")
            return original(lo, hi)

        monkeypatch.setattr(f, "_fetch_range", fail_once)
        assert f.read(4) == data[4:8]
        assert f.cache.pending[2].result(timeout=3) is None
        assert calls == [(16, 48 if grouped else 36)]
        assert f.read(8) == data[8:16]
        assert f.read(4) == data[16:20]
        for offset in [20, 24, 28, 32, 36, 40, 72, 2, 6]:
            f.seek(offset)
            assert f.read(4) == data[offset : offset + 4]
    finally:
        if grouped:
            fs.commit_many(files)
        else:
            f.close()
    assert fs.buffer_stats()["retained_bytes"] == 0


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache")
    or "adaptive" not in fsspec.caching.caches,
    reason="requires native Linux reads and fsspec adaptive cache",
)
@pytest.mark.parametrize("size, eof", [(3, False), (4, True)])
def test_native_adaptive_short_read_rejects_partial_fill(
    native_fs, monkeypatch, size, eof
):
    fs = native_fs
    fs.pipe_file("/a", b"x" * 32)
    with fs.open("/a", "rb", cache_type="adaptive", block_size=16) as f:
        monkeypatch.setattr(f, "_read_cache_range", lambda start, end: b"xxxx")
        with pytest.raises(OSError) as exc:
            f.read(size)
        # The fill reached EOF at byte four. A shorter demand did not.
        assert exc.value.read_prefix == b"x" * size
        assert exc.value.read_eof is eof
        assert f.tell() == 0
        assert not fs.buffer_stats()["retained_bytes"]


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache"), reason="native Linux reads"
)
@pytest.mark.parametrize("mode", ["bytes", "first", "readahead", "all"])
def test_native_seek_and_read_boundaries(native_fs, mode):
    import random

    fs = native_fs
    payload = bytes(range(251)) * 3
    fs.pipe_file("/a", payload)
    rng = random.Random(812)
    with fs.open("/a", "rb", cache_type=mode, block_size=17) as f:
        for _ in range(90):
            start = max(0, min(len(payload) + 1, f.tell() + rng.randrange(-50, 20)))
            length = rng.randrange(41)
            f.seek(start)
            value = f.read(length)
            assert value == payload[start : start + length]
            assert f.tell() == start + len(value)


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache"), reason="native Linux reads"
)
@pytest.mark.parametrize("grouped", [False, True])
def test_native_partial_size_change_retires_generation(
    native_fs, nfs_parameters, tmp_path, grouped
):
    import errno

    from fsspec.core import OpenFiles

    fs = native_fs
    fs.block_size = 4096
    fs.pipe_file("/file", b"a" * 8192)
    cache = fsspec.filesystem(
        "blockcache",
        fs=fs,
        cache_storage=str(tmp_path),
        check_files=False,
        skip_instance_cache=True,
    )
    with cache.open("/file", "rb") as f:
        assert f.read(1) == b"a"
    host, minor = nfs_parameters
    with Nfs4FileSystem(
        host=host,
        auth="auth_sys",
        minor_version=minor,
        root="/" + fs._root,
        skip_instance_cache=True,
    ) as other:
        other.pipe_file("/file", b"b" * 5000)

    def read():
        if grouped:
            with OpenFiles(
                [OpenFile(cache, "/file", mode="rb")], mode="rb", fs=cache
            ) as files:
                return files[0].read(5000)
        with cache.open("/file", "rb") as f:
            return f.read(5000)

    with pytest.raises(OSError) as exc:
        read()
    assert exc.value.errno == errno.ESTALE
    assert read() == b"b" * 5000


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache"), reason="native Linux reads"
)
def test_native_adaptive_limits_error_prefix_to_demand(native_fs, monkeypatch):
    if "adaptive" not in fsspec.caching.caches:
        pytest.skip("requires adaptive cache")
    native_fs.pipe_file("/file", b"a" * 32)
    with native_fs.open("/file", "rb", cache_type="adaptive", block_size=16) as f:
        monkeypatch.setattr(f, "_read_cache_range", lambda lo, hi: b"a" * 8)
        with pytest.raises(OSError) as exc:
            f.read(3)
        assert f.tell() == 0
        assert exc.value.read_prefix == b"aaa"


@pytest.mark.skipif(
    not hasattr(_native, "NativeMemoryCache"), reason="native Linux reads"
)
@pytest.mark.parametrize("mode", ["first", "bytes", "blockcache"])
def test_native_rejected_fill_preserves_failure_state(native_fs, monkeypatch, mode):
    native_fs.pipe_file("/file", b"abcdefgh")
    with native_fs.open("/file", "rb", cache_type=mode, block_size=4) as f:

        def reject(start, end):
            error = OSError("rejected")
            error.failure_state = "not_attempted"
            raise error

        monkeypatch.setattr(f, "_fetch_range", reject)
        f.seek(1)
        with pytest.raises(OSError) as exc:
            f.read(1)
        assert exc.value.failure_state == "not_attempted"
        assert exc.value.read_offset == f.tell() == 1
        assert exc.value.read_prefix == b""


@pytest.mark.parametrize("cache_type", ["blockcache", "background", "mmap", "first"])
@pytest.mark.parametrize("engine", ["python", "native"])
@pytest.mark.parametrize("at_eof", [False, True])
def test_failed_fill_eof_follows_the_returned_prefix(
    request, cache_type, engine, at_eof
):
    if engine == "native" and not hasattr(_native, "NativeMemoryCache"):
        pytest.skip("native Linux reads")
    fs = request.getfixturevalue("native_fs" if engine == "native" else "dummy_fs")
    fs.cache_type = cache_type
    fs.block_size = 4
    payload = b"abcdefghijklmnop"
    boundary = 3 if cache_type == "first" else 6
    start = boundary - (1 if at_eof else 2)
    fs.pipe_file("/data", payload)
    with fs.open("/data", "rb") as reader:
        reader.seek(start)
        with fs.open("/data", "r+b") as writer:
            writer.truncate(boundary)
        with pytest.raises(OSError) as caught:
            reader.read(1)
        assert caught.value.read_prefix == payload[start : start + 1]
        assert caught.value.read_eof is at_eof
        assert caught.value.read_offset == start
