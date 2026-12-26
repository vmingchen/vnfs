"""Read-only parity against the disposable test/vfsi/run.sh seed."""

import errno
import os

import fsspec
import pytest
from vseaweedfs import SeaweedFileSystem


@pytest.fixture
def address():
    address = os.environ.get("VFSI_SEAWEEDFS")
    if not address:
        pytest.fail("requires the disposable companion SeaweedFS benchmark seed")
    return address


def expected(index):
    return bytes((index * 17 + j * 31) % 256 for j in range(4096))


def test_invalid_arguments():
    for invalid in (-1, 5, False, 2.0):
        with pytest.raises(ValueError, match="max_refreshes"):
            SeaweedFileSystem("127.0.0.1:1", max_refreshes=invalid)
    for invalid in (0, 65, True, 1.5, "2"):
        with pytest.raises(ValueError, match="concurrency"):
            SeaweedFileSystem("127.0.0.1:1", concurrency=invalid)
    for name in ["username", "backend", "token", "ssl", "tls", "ca_flie"]:
        with pytest.raises(ValueError, match="does not accept"):
            SeaweedFileSystem("127.0.0.1:1", **{name: "unused"})
    for kwargs in [{"fallback_filers": "host:123"}, {"cache_bytes": -1}]:
        with pytest.raises((TypeError, OverflowError)):
            SeaweedFileSystem("127.0.0.1:1", **kwargs)
    for kwargs in [
        {"token_file": "missing"},
        {"watch_metadata": True},
        {"cache_ttl": 1},
    ]:
        with pytest.raises(OSError) as failed:
            SeaweedFileSystem("127.0.0.1:1", **kwargs)
        assert failed.value.errno == errno.EINVAL


def test_read_metrics(address):
    with SeaweedFileSystem(
        address, root="/bench128", connection_pool_size=2, concurrency=16
    ) as fs:
        initial = fs.read_metrics()
        assert initial["volume"] == 0
        for i in range(2):
            assert fs.cat(f"/f{i:05}") == expected(i)
            assert fs.read_metrics()["volume"] == i + 1
        assert fs.read_metrics()["filer"] > initial["filer"]
        with SeaweedFileSystem(address) as independent:
            assert independent.read_metrics()["volume"] == 0
    assert fs.read_metrics()["volume"] == 2


def test_bounded_cat_uses_one_lookup(address):
    with SeaweedFileSystem(
        address, root="/bench128", read_all_max_total_bytes=4096
    ) as fs:
        fs.info("/f00000")
        before = fs.read_metrics()
        paths = ["/missing", "/f00000", "/f00001"]
        rows = fs.cat(paths, on_error="return")
        after = fs.read_metrics()
        assert after["filer"] - before["filer"] == 1
        assert after["volume"] - before["volume"] == 1
        assert isinstance(rows[paths[0]], FileNotFoundError)
        assert rows[paths[1]] == expected(0)
        assert rows[paths[2]].errno == errno.EFBIG
        assert fs.cat(paths, on_error="omit") == {paths[1]: expected(0)}
        with pytest.raises(FileNotFoundError):
            fs.cat(paths)


def test_cat_splits_on_byte_budget(address):
    with SeaweedFileSystem(address, root="/bench128", max_batch_bytes=4096) as fs:
        paths = ["/f00000", "/f00001"]
        assert fs.cat(paths) == dict(zip(paths, map(expected, [0, 1])))


def test_bulk_reads(address):
    with SeaweedFileSystem(address, root="/bench128") as fs:
        paths = ["/f00002", "/f00000", "/f00001"]
        assert fs.cat(paths) == dict(zip(paths, map(expected, [2, 0, 1])))
        assert fs.cat_ranges(
            [paths[0], paths[0], paths[1]], [0, 77, 21], [77, 89, 4000]
        ) == [expected(2)[:77], expected(2)[77:89], expected(0)[21:4000]]
        assert fs.info(paths[0])["size"] == 4096
        assert fs.ls("/", detail=False) == [
            f"vseaweedfs:///f{i:05d}" for i in range(128)
        ]
        assert fs.find("/") == [f"/f{i:05d}" for i in range(128)]
        assert fs.glob("/f0000[0-2]") == sorted(paths)
        mixed = fs.cat([paths[1], "/missing"], on_error="return")
        assert mixed[paths[1]] == expected(0)
        assert isinstance(mixed["/missing"], FileNotFoundError)
        with pytest.raises(ValueError):
            fs.info("vseaweedfs://another:18888/f00000")
        with pytest.raises(FileNotFoundError):
            fs.info("/bench16/f00000")


def test_glob_and_open_files(address):
    with fsspec.open_files(
        f"vseaweedfs://{address}/bench128/f0000[0-2]*", mode="rb"
    ) as files:
        assert [file.read(32) for file in files] == [expected(i)[:32] for i in range(3)]
        for file in files:
            file.seek(-64, 2)
        assert [file.read() for file in files] == [expected(i)[-64:] for i in range(3)]


def test_directory_budget(address):
    with SeaweedFileSystem(address, root="/bench128", directory_max_entries=16) as fs:
        assert fs.info("/f00000")["size"] == 4096
        with pytest.raises(OSError):
            fs.ls("/")


def test_read_only(address):
    with SeaweedFileSystem(
        address, root="/bench128", cache_bytes=1 << 20, cache_ttl=10
    ) as fs:
        for change in [
            lambda: fs.pipe_file("/blocked", b"no"),
            lambda: fs.mkdir("/blocked"),
            lambda: fs.rm_file("/f00001"),
        ]:
            with pytest.raises(OSError) as failed:
                change()
            assert failed.value.errno == errno.EROFS
        assert not fs.exists("/blocked")
        assert fs.cat_file("/f00001") == expected(1)


@pytest.mark.parametrize("expand", [False, True])
def test_mixed_authorities(address, expand):
    with pytest.raises(ValueError, match="host|authority"):
        fs, _, paths = fsspec.core.get_fs_token_paths(
            [
                f"vseaweedfs://{address}/bench128/f00000",
                "vseaweedfs://other:18888/bench128/f00001",
            ],
            expand=expand,
        )
        # With expansion off fsspec returns unexpanded paths. The shared
        # engine validates their retained authorities on first use.
        with fs:
            fs.cat(paths)


def test_bulk_after_fork(address):
    import subprocess
    import sys

    subprocess.run(
        [
            sys.executable,
            "-c",
            """import os, sys
from vseaweedfs import SeaweedFileSystem

with SeaweedFileSystem(sys.argv[1],root="/bench16") as fs:
    paths = ["/f00000","/f00001"]
    before = fs.cat(paths)
    child = os.fork()
    if child == 0:
        try:
            assert fs.read_metrics()["volume"] == 0
            ok = fs.cat(paths) == before and fs.read_metrics()["volume"] > 0
        except BaseException:
            os._exit(2)
        os._exit(0 if ok else 1)
    assert os.waitpid(child,0)[1]==0
    assert fs.cat(paths)==before
""",
            address,
        ],
        timeout=30,
        check=True,
    )


def test_blockcache_does_not_cross_roots(address, tmp_path):
    for root, size in [("/bench128", 4096), ("/bench16", 1 << 20)]:
        with SeaweedFileSystem(address, root=root) as fs:
            cached = fsspec.filesystem(
                "blockcache",
                fs=fs,
                cache_storage=str(tmp_path),
                check_files=False,
                skip_instance_cache=True,
            )
            with cached.open("/f00000", "rb", block_size=4096) as stream:
                assert len(stream.read()) == size


def test_writer_requires_explicit_secure_options():
    for invalid in (1, "false", None):
        with pytest.raises(TypeError, match="writable"):
            SeaweedFileSystem(writable=invalid)
    options = dict(
        ca_file="ca",
        cert_file="cert",
        key_file="key",
        token_file="token",
        volume_endpoints=["localhost:18097"],
    )
    for key in options:
        with pytest.raises(ValueError, match="mutual TLS"):
            SeaweedFileSystem(writable=True, **{**options, key: None})
    for invalid in [
        dict(fallback_filers=["localhost:28897"]),
        dict(cache_bytes=4096, cache_ttl=1),
        dict(watch_metadata=True),
        dict(use_listings_cache=True),
    ]:
        with pytest.raises(ValueError, match="one filer"):
            SeaweedFileSystem(writable=True, **options, **invalid)
