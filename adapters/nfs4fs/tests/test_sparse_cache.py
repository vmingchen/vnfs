"""Opt-in Linux cache tests against a private export with persistent handles."""

import os
import tempfile

import fsspec
import pytest
from fsspec.core import OpenFile
from nfs4fs import Nfs4FileSystem

from ._servers import nfs_fixture_root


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
