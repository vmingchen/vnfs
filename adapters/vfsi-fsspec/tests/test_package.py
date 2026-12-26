"""Standalone contract tests for the backend-neutral vfsi-fsspec package."""

import errno
import inspect
from collections import deque
from types import SimpleNamespace

import pytest
from vfsi_fsspec import VfsiFileSystem


class _MemoryClient:
    instances = []

    def __init__(self, *factory_args):
        self.factory_args = factory_args
        self.files = {"/alpha": b"alpha", "/beta": b"beta"}
        self.calls = []
        self.was_shutdown = False
        type(self).instances.append(self)

    def shutdown(self):
        self.was_shutdown = True

    def stat_many(self, paths):
        self.calls.append(("stat_many", list(paths)))
        stats = []
        errors = {}
        for index, path in enumerate(paths):
            data = self.files.get(path)
            if data is None:
                stats.append(None)
                errors[index] = errno.ENOENT
            else:
                stats.append({"name": path, "type": "file", "size": len(data)})
        return stats, errors

    def exists_many(self, paths):
        self.calls.append(("exists_many", list(paths)))
        return [path in self.files for path in paths]

    def read_all_many(self, paths, max_total_bytes=None):
        self.calls.append(("read_all_many", list(paths), max_total_bytes))
        values = []
        errors = {}
        for index, path in enumerate(paths):
            if path in self.files:
                values.append(self.files[path])
            else:
                values.append(None)
                errors[index] = errno.ENOENT
        return values, errors

    def read_many(self, paths, starts, ends):
        self.calls.append(("read_many", list(paths), list(starts), list(ends)))
        values = []
        errors = {}
        for index, (path, start, end) in enumerate(zip(paths, starts, ends)):
            if path in self.files:
                values.append(self.files[path][start:end])
            else:
                values.append(None)
                errors[index] = errno.ENOENT
        return values, errors


class _MemoryFileSystem(VfsiFileSystem):
    protocol = "memory-vfsi"
    _native_module = SimpleNamespace(NfsClient=_MemoryClient)
    _supported_backends = frozenset({"memory"})


def test_base_class_requires_a_protocol_adapter():
    with pytest.raises(TypeError, match="backend base class"):
        VfsiFileSystem(backend="dummy")


def test_adapter_lifecycle_and_factory_contract():
    fs = _MemoryFileSystem(backend="memory", host="server", root="tenant")
    client = _MemoryClient.instances[-1]

    assert client.factory_args[0:2] == ("server", "memory")
    assert fs._native_path("/alpha") == "/tenant/alpha"
    fs.close()
    assert client.was_shutdown
    assert fs.closed


def test_vector_reads_use_the_backend_batch_contract():
    fs = _MemoryFileSystem(backend="memory", root="")
    client = _MemoryClient.instances[-1]
    try:
        assert fs.cat(["/alpha", "/beta"]) == {
            "/alpha": b"alpha",
            "/beta": b"beta",
        }
        assert fs.cat_ranges(["/alpha", "/beta"], [1, 0], [4, 2]) == [b"lph", b"be"]
        assert fs.exists("/alpha")
        assert not fs.exists("/missing")
    finally:
        fs.close()

    assert (
        "read_all_many",
        ["/alpha", "/beta"],
        fs.read_all_max_total_bytes,
    ) in client.calls
    assert (
        "read_many",
        ["/alpha", "/beta"],
        [1, 0],
        [4, 2],
    ) in client.calls


def test_info_preserves_unavailable_posix_identity_fields():
    fs = _MemoryFileSystem(backend="memory", root="")
    try:
        info = fs.info("/alpha")
    finally:
        fs.close()

    assert "uid" in info and info["uid"] is None
    assert "gid" in info and info["gid"] is None


@pytest.mark.parametrize("reconnect", [False, True])
@pytest.mark.parametrize("backend", ["nfs", "smb"])
def test_legacy_nfs_constructor_compatibility(reconnect, backend):
    class LegacyClient(_MemoryClient):
        instances = []
        # The previous PyO3 constructor has 18 positional parameters.
        __signature__ = inspect.Signature(
            [
                inspect.Parameter(f"p{i}", inspect.Parameter.POSITIONAL_ONLY)
                for i in range(18)
            ]
        )

        def __init__(self, *args):
            assert len(args) <= 18
            super().__init__(*args)

    class LegacyFs(VfsiFileSystem):
        _native_module = SimpleNamespace(NfsClient=LegacyClient)
        _supported_backends = frozenset({"nfs", "smb"})

    kwargs = dict(
        host="server",
        backend=backend,
        auth="auth_sys",
        auto_reconnect=reconnect,
        skip_instance_cache=True,
    )
    if reconnect:
        with LegacyFs(**kwargs) as fs:
            assert fs.cat_file("/alpha") == b"alpha"
        assert len(LegacyClient.instances) == 1
        assert LegacyClient.instances[0].was_shutdown
    else:
        adapter = "nfs4fs" if backend == "nfs" else "vsmb"
        with pytest.raises(
            ImportError, match=f"upgrade {adapter} alongside vfsi-fsspec"
        ):
            LegacyFs(**kwargs)
        assert not LegacyClient.instances, "fail before opening a connection"


def test_legacy_native_read_api_is_rejected_before_connect():
    class LegacyReadClient(_MemoryClient):
        instances = []

        def read_all_many(self, paths):
            return super().read_all_many(paths)

    class LegacyReadFs(_MemoryFileSystem):
        _native_module = SimpleNamespace(NfsClient=LegacyReadClient)

    with pytest.raises(ImportError, match="bounded.*read.*upgrade"):
        LegacyReadFs(backend="memory", skip_instance_cache=True)
    assert LegacyReadClient.instances == []


def test_handle_identity_is_not_a_mutable_timestamp_or_version():
    from vfsi_fsspec._fs import _handle_identity

    assert _handle_identity({"fs_id": 0, "fileid": 0, "created_ns": 1}) == (0, 0)
    assert _handle_identity(
        {"fs_id": 0, "fileid": 0, "created_ns": 2, "change": 3}
    ) == (0, 0)
    assert _handle_identity({"fs_id": 1, "fileid": 0}) != (0, 0)
    assert _handle_identity({"fileid": 0}) is None
    assert _handle_identity({"fs_id": 0}) is None
    assert _handle_identity({"created_ns": 1}) is None


def test_bulk_read_queue_consumes_each_path_once_in_bounded_batches(monkeypatch):
    import vfsi_fsspec._fs as implementation

    consumed = 0

    class CountingQueue(deque):
        def popleft(self):
            nonlocal consumed
            consumed += 1
            return super().popleft()

    monkeypatch.setattr(implementation, "deque", CountingQueue, raising=False)
    with _MemoryFileSystem(
        backend="memory", batch_size=64, skip_instance_cache=True
    ) as fs:
        native = _MemoryClient.instances[-1]
        native.files = {f"/f{i}": b"x" for i in range(1025)}
        assert fs.cat(list(native.files)) == native.files
        batches = [call[1] for call in native.calls if call[0] == "read_all_many"]
        assert [len(batch) for batch in batches] == [64] * 16 + [1]
        assert [path for batch in batches for path in batch] == list(native.files)
    assert consumed == 1025


@pytest.mark.parametrize("kind", ["fifo", "socket", "char", "block", "other"])
@pytest.mark.parametrize("on_error", ["raise", "ignore"])
@pytest.mark.parametrize("symlinks", [False, True])
def test_copy_special_sources_respects_error_policy(kind, on_error, symlinks):
    from fsspec.callbacks import Callback

    class CopyClient(_MemoryClient):
        def stat_many(self, paths):
            attrs, errors = super().stat_many(paths)
            for path, attr in zip(paths, attrs):
                if path == "/special" and attr is not None:
                    attr["type"] = kind
            return attrs, errors

        lstat_many = stat_many

        def copy_many(self, pairs):
            self.calls.append(("copy_many", list(pairs)))
            for source, destination in pairs:
                self.files[destination] = self.files[source]
            return [len(self.files[source]) for source, _ in pairs], {}

    class CopyFs(_MemoryFileSystem):
        _native_module = SimpleNamespace(NfsClient=CopyClient)

    with CopyFs(backend="memory", skip_instance_cache=True) as fs:
        client = _MemoryClient.instances[-1]
        client.files["/special"] = b""
        callback = Callback()
        if on_error == "raise":
            with pytest.raises(FileNotFoundError):
                fs.copy(
                    ["/special", "/alpha"],
                    "/out/",
                    on_error=on_error,
                    symlinks=symlinks,
                    callback=callback,
                )
        else:
            fs.copy(
                ["/special", "/alpha"],
                "/out/",
                on_error=on_error,
                symlinks=symlinks,
                callback=callback,
            )
        assert client.files["/out/alpha"] == b"alpha"
        assert "/out/special" not in client.files
        assert [call for call in client.calls if call[0] == "copy_many"] == [
            ("copy_many", [("/alpha", "/out/alpha")])
        ]
        assert callback.size == callback.value == 2


class _FileMemoryClient(_MemoryClient):
    def __init__(self, *args):
        super().__init__(*args)
        self.handles = {}
        self.next_fd = 0

    def open(self, path, mode):
        assert mode in ("rb", "rb+")
        self.next_fd += 1
        self.handles[self.next_fd] = path
        self.calls.append(("open", path))
        return self.next_fd

    def close(self, fd):
        del self.handles[fd]

    def fstat(self, fd):
        self.calls.append(("fstat", fd))
        return {"type": "file", "size": len(self.files[self.handles[fd]])}

    def pread(self, fd, length, offset):
        self.calls.append(("pread", fd, length, offset))
        return self.files[self.handles[fd]][offset : offset + length]

    def ftruncate(self, fd, size):
        import operator

        size = operator.index(size)
        self.calls.append(("ftruncate", fd, size))
        path = self.handles[fd]
        self.files[path] = self.files[path][:size].ljust(size, b"\0")


class _FileMemoryFileSystem(_MemoryFileSystem):
    _native_module = SimpleNamespace(NfsClient=_FileMemoryClient)


@pytest.mark.parametrize("cache", ["none", "readahead", "mmap"])
@pytest.mark.parametrize("position", [0, 1])
@pytest.mark.parametrize("size", [-1.5, 0.0, 1.5, "2", b"2"])
def test_invalid_read_sizes_do_not_consume_or_fetch_data(cache, position, size):
    fs = _FileMemoryFileSystem(backend="memory", root="", skip_instance_cache=True)
    native = _FileMemoryClient.instances[-1]
    try:
        with fs.open("/alpha", "rb", cache_type=cache, block_size=2) as file:
            file.seek(position)
            native.calls.clear()
            with pytest.raises(TypeError):
                file.read(size)
            assert file.tell() == position
            assert not native.calls
            assert file.read(1) == b"alpha"[position : position + 1]
    finally:
        fs.close()


@pytest.mark.parametrize("cache", ["none", "readahead", "mmap"])
def test_read_sizes_accept_integer_protocol_and_preserve_read_all(cache):
    class Size:
        def __index__(self):
            return 2

    fs = _FileMemoryFileSystem(backend="memory", root="", skip_instance_cache=True)
    try:
        with fs.open("/alpha", "rb", cache_type=cache, block_size=2) as file:
            assert file.read(Size()) == b"al"
            assert file.tell() == 2
            assert file.read(None) == b"pha"
    finally:
        fs.close()


@pytest.mark.parametrize("size", [-1.5, 0.0, 1.5, "2", b"2"])
def test_invalid_truncate_sizes_are_rejected_before_lazy_open(size):
    fs = _FileMemoryFileSystem(backend="memory", root="", skip_instance_cache=True)
    native = _FileMemoryClient.instances[-1]
    try:
        with fs.open("/alpha", "r+b", cache_type="none") as file:
            native.calls.clear()
            with pytest.raises(TypeError):
                file.truncate(size)
            assert not native.calls
            assert native.files["/alpha"] == b"alpha"
            assert file.tell() == 0
    finally:
        fs.close()


def test_truncate_accepts_integer_protocol_without_moving_cursor():
    class Size:
        def __index__(self):
            return 2

    fs = _FileMemoryFileSystem(backend="memory", root="", skip_instance_cache=True)
    native = _FileMemoryClient.instances[-1]
    try:
        with fs.open("/alpha", "r+b", cache_type="none") as file:
            file.seek(1)
            assert file.truncate(Size()) == 2
            assert native.files["/alpha"] == b"al"
            assert file.tell() == 1
    finally:
        fs.close()


@pytest.mark.parametrize("backend", ["nfs", "smb"])
@pytest.mark.parametrize("reconnect", [False, True])
def test_native_recovery_policy_reaches_both_network_backends(backend, reconnect):
    class RecoveryClient(_MemoryClient):
        instances = []
        __signature__ = inspect.Signature(
            [
                inspect.Parameter(f"p{i}", inspect.Parameter.POSITIONAL_ONLY)
                for i in range(17)
            ]
            + [
                inspect.Parameter(
                    "mount_config",
                    inspect.Parameter.POSITIONAL_OR_KEYWORD,
                    default=None,
                ),
                inspect.Parameter(
                    "auto_reconnect",
                    inspect.Parameter.POSITIONAL_OR_KEYWORD,
                    default=True,
                ),
            ]
        )

    class RecoveryFs(VfsiFileSystem):
        _native_module = SimpleNamespace(NfsClient=RecoveryClient)
        _supported_backends = frozenset({"nfs", "smb"})

    with RecoveryFs(
        backend=backend,
        auth="auth_sys",
        auto_reconnect=reconnect,
        skip_instance_cache=True,
    ):
        args = RecoveryClient.instances[-1].factory_args
        assert args[1] == backend
        actual_recovery = args[18] if len(args) > 18 else True
        assert actual_recovery is reconnect
        if not reconnect:
            assert args[17] is None
    assert RecoveryClient.instances[-1].was_shutdown


@pytest.mark.parametrize(
    "operation,withdirs",
    [("find", False), ("find", True), ("du", False), ("du", True), ("walk", False)],
)
def test_single_file_fallback_reuses_metadata(monkeypatch, operation, withdirs):
    with _MemoryFileSystem(backend="memory", root="") as fs:
        client = _MemoryClient.instances[-1]
        expected = fs.info("/alpha")
        client.calls.clear()

        def not_directory(*args, **kwargs):
            raise NotADirectoryError("/alpha")

        if operation == "walk":
            monkeypatch.setattr(fs, "_native_walk_tree", not_directory)
            assert list(fs.walk("/alpha", topdown=False, detail=True)) == [
                ("/alpha", {}, {"": expected})
            ]
        else:
            monkeypatch.setattr(fs, "walk", lambda *args, **kwargs: iter(()))
            if operation == "find":
                assert fs.find("/alpha", detail=True, withdirs=withdirs) == {
                    "/alpha": expected
                }
            else:
                assert fs.du("/alpha", total=False, withdirs=withdirs) == {
                    expected["name"]: 5
                }
        assert client.calls == [("stat_many", ["/alpha"])]


@pytest.mark.parametrize("offset,payload", [(0, b"x" * 32), (1 << 20, b"x")])
def test_write_spool_rolls_before_allocating_large_buffers(offset, payload):
    from vfsi_fsspec._fs import _WriteSpool

    with _WriteSpool(16) as spool:
        spool.write(b"old")
        original = spool._file
        spool.seek(offset)
        assert spool.write(payload) == len(payload)
        assert original.getvalue() == b"old"
        assert spool.tell() == offset + len(payload)
        spool.seek(max(0, offset - 1))
        assert spool.read() == (b"\0" if offset else b"") + payload
