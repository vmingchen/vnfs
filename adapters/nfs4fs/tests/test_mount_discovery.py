"""Mount discovery remains one direct NFS configuration across the instance."""

import errno
import os
import shutil
import uuid
from pathlib import Path
from types import SimpleNamespace

import fsspec
import pytest
from nfs4fs import Nfs4FileSystem, _native


@pytest.mark.parametrize("mount", ["", ".", "data", "../data", Path("data")])
def test_relative_mount_is_rejected_before_discovery_after_chdir(
    monkeypatch, tmp_path, mount
):
    def unexpected_discovery(path):
        pytest.fail("relative mounts must fail before discovery or instance caching")

    monkeypatch.setattr(_native, "discover_mount", unexpected_discovery)
    for directory in [tmp_path, tmp_path.parent]:
        monkeypatch.chdir(directory)
        # Leave fsspec's instance cache enabled to cover the wrong-root bug.
        with pytest.raises(ValueError, match="mount.*absolute"):
            fsspec.filesystem("nfs4", mount=mount)


@pytest.mark.parametrize(
    "options",
    [
        {"host": "server"},
        {"root": "export"},
        {"auth": "auth_sys"},
        {"minor_version": 2},
        {"backend": "dummy"},
        {"service_principal": "nfs@server"},
    ],
)
def test_mount_rejects_connection_overrides_before_discovery(monkeypatch, options):
    def unexpected_discovery(path):
        pytest.fail("conflicting options must fail before discovery or network I/O")

    monkeypatch.setattr(_native, "discover_mount", unexpected_discovery)
    with pytest.raises(ValueError, match="mount="):
        Nfs4FileSystem(mount="/mnt/nfs", skip_instance_cache=True, **options)


def test_mount_configuration_is_reused_by_pool_and_reconnect(monkeypatch):
    config = SimpleNamespace(
        host="192.0.2.7:2049",
        root="/export/git/tree",
        local_path="/mnt/nfs/git/tree",
        minor_version=2,
        read_only=True,
    )
    discoveries = []
    connections = []

    def discover(path):
        discoveries.append(path)
        return config

    class Native:
        def read_all_many(self, paths, max_total_bytes=None):
            pytest.fail("mount configuration must not read file contents")

        def __init__(self, *args):
            connections.append(args)

        def shutdown(self):
            pass

        def chdir(self, path):
            pass

    monkeypatch.setattr(_native, "discover_mount", discover)
    monkeypatch.setattr(_native, "NfsClient", Native)
    with Nfs4FileSystem(
        mount=Path(config.local_path),
        connection_pool_size=2,
        request_timeout=1.5,
        skip_instance_cache=True,
    ) as fs:
        assert fs.mount == config.local_path
        assert fs.read_only
        assert fs.host == config.host
        assert fs.auth == "auth_sys"
        assert fs._native_path("/file-1") == "/file-1"
        fs._client.reconnect()
    assert discoveries == [config.local_path]
    assert len(connections) == 4
    assert all(args[-1] is config for args in connections)
    assert all(args[4] == 2 and args[10] == 1.5 for args in connections)


def test_native_discovery_rejects_local_directory(tmp_path):
    if not os.path.exists("/proc/self/mountinfo"):
        pytest.skip("Linux mount discovery")
    with pytest.raises(NotImplementedError, match="sec=sys") as error:
        fsspec.filesystem("nfs4", mount=str(tmp_path), skip_instance_cache=True)
    assert error.value.status_domain == "errno"
    assert error.value.status_code == errno.EOPNOTSUPP
    assert str(tmp_path) in str(error.value)
    assert not hasattr(error.value, "index")


def test_older_shared_engine_cannot_silently_drop_mount_configuration(monkeypatch):
    from vfsi_fsspec import VfsiFileSystem

    def old_constructor(self, host="127.0.0.1", **kwargs):
        pytest.fail("must reject an engine that cannot forward the pinned mount")

    monkeypatch.setattr(VfsiFileSystem, "__init__", old_constructor)
    with pytest.raises(ImportError, match="upgrade vfsi-fsspec"):
        Nfs4FileSystem(mount="/mnt/nfs", skip_instance_cache=True)


def test_mount_discovery_roundtrip_and_pooled_reconnect():
    mount = os.environ.get("VFSI_NFS_TEST_MOUNT")
    if not mount:
        pytest.skip("set VFSI_NFS_TEST_MOUNT to require live mount coverage")
    directory = Path(mount) / (".nfs4fs-mount-" + uuid.uuid4().hex)
    directory.mkdir()
    try:
        config = _native.discover_mount(directory)
        client = _native.NfsClient(config.host, auth="auth_sys", mount_config=config)
        try:
            assert client.minor_version() == config.minor_version
            assert client.stat("/")["type"] == "directory"
        finally:
            client.shutdown()
        with fsspec.filesystem(
            "nfs4",
            mount=str(directory),
            connection_pool_size=2,
            skip_instance_cache=True,
        ) as fs:
            assert fs.auth == "auth_sys"
            assert not fs.read_only
            fs.pipe({"/file-1": b"hello", "/file-2": b"world"})
            assert fs.cat(["/file-1", "/file-2"]) == {
                "/file-1": b"hello",
                "/file-2": b"world",
            }
            fs._client.reconnect()
            assert fs.cat_file("/file-1") == b"hello"
            fs.rm(["/file-1", "/file-2"])
    except BaseException:
        # A failed assertion or RPC may leave files in this owned directory.
        shutil.rmtree(directory, ignore_errors=True)
        raise
    else:
        directory.rmdir()


def test_read_only_mount_never_bypasses_the_kernel_restriction():
    mounted = os.environ.get("VFSI_NFS_TEST_MOUNT_RO")
    if not mounted:
        pytest.skip("set VFSI_NFS_TEST_MOUNT_RO to require read-only mount coverage")
    with fsspec.filesystem("nfs4", mount=mounted, skip_instance_cache=True) as fs:
        assert fs.read_only
        assert fs.info("/")["type"] == "directory"
        fs._client.reconnect()
        assert fs.info("/")["type"] == "directory"
        for mode in ["wb", "ab", "xb", "r+b"]:
            with pytest.raises(OSError) as error:
                fs.open("/.mount-forbidden", mode)
            assert error.value.errno == errno.EROFS
        with pytest.raises(OSError) as error:
            fs.pipe_file("/.mount-forbidden", b"must not be written")
        assert error.value.errno == errno.EROFS
        with pytest.raises(OSError) as error:
            fs.mkdir("/.mount-forbidden")
        assert error.value.errno == errno.EROFS


def test_replaced_mount_directory_is_rejected_before_reconnecting():
    mount = os.environ.get("VFSI_NFS_TEST_MOUNT")
    if not mount:
        pytest.skip("set VFSI_NFS_TEST_MOUNT to require live mount coverage")
    original = Path(mount) / (".nfs4fs-identity-" + uuid.uuid4().hex)
    saved = original.with_name(original.name + "-saved")
    original.mkdir()
    try:
        config = _native.discover_mount(str(original))
        original.rename(saved)
        original.mkdir()
        with pytest.raises(OSError, match="identity") as error:
            _native.NfsClient(
                config.host,
                minor_version=config.minor_version,
                auth="auth_sys",
                mount_config=config,
            )
        assert error.value.errno == errno.ESTALE
    finally:
        original.rmdir()
        if saved.exists():
            saved.rmdir()


def _remove_transfer_fixture(directory):
    # When the suite owns the server export, clean up there. Some hosted
    # kernel/Ganesha combinations return EREMOTEIO when shutil opens a
    # directory through the mount without O_DIRECTORY.
    export = os.environ.get("VFSI_NFS_TEST_LOCAL_EXPORT")
    if export:
        directory = Path(export) / directory.name
    shutil.rmtree(directory)


@pytest.mark.parametrize("alias", [False, True])
@pytest.mark.parametrize("missing_identity", [None, "fileid", "fs_id"])
def test_mounted_transfers_reject_same_file_without_truncation(
    alias, missing_identity, tmp_path, monkeypatch
):
    mount = os.environ.get("VFSI_NFS_TEST_MOUNT")
    if not mount:
        pytest.skip("set VFSI_NFS_TEST_MOUNT to require live mount coverage")
    directory = Path(mount) / (".nfs4fs-transfer-" + uuid.uuid4().hex)
    directory.mkdir()
    try:
        with fsspec.filesystem("nfs4", mount=directory, skip_instance_cache=True) as fs:
            payload = b"keep the original data"
            fs.pipe_file("/data", payload)
            local = directory / "data"
            if alias:
                local = directory / "alias"
                os.link(directory / "data", local)

            def rejected_transfer():
                if missing_identity:
                    return pytest.raises(OSError, match="cannot verify.*identity")
                return pytest.raises(shutil.SameFileError)

            if missing_identity:
                fstat = fs._client.fstat

                def omit_identity(attrs):
                    assert attrs.pop(missing_identity, None) is not None
                    return attrs

                # Writers use FSTAT. Readers can obtain attributes in OPEN.
                monkeypatch.setattr(
                    fs._client, "fstat", lambda fd: omit_identity(fstat(fd))
                )
                if fs._use_compound_open_attrs():
                    open_read = fs._client._open_read_many_with_attrs

                    def open_without_identity(paths):
                        fds, attrs = open_read(paths)
                        return fds, [omit_identity(attr) for attr in attrs]

                    monkeypatch.setattr(
                        fs._client, "_open_read_many_with_attrs", open_without_identity
                    )
                # The omitted identity cannot alias a file on a different device.
                external = tmp_path / "download"
                fs.get_file("/data", external)
                assert external.read_bytes() == payload

            for copy in (
                lambda: fs.get_file("/data", local),
                lambda: fs.get(["/data"], [local]),
                lambda: fs.get(["/data"], [local], block_size=4),
                lambda: fs.put_file(local, "/data"),
                lambda: fs.put([local], ["/data"]),
                lambda: fs.put([local], ["/data"], block_size=4),
            ):
                with rejected_transfer():
                    copy()
                assert fs.cat_file("/data") == payload
                assert local.read_bytes() == payload
            with local.open("ab") as sink:
                with rejected_transfer():
                    fs.get_file("/data", outfile=sink)
                with rejected_transfer():
                    fs.get_file("/data", sink)
                assert not sink.closed
            assert local.read_bytes() == payload
    finally:
        _remove_transfer_fixture(directory)


@pytest.mark.parametrize("method", ["get", "put"])
def test_mounted_pair_checks_opened_identity_after_path_replacement(
    method, monkeypatch
):
    mount = os.environ.get("VFSI_NFS_TEST_MOUNT")
    if not mount:
        pytest.skip("set VFSI_NFS_TEST_MOUNT to require live mount coverage")
    directory = Path(mount) / (".nfs4fs-transfer-" + uuid.uuid4().hex)
    directory.mkdir()
    try:
        with fsspec.filesystem("nfs4", mount=directory, skip_instance_cache=True) as fs:
            payload = b"keep the original data"
            fs.pipe({"/protected": payload, "/candidate": b"other file"})
            protected = directory / "protected"
            candidate = directory / "candidate"
            # Replace the path after classification and before the actual OPEN,
            # including the reader's combined OPEN and GETATTR.
            if method == "get" and fs._use_compound_open_attrs():
                open_read = fs._client._open_read_many_with_attrs

                def open_replacement_read(paths):
                    assert paths == [fs._native_path("/candidate")]
                    candidate.unlink()
                    os.link(protected, candidate)
                    return open_read(paths)

                monkeypatch.setattr(
                    fs._client, "_open_read_many_with_attrs", open_replacement_read
                )
            else:
                open_descriptor = fs._open_descriptor

                def open_replacement(path, mode, **kwargs):
                    if path == "/candidate":
                        candidate.unlink()
                        os.link(protected, candidate)
                    return open_descriptor(path, mode, **kwargs)

                monkeypatch.setattr(fs, "_open_descriptor", open_replacement)
            with pytest.raises(shutil.SameFileError):
                if method == "get":
                    fs.get(["/candidate"], [protected])
                else:
                    fs.put([protected], ["/candidate"])
            assert protected.read_bytes() == payload
            assert candidate.read_bytes() == payload
    finally:
        _remove_transfer_fixture(directory)


def test_mounted_bounded_get_keeps_local_data_on_read_error(tmp_path, monkeypatch):
    mount = os.environ.get("VFSI_NFS_TEST_MOUNT")
    if not mount:
        pytest.skip("set VFSI_NFS_TEST_MOUNT to require live mount coverage")
    directory = Path(mount) / (".nfs4fs-transfer-" + uuid.uuid4().hex)
    directory.mkdir()
    try:
        with fsspec.filesystem("nfs4", mount=directory, skip_instance_cache=True) as fs:
            fs.pipe_file("/source", b"new data")
            fs.mkdir("/directory")
            destination = tmp_path / "destination"
            destination.write_bytes(b"original data")

            def broken_read(*args):
                raise OSError(errno.EIO, "injected READ failure")

            monkeypatch.setattr(fs._client, "pread", broken_read)
            with pytest.raises(OSError, match="injected READ failure") as error:
                fs.get(["/directory", "/source"], [tmp_path / "directory", destination])
            assert error.value.index == 1
            assert error.value.filename == "/source"
            assert destination.read_bytes() == b"original data"
    finally:
        _remove_transfer_fixture(directory)


def test_mounted_bounded_put_keeps_remote_data_on_read_error(monkeypatch):
    from contextlib import contextmanager

    from vfsi_fsspec import _fs

    mount = os.environ.get("VFSI_NFS_TEST_MOUNT")
    if not mount:
        pytest.skip("set VFSI_NFS_TEST_MOUNT to require live mount coverage")
    directory = Path(mount) / (".nfs4fs-transfer-" + uuid.uuid4().hex)
    directory.mkdir()
    try:
        with fsspec.filesystem("nfs4", mount=directory, skip_instance_cache=True) as fs:
            fs.pipe({"/source": b"new data", "/destination": b"original data"})
            source_path = directory / "source"
            open_transfer = _fs._open_local_transfer

            class BrokenReader:
                def read(self, size):
                    raise OSError(errno.EIO, "injected local read failure")

            @contextmanager
            def open_broken(path, mode, *args, **kwargs):
                with open_transfer(path, mode, *args, **kwargs) as (file, attrs):
                    yield (BrokenReader() if path == source_path else file), attrs

            monkeypatch.setattr(_fs, "_open_local_transfer", open_broken)
            with pytest.raises(OSError, match="injected local read failure"):
                fs.put([source_path], ["/destination"])
            assert fs.cat_file("/destination") == b"original data"
    finally:
        _remove_transfer_fixture(directory)


@pytest.mark.parametrize("batch_limit", [4, 32])
def test_mounted_bounded_get_completes_file_that_grew_at_open(
    tmp_path, monkeypatch, batch_limit
):
    from .test_callbacks import RecordingCallback

    mount = os.environ.get("VFSI_NFS_TEST_MOUNT")
    if not mount:
        pytest.skip("set VFSI_NFS_TEST_MOUNT to require live mount coverage")
    directory = Path(mount) / (".nfs4fs-transfer-" + uuid.uuid4().hex)
    directory.mkdir()
    try:
        with fsspec.filesystem(
            "nfs4",
            mount=directory,
            max_batch_bytes=batch_limit,
            skip_instance_cache=True,
        ) as fs:
            fs.pipe_file("/source", b"one")
            pread = fs._client.pread
            payload = b"one and a grown tail"
            grown = False

            def grow_then_read(*args):
                nonlocal grown
                if not grown:
                    grown = True
                    fs.pipe_file("/source", payload)
                return pread(*args)

            monkeypatch.setattr(fs._client, "pread", grow_then_read)
            destination = tmp_path / "destination"
            progress = RecordingCallback()
            fs.get(["/source"], [destination], callback=progress)
            assert destination.read_bytes() == payload
            (child,) = progress.children
            assert child.value == len(payload)
            if len(payload) <= batch_limit:
                assert child.size == len(payload)
    finally:
        _remove_transfer_fixture(directory)


def test_folded_linux_inode_still_matches_mounted_file(monkeypatch):
    import io

    from vfsi_fsspec import _fs

    fs = SimpleNamespace(backend="nfs", _mount_identity_domain=(17, 23))
    fileid = (2 << 32) | 5
    monkeypatch.setattr(
        _fs, "open", lambda *args, **kwargs: io.StringIO("N\n"), raising=False
    )
    identity = _fs.VfsiFileSystem._local_transfer_identity(fs, (23, fileid))
    for inode in (fileid, 7):
        with pytest.raises(shutil.SameFileError):
            _fs._check_transfer_destination(
                ("source", (17, inode)), "destination", identity
            )
        with pytest.raises(shutil.SameFileError):
            _fs._check_transfer_destination(
                ("source", identity), "destination", (17, inode)
            )
    _fs._check_transfer_destination(("source", identity), "destination", (18, 7))
    assert _fs.VfsiFileSystem._local_transfer_identity(fs, (24, fileid)) is None


@pytest.mark.parametrize("failure", ["write", "callback"])
def test_mounted_put_labels_only_native_write_errors(failure, monkeypatch):
    from .test_callbacks import RecordingCallback

    mount = os.environ.get("VFSI_NFS_TEST_MOUNT")
    if not mount:
        pytest.skip("set VFSI_NFS_TEST_MOUNT to require live mount coverage")
    directory = Path(mount) / (".nfs4fs-transfer-" + uuid.uuid4().hex)
    directory.mkdir()
    try:
        with fsspec.filesystem("nfs4", mount=directory, skip_instance_cache=True) as fs:
            fs.pipe_file("/source", b"data")
            fs.mkdir("/local-dir")
            injected = OSError(errno.EIO, "injected failure")

            class Progress(RecordingCallback):
                def relative_update(self, inc=1):
                    if failure == "callback" and self.paths is not None:
                        raise injected
                    return super().relative_update(inc)

            def broken_write(*args):
                raise injected

            if failure == "write":
                monkeypatch.setattr(fs._client, "pwrite", broken_write)
            with pytest.raises(OSError, match="injected failure") as error:
                fs.put(
                    [directory / "local-dir", directory / "source"],
                    ["/remote-dir", "/destination"],
                    callback=Progress(),
                )
            assert error.value is injected
            if failure == "write":
                assert error.value.index == 1
                assert error.value.filename == "/destination"
            else:
                assert not hasattr(error.value, "index")
                assert error.value.filename is None
    finally:
        _remove_transfer_fixture(directory)


def test_transfer_output_does_not_require_fileno(dummy_fs):
    import io
    import tempfile

    class DescriptorlessSink(io.BytesIO):
        def fileno(self):
            raise NotImplementedError("in-memory writer")

    dummy_fs.pipe_file("/data", b"preserve stream support")
    with DescriptorlessSink() as out:
        dummy_fs.get_file("/data", outfile=out)
        assert not out.closed
        assert out.getvalue() == b"preserve stream support"
    with tempfile.SpooledTemporaryFile(max_size=1024) as out:
        dummy_fs.get_file("/data", outfile=out)
        assert not out._rolled
        out.seek(0)
        assert out.read() == b"preserve stream support"
