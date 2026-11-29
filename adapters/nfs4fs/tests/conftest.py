"""Shared pytest fixtures for the nfs4fs test suite."""

import os
import uuid

import fsspec
import nfs4fs  # noqa: F401  (registers the "nfs4" protocol)
import pytest

from ._servers import nfs_config, nfs_reachable


@pytest.fixture
def nfs_parameters():
    """Resolve the live fixture and enforce explicitly required coverage."""
    host, minor_version = nfs_config()
    if not nfs_reachable(host, minor_version):
        if os.environ.get("VFSI_NFS_REQUIRED") == "1":
            pytest.fail(f"required NFS server {host!r} is not reachable")
        pytest.skip(f"NFS server {host!r} is not reachable")
    return host, minor_version


@pytest.fixture
def dummy_fs(tmp_path):
    """A local-directory backend (no NFS server needed)."""
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "root"),
        skip_instance_cache=True,
    ) as fs:
        yield fs


@pytest.fixture
def nfs_fs(nfs_parameters):
    """An NFS-backed filesystem under the ubuntu-writable /export/git area."""
    host, minor_version = nfs_parameters
    parent = os.environ.get("VFSI_NFS_TEST_ROOT", "git").strip("/")
    name = f"nfs4fs_it_{os.getpid()}_{uuid.uuid4().hex[:8]}"
    root = f"{parent}/{name}" if parent else name
    with fsspec.filesystem(
        "nfs4",
        host=host,
        root=root,
        minor_version=minor_version,
        auth="auth_sys",
        skip_instance_cache=True,
    ) as fs:
        fs.mkdir("nfs4:///", create_parents=True)
        try:
            yield fs
        finally:
            try:
                fs.rm("nfs4:///", recursive=True)
            except Exception:
                pass
