"""Shared server configuration helpers for integration tests."""

import os
import uuid
from functools import lru_cache


def nfs_fixture_root(label):
    """Give each live test an isolated directory under the configured export."""
    parent = os.environ.get("VFSI_NFS_TEST_ROOT", "git").strip("/")
    name = f"nfs4fs_{label}_{os.getpid()}_{uuid.uuid4().hex[:8]}"
    return f"{parent}/{name}" if parent else name


def nfs_config():
    host = os.environ.get("VFSI_NFS_SERVER", "127.0.0.1")
    value = os.environ.get("VFSI_NFS_MINOR")
    return host, int(value) if value else None


@lru_cache(maxsize=None)
def nfs_reachable(host, minor_version):
    """Probe each configured NFS endpoint at most once per pytest process."""
    from nfs4fs import _native

    try:
        client = _native.NfsClient(host, minor_version=minor_version, auth="auth_sys")
        client.shutdown()
        return True
    except Exception:
        return False


def read_waves_for(fs, files):
    """Number of READ compounds needed for `files` independent inputs."""
    per_compound = fs._client.max_reads_per_compound()
    return max(1, (files + per_compound - 1) // per_compound)
