"""Parallel readers must pin one object across independently opened handles."""

import errno
import subprocess
import sys
import textwrap

import fsspec
import pytest


@pytest.fixture
def fs(tmp_path):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "root"),
        connection_pool_size=2,
        skip_instance_cache=True,
    ) as filesystem:
        yield filesystem


@pytest.mark.parametrize("replace_inode", [False, True])
def test_pipelined_worker_opens_pin_the_same_object(fs, monkeypatch, replace_inode):
    original = b"AAAABBBB"
    replacement = b"CCCCDDDD"
    fs.pipe_file("/data", original)
    open_many = fs._client.open_many

    def mutate_between_opens(paths, modes, **_options):
        first = open_many(paths[:1], modes[:1])
        if replace_inode:
            fs.mv("/data", "/retired")
        fs.pipe_file("/data", replacement)
        return first + open_many(paths[1:], modes[1:])

    monkeypatch.setattr(fs._client, "open_many_independent", mutate_between_opens)
    chunks = []

    def stream():
        return fs.read_stream_pipelined(
            "/data",
            lambda offset, data: chunks.append((offset, data)),
            workers=2,
            chunk_size=4,
            max_in_flight=1,
        )

    if replace_inode:
        with pytest.raises(OSError) as error:
            stream()
        assert error.value.errno == errno.ESTALE
        assert chunks == [(0, b"AAAA")]
        assert fs.cat_file("/retired") == original
    else:
        # In-place changes still use one object; this is not a content snapshot.
        assert stream() == len(replacement)
        assert chunks == [(0, b"CCCC"), (4, b"DDDD")]
    assert fs.cat_file("/data") == replacement
    assert not fs._client._fds


@pytest.mark.parametrize("missing_key", ["fs_id", "fileid"])
def test_pipelined_multiple_workers_require_verifiable_identity(
    fs, monkeypatch, missing_key
):
    fs.pipe_file("/data", b"AAAABBBB")
    fstat = fs._client.fstat

    def missing_identity(fd):
        attrs = fstat(fd)
        attrs.pop(missing_key, None)
        return attrs

    monkeypatch.setattr(fs._client, "fstat", missing_identity)
    chunks = []
    with pytest.raises(OSError) as error:
        fs.read_stream_pipelined(
            "/data",
            lambda offset, data: chunks.append((offset, data)),
            workers=2,
            chunk_size=4,
        )
    assert error.value.errno == errno.ESTALE
    assert chunks == []
    assert not fs._client._fds


@pytest.mark.parametrize("grouped", [False, True])
@pytest.mark.parametrize("legacy", [False, True])
def test_pinned_reader_reconnect_rejects_fifo_replacement(tmp_path, grouped, legacy):
    script = textwrap.dedent("""
        import errno
        import os
        import sys
        from contextlib import ExitStack
        from pathlib import Path

        from fsspec.core import OpenFile, OpenFiles
        from nfs4fs import Nfs4FileSystem

        root = Path(sys.argv[1])
        with Nfs4FileSystem(
            backend="dummy", dummy_root=str(root), skip_instance_cache=True,
        ) as fs, ExitStack() as files:
            fs.pipe({"/data": b"payload", "/sibling": b"healthy"})
            if sys.argv[3] == "True":
                fs._nonblocking_download = False
                fs._nonblocking_reopen_many = False
            else:
                assert fs._nonblocking_download
                assert fs._nonblocking_reopen_many

            if sys.argv[2] == "True":
                entries = [OpenFile(fs, path, "rb") for path in ("/data", "/sibling")]
                reader, sibling = files.enter_context(OpenFiles(entries, mode="rb", fs=fs))
                method = "preadv"
            else:
                reader = files.enter_context(fs.open("/data", "rb", cache_type="none"))
                sibling = None
                method = "pread"

            pool = fs._client
            if fs._nonblocking_download:
                identity = reader._raw._identity
                fstat = pool.fstat

                def simulate_reused_identity(fd):
                    attrs = fstat(fd)
                    if attrs["type"] != "file":
                        attrs["fs_id"], attrs["fileid"] = identity
                    return attrs

                pool.fstat = simulate_reused_identity

            read = getattr(pool, method)
            def lose_session(*args, **kwargs):
                setattr(pool, method, read)
                raise ConnectionError("injected session loss")
            setattr(pool, method, lose_session)

            (root / "data").rename(root / "original")
            os.mkfifo(root / "data")
            try:
                reader.read(1)
            except OSError as error:
                assert error.errno == errno.ESTALE, error
                assert error.filename == "/data"
            else:
                raise AssertionError("reopened a replaced reader")
            if sibling is not None:
                assert sibling.read() == b"healthy"
            files.close()
            assert not pool._fds and not pool._deferred_close
        """)
    result = subprocess.run(
        [
            sys.executable,
            "-c",
            script,
            str(tmp_path / "remote"),
            str(grouped),
            str(legacy),
        ],
        capture_output=True,
        text=True,
        timeout=5,
    )
    assert result.returncode == 0, result.stdout + result.stderr


def test_stale_reader_reopen_defers_unreleased_replacement(dummy_fs, monkeypatch):
    fs = dummy_fs
    pool = fs._client
    fs.pipe_file("/data", b"original")
    with fs.open("/data", "rb", cache_type="none") as reader:
        fs.mv("/data", "/renamed")
        fs.pipe_file("/data", b"replacement")
        pool.reconnect()
        cleanup = OSError(errno.EIO, "unable to close replacement")

        def fail_close(fd):
            raise cleanup

        with monkeypatch.context() as patch:
            patch.setattr(pool, "_close_live_token", fail_close)
            with pytest.raises(OSError) as caught:
                reader.read(1)
            assert caught.value.errno == errno.ESTALE
            assert caught.value.filename == "/data"
            assert reader._fd is None
            assert len(pool._deferred_close) == 1
            assert set(pool._fds) == pool._deferred_close
        assert fs.info("/data")["size"] == len(b"replacement")
        assert not pool._fds and not pool._deferred_close
