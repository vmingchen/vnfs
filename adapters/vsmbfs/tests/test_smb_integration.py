"""Integration coverage for the Python/fsspec SMB backend."""

import fsspec
import pytest
from vsmb import _native

from .common import run_correctness_suite


def test_inherited_smb_filesystem_reconnects_after_fork(smb_fs):
    import os
    import subprocess
    import sys

    if not hasattr(os, "fork"):
        pytest.skip("requires os.fork")
    # Use a fresh interpreter and a deadline in both processes. In particular,
    # a reconnect must create fresh runtime workers, not reuse an inherited pool.
    code = r"""
import os, signal, uuid
import fsspec, vsmbfs
fs = fsspec.filesystem(
    "vsmbfs", host=os.environ["VFSI_SMB_SERVER"],
    share=os.environ["VFSI_SMB_SHARE"],
    username=os.environ.get("VFSI_SMB_USERNAME", ""),
    password=os.environ.get("VFSI_SMB_PASSWORD", ""),
    domain=os.environ.get("VFSI_SMB_DOMAIN", ""),
    root="fork-runtime-" + uuid.uuid4().hex, auto_mkdir=True,
    skip_instance_cache=True,
)
fs.mkdir("vsmbfs:///", create_parents=True)
fs.pipe_file("/file", b"from-parent")
read_fd, write_fd = os.pipe()
try:
    pid = os.fork()
    if pid == 0:
        signal.alarm(10)
        os.close(read_fd)
        try:
            os.write(write_fd, fs.cat_file("/file"))
        finally:
            os._exit(0)
    os.close(write_fd)
    assert os.read(read_fd, 64) == b"from-parent"
    _, status = os.waitpid(pid, 0)
    assert os.waitstatus_to_exitcode(status) == 0
    assert fs.cat_file("/file") == b"from-parent"
finally:
    fs.rm("/file")
    fs.rmdir("vsmbfs:///")
    fs.close()
"""
    subprocess.run([sys.executable, "-c", code], check=True, timeout=20)


def test_correctness_suite_on_smb(smb_fs):
    run_correctness_suite(smb_fs)


@pytest.mark.parametrize("chain", ["", "blockcache", "simplecache::blockcache"])
@pytest.mark.parametrize("expand", [False, True])
@pytest.mark.parametrize("mode", ["rb", "wb"])
def test_fsspec_smb_batch_checks_every_authority(smb_fs, tmp_path, chain, expand, mode):
    smb_fs.pipe_file("/first", b"first")
    smb_fs.pipe_file("/second", b"second")
    target_options = {
        "share": smb_fs.share,
        "root": smb_fs._root,
        "username": smb_fs.username,
        "password": smb_fs.storage_options.get("password", ""),
        "domain": smb_fs.domain,
        "skip_instance_cache": True,
    }
    prefix = f"{chain}::" if chain else ""
    options = (
        {
            "vsmbfs": target_options,
            **{
                layer: {"cache_storage": str(tmp_path / layer)}
                for layer in chain.split("::")
            },
        }
        if chain
        else target_options
    )
    first = f"{prefix}vsmbfs://{smb_fs.host}/first"
    second = f"{prefix}vsmbfs://{smb_fs.host}/second"
    with fsspec.open_files([first, second], "rb", expand=expand, **options) as files:
        assert [file.read() for file in files] == [b"first", b"second"]

    foreign_path = "/foreign/second" if mode == "wb" else "/second"
    foreign = f"{prefix}vsmbfs://foreign.invalid{foreign_path}"
    with pytest.raises(ValueError, match="URL authority"):
        with fsspec.open_files(
            [first, foreign], mode, expand=expand, auto_mkdir=True, **options
        ):
            pytest.fail("opened a path intended for a different SMB host")
    assert smb_fs.cat_file("/first") == b"first"
    assert smb_fs.cat_file("/second") == b"second"
    assert not smb_fs.exists("/foreign")


def test_smb_identity_and_capabilities(smb_fs):
    assert 0x0202 <= smb_fs.smb_dialect() <= 0x0311
    assert smb_fs._client.minor_version() is None
    assert smb_fs._client.capabilities() & _native.CAP_LSTAT == 0


@pytest.mark.parametrize("cache_type", ["all", "mmap"])
def test_grouped_exclusive_create_can_supply_an_eager_reader(smb_fs, cache_type):
    from fsspec.core import OpenFile

    files = smb_fs.open_many(
        [OpenFile(smb_fs, "/new", "xb"), OpenFile(smb_fs, "/new", "rb")],
        cache_type=cache_type,
    )
    try:
        assert files[1].read() == b""
    finally:
        smb_fs.commit_many(files)
    assert smb_fs.exists("/new")
    assert not smb_fs._client._fds


def test_native_recursive_copy_creates_nested_share_directories(smb_fs):
    smb_fs.pipe_file("/source/nested/file", b"payload")
    smb_fs.mkdir("/source/nested/empty")
    smb_fs._client.cp_recursive(
        smb_fs._native_path("/source"), smb_fs._native_path("/copy"), False
    )
    assert smb_fs.cat_file("/copy/nested/file") == b"payload"
    assert smb_fs.isdir("/copy/nested/empty")


@pytest.mark.parametrize(
    "operation", ["mkdir", "makedirs", "open", "group", "pipe", "put"]
)
def test_default_directory_creation_uses_share_permissions(smb_fs, tmp_path, operation):
    if operation == "mkdir":
        smb_fs.mkdir("/parent/child")
    elif operation == "makedirs":
        smb_fs.makedirs("/parent/child")
    elif operation == "open":
        with smb_fs.open("/parent/child/file", "wb") as file:
            file.write(b"payload")
    elif operation == "group":
        from fsspec.core import OpenFile, OpenFiles

        entries = [
            OpenFile(smb_fs, path, "wb")
            for path in ("/parent/child/file", "/parent/child/sibling")
        ]
        with OpenFiles(entries, mode="wb", fs=smb_fs) as files:
            for file in files:
                file.write(b"payload")
        assert smb_fs.cat_file("/parent/child/sibling") == b"payload"
    elif operation == "pipe":
        smb_fs.pipe({"/parent/child/file": b"payload"})
    else:
        source = tmp_path / "source"
        source.write_bytes(b"payload")
        smb_fs.put_file(str(source), "/parent/child/file")
    assert smb_fs.isdir("/parent/child")
    if operation not in {"mkdir", "makedirs"}:
        assert smb_fs.cat_file("/parent/child/file") == b"payload"


@pytest.mark.parametrize("mode", [0o700, 0o755])
@pytest.mark.parametrize("create_parents", [False, True])
def test_explicit_unsupported_directory_permissions_are_not_ignored(
    smb_fs, mode, create_parents
):
    with pytest.raises(NotImplementedError):
        smb_fs.mkdir("/private", mode=mode, create_parents=create_parents)
    assert not smb_fs.exists("/private")
    smb_fs.mkdir("/share-default", mode=0o777, create_parents=create_parents)
    assert smb_fs.isdir("/share-default")


@pytest.mark.parametrize("operation", ["scalar", "group", "pipe", "put"])
@pytest.mark.parametrize("existing", [False, True])
def test_smb_transactions_reject_unenforceable_private_staging(
    smb_fs, tmp_path, monkeypatch, operation, existing
):
    from fsspec.core import OpenFile, OpenFiles
    from vfsi_fsspec import _fs as engine

    fs = smb_fs
    fs.pipe_file("/existing", b"original")
    destination = "/existing" if existing else "/missing/new"
    source = tmp_path / "upload"
    source.write_bytes(b"secret")
    allocations = []
    spool = engine.tempfile.SpooledTemporaryFile

    def record_spool(*args, **kwargs):
        allocations.append(True)
        return spool(*args, **kwargs)

    monkeypatch.setattr(engine.tempfile, "SpooledTemporaryFile", record_spool)
    with fs.transaction:
        with pytest.raises(NotImplementedError, match="private.*permission"):
            if operation == "scalar":
                with fs.open(destination, "wb") as file:
                    file.write(b"secret")
            elif operation == "group":
                with OpenFiles([OpenFile(fs, destination, "wb")], mode="wb", fs=fs):
                    pass
            elif operation == "pipe":
                fs.pipe_file(destination, b"secret")
            else:
                fs.put(str(source), destination)
        assert not fs.transaction.files
    assert allocations == []
    assert fs.cat_file("/existing") == b"original"
    assert not fs.exists("/missing")
    assert fs.ls("/", detail=False) == ["vsmbfs:///existing"]
    assert not fs._client._fds


def test_rmdir_without_lstat_preserves_files_and_nonempty_directories(smb_fs):
    smb_fs.pipe_file("/file", b"keep")
    with pytest.raises(NotADirectoryError):
        smb_fs.rmdir("/file")
    assert smb_fs.cat_file("/file") == b"keep"
    smb_fs.mkdir("/directory")
    smb_fs.pipe_file("/directory/child", b"child")
    with pytest.raises(OSError):
        smb_fs.rmdir("/directory")
    assert smb_fs.cat_file("/directory/child") == b"child"
    smb_fs.mkdir("/empty")
    smb_fs.rmdir("/empty")
    assert not smb_fs.exists("/empty")
    with pytest.raises(FileNotFoundError):
        smb_fs.rmdir("/missing")


def test_persistent_blockcache_observes_smb_overwrite(smb_fs, tmp_path):
    cached = fsspec.filesystem(
        "blockcache",
        fs=smb_fs,
        cache_storage=str(tmp_path / "cache"),
        cache_check=0,
        check_files=False,
        expiry_time=0,
        skip_instance_cache=True,
    )
    try:
        smb_fs.pipe_file("/file", b"old!")
        with cached.open("/file", "rb", block_size=4) as file:
            assert file.read() == b"old!"
        smb_fs.pipe_file("/file", b"new!")
        with cached.open("/file", "rb", block_size=4) as file:
            assert file.read() == b"new!"
    finally:
        cached.clear_cache()


def test_namespace_mutation_retires_cached_case_variant_listing(smb_fs):
    fs = smb_fs
    fs.dircache.use_listings_cache = True
    fs.mkdir("/MiXeD")
    try:
        assert fs.isdir("/mixed")
        assert fs.ls("/MiXeD", detail=False) == []
        assert "/MiXeD" in fs.dircache

        fs.pipe_file("/mixed/new", b"data")
        entries = fs.ls("/MiXeD", detail=False)
        assert [entry.rsplit("/", 1)[-1] for entry in entries] == ["new"]
        assert fs.cat_file("/MiXeD/new") == b"data"

        fs.rm("/mixed/new")
        assert fs.ls("/MiXeD", detail=False) == []
    finally:
        if fs.exists("/mixed/new"):
            fs.rm("/mixed/new")
        fs.rmdir("/MiXeD")


def test_namespace_eviction_without_persistent_caches_needs_no_metadata(
    smb_fs, monkeypatch
):
    fs = smb_fs
    fs.dircache.use_listings_cache = True
    fs.mkdir("/MiXeD")
    try:
        assert fs.ls("/MiXeD", detail=False) == []
        assert "/MiXeD" in fs.dircache

        def unexpected_probe(*args, **kwargs):
            pytest.fail("SMB directory-cache clear issued a metadata probe")

        with monkeypatch.context() as patch:
            patch.setattr(fs, "_canonical_namespace_paths", unexpected_probe)
            patch.setattr(fs._client, "stat_many", unexpected_probe)
            fs.mkdir("/mixed/new", create_parents=False)
        assert fs.isdir("/MiXeD/new")
        entries = fs.ls("/MiXeD", detail=False)
        assert [entry.rsplit("/", 1)[-1] for entry in entries] == ["new"]
    finally:
        if fs.exists("/mixed/new"):
            fs.rmdir("/mixed/new")
        fs.rmdir("/MiXeD")


@pytest.mark.parametrize("destination", ["/target", "/TARGET"])
def test_mixed_size_copy_orders_shared_destinations(smb_fs, destination):
    with smb_fs.open("/large", "wb") as file:
        file.truncate((16 << 20) + 1)
    smb_fs.pipe_file("/small", b"last")
    smb_fs.copy(["/large", "/small"], ["/target", destination])
    assert smb_fs.info("/target")["size"] == 4
    assert smb_fs.cat_file("/target") == b"last"
