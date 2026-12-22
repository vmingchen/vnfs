"""Run unchanged against installed baseline and candidate wheels on a scratch export."""

import json
import signal
import subprocess
import sys
import textwrap

import fsspec
import pytest

from ._servers import nfs_fixture_root


@pytest.fixture
def clients(nfs_parameters):
    host, minor = nfs_parameters
    options = dict(
        host=host,
        minor_version=minor,
        root=nfs_fixture_root("contract"),
        auth="auth_sys",
        skip_instance_cache=True,
    )
    with fsspec.filesystem("nfs4", **options) as fs:
        fs.mkdir("/", create_parents=True)
        try:
            yield fs, options
        finally:
            fs.rm("/", recursive=True)


def test_buffered_and_batched_publication(clients, tmp_path):
    fs, options = clients
    with fsspec.filesystem("nfs4", **options) as observer:
        with fs.open("/first", "wb", write_buffering=True) as f:
            f.write(b"one")
            f.flush()
            assert observer.cat("/first") == b"one"
            f.write(b"two")
        assert observer.cat("/first") == b"onetwo"
        with fs.open("/first", "ab") as f:
            f.write(b"!")
        fs.pipe({"/second": b"second", "/empty": b""})
        local = tmp_path / "input"
        local.write_bytes(b"local")
        fs.put(str(local), "/upload")
        fs.cp_file("/upload", "/copy")
        fs.mv("/copy", "/moved")
        fs.rm("/upload")
        assert not observer.exists("/copy")
        assert not observer.exists("/upload")
        expected = {
            "/first": b"onetwo!",
            "/second": b"second",
            "/empty": b"",
            "/moved": b"local",
        }
        assert observer.cat(list(expected)) == expected
        assert observer.cat_ranges(["/first", "/second"], [3, 1], [6, 4]) == [
            b"two",
            b"eco",
        ]
        with pytest.raises(FileExistsError):
            with fs.open("/first", "xb"):
                pytest.fail("exclusive open replaced an existing file")
        assert observer.cat("/first") == expected["/first"]


def test_transaction_abort_and_commit(clients):
    fs, options = clients
    before = {"/left": b"old", "/right": b"old"}
    after = {"/left": b"new", "/right": b"updated"}
    fs.pipe(before)
    with fsspec.filesystem("nfs4", **options) as observer:
        with pytest.raises(RuntimeError, match="intentional abort"):
            with fs.transaction:
                fs.pipe(after)
                assert observer.cat(list(before)) == before
                raise RuntimeError("intentional abort")
        assert observer.cat(list(before)) == before
        with fs.transaction:
            fs.pipe(after)
        assert observer.cat(list(after)) == after
        assert set(observer.ls("/", detail=False)) == {
            "nfs4://" + path for path in after
        }


@pytest.mark.parametrize("publish_first", [False, True])
def test_killed_publisher_leaves_reconcilable_files(clients, publish_first):
    """Kill a separate client after preparing two files or publishing one.

    Deliberately split publication at a known boundary. The wire fixture
    separately covers losing an acknowledgment while a mutation is in flight.
    """
    fs, options = clients
    fs.pipe({"/a": b"old-a", "/b": b"old-b"})
    child = textwrap.dedent("""
        import json, os, signal, sys
        import fsspec

        options, publish_first = json.loads(sys.argv[1])
        with fsspec.filesystem("nfs4", **options) as fs, fs.transaction:
            staged = []
            for name in ("a", "b"):
                f = fs.open("/" + name, "wb")
                f.write(("new-" + name).encode())
                f.prepare()
                staged.append(f)
            if publish_first:
                staged[0].commit()
            os.kill(os.getpid(), signal.SIGKILL)
        """)
    result = subprocess.run(
        [
            sys.executable,
            *(["-I"] if sys.flags.isolated else []),
            "-c",
            child,
            json.dumps([options, publish_first]),
        ],
        timeout=45,
    )
    assert result.returncode == -signal.SIGKILL
    with fsspec.filesystem("nfs4", **options) as observer:
        contents = observer.cat(observer.ls("/", detail=False))
        assert contents.pop("/a") == (b"new-a" if publish_first else b"old-a")
        assert contents.pop("/b") == b"old-b"
        assert sorted(contents.values()) == (
            [b"new-b"] if publish_first else [b"new-a", b"new-b"]
        )
