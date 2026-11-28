"""Production-review regressions for staging ownership and file lifecycles."""

import errno
import multiprocessing
import os
import subprocess
import sys
import tempfile
import textwrap
from contextlib import ExitStack

import pytest


@pytest.fixture(params=["dummy_fs", "nfs_fs"])
def fs(request):
    return request.getfixturevalue(request.param)


@pytest.mark.parametrize("mode", ["wb", "xb"])
@pytest.mark.parametrize("kind", ["file", "symlink"])
@pytest.mark.parametrize("failure", ["collision", "disconnect"])
def test_failed_stage_open_never_removes_unowned_path(
    fs, monkeypatch, mode, kind, failure
):
    file = fs.open("/destination", mode, autocommit=False)
    file.write(b"transaction payload")
    fs.pipe_file("/competitor", b"keep competitor")
    if kind == "file":
        fs.pipe_file(file.temp_path, b"keep staging name")
    else:
        fs.symlink("competitor", file.temp_path)
    native_open = fs._client.open

    def disconnect(path, mode, **kwargs):
        if path == fs._native_path(file.temp_path):
            raise ConnectionError("unacknowledged stage open")
        return native_open(path, mode, **kwargs)

    if failure == "disconnect":
        monkeypatch.setattr(fs._client, "open", disconnect)
    try:
        with pytest.raises(
            ConnectionError if failure == "disconnect" else FileExistsError
        ):
            file.commit()
        file.discard()
        if kind == "file":
            assert fs.cat_file(file.temp_path) == b"keep staging name"
        else:
            assert fs.readlink(file.temp_path) == "competitor"
        assert fs.cat_file("/competitor") == b"keep competitor"
        assert not fs.exists("/destination")
        assert not fs._client._fds
    finally:
        file.discard()


@pytest.mark.parametrize("outer_start", ["context", "manual"])
@pytest.mark.parametrize("inner_start", ["context", "manual"])
def test_nested_start_preserves_outer_transaction(fs, outer_start, inner_start):
    with ExitStack() as stack:
        if outer_start == "context":
            outer = stack.enter_context(fs.transaction)
        else:
            outer = fs.start_transaction()
            stack.push(outer)
        fs.pipe_file("/first", b"staged before nested start")

        with pytest.raises(RuntimeError, match="transaction is already active"):
            if inner_start == "context":
                with fs.transaction:
                    pass
            else:
                fs.start_transaction()

        assert fs.transaction is outer
        assert not fs.exists("/first")
        fs.pipe_file("/second", b"staged after nested start")

    assert fs.cat_file("/first") == b"staged before nested start"
    assert fs.cat_file("/second") == b"staged after nested start"
    assert not fs._client._fds


@pytest.mark.parametrize("threshold", [4, 4096])
@pytest.mark.parametrize("explicit", [False, True])
def test_staged_truncate_growth_zero_fills_without_moving_cursor(
    fs, threshold, explicit
):
    fs.transaction_spool_threshold = threshold
    fs.pipe_file("/target", b"old")
    with fs.transaction:
        with fs.open("/target", "wb") as writer:
            writer.write(b"abc")
            position = 1 if explicit else 9
            writer.seek(position)
            assert writer.truncate(9 if explicit else None) == 9
            assert writer.tell() == position
        assert fs.cat_file("/target") == b"old"
    assert fs.cat_file("/target") == b"abc" + b"\0" * 6
    assert not fs._client._fds


def test_failed_spool_rollover_never_publishes_unacknowledged_bytes(fs, monkeypatch):
    fs.transaction_spool_threshold = 4
    fs.pipe_file("/target", b"old")
    allocation = MemoryError("transaction spool rollover allocation failed")

    def fail_rollover(*args, **kwargs):
        raise allocation

    with pytest.raises(MemoryError) as publication:
        with fs.transaction:
            with fs.open("/target", "wb") as writer:
                assert writer.write(b"good") == 4
                with monkeypatch.context() as patch:
                    patch.setattr(tempfile, "TemporaryFile", fail_rollover)
                    with pytest.raises(MemoryError) as failed_write:
                        writer.write(b"unacknowledged")
                assert failed_write.value is allocation
            assert fs.cat_file("/target") == b"old"
    assert publication.value is allocation
    assert fs.cat_file("/target") == b"old"
    assert fs.ls("/", detail=False) == ["nfs4:///target"]
    assert not fs._client._fds


@pytest.mark.parametrize("operation", ["truncate", "flush"])
def test_staged_text_writer_rejects_data_after_spool_failure(
    fs, monkeypatch, operation
):
    fs.transaction_spool_threshold = 4
    fs.pipe_file("/target", b"old")
    allocation = OSError(errno.ENOSPC, "transaction spool allocation failed")

    def fail_rollover(*args, **kwargs):
        raise allocation

    with pytest.raises(OSError) as transaction_error:
        with fs.transaction:
            with fs.open("/target", "wt") as writer:
                assert writer.write("good") == 4
                writer.flush()
                if operation == "flush":
                    writer.write("buffered")
                with monkeypatch.context() as patch:
                    patch.setattr(tempfile, "TemporaryFile", fail_rollover)
                    with pytest.raises(OSError) as operation_error:
                        if operation == "truncate":
                            writer.truncate(9)
                        else:
                            writer.flush()
                assert operation_error.value is allocation
                with pytest.raises(OSError) as write_error:
                    writer.write("unacknowledged")
                assert write_error.value is allocation
    assert transaction_error.value is allocation
    assert fs.cat_file("/target") == b"old"
    assert not fs._client._fds


def test_transaction_remains_active_during_publication(dummy_fs, monkeypatch):
    with dummy_fs.transaction as transaction:
        dummy_fs.pipe_file("/target", b"staged")
        file = transaction.files[0]
        prepare = file.prepare

        def prepare_with_nested_start():
            with pytest.raises(RuntimeError, match="transaction is already active"):
                dummy_fs.start_transaction()
            return prepare()

        monkeypatch.setattr(file, "prepare", prepare_with_nested_start)

    assert dummy_fs.cat_file("/target") == b"staged"

    next_transaction = dummy_fs.start_transaction()
    assert next_transaction is not transaction
    dummy_fs.pipe_file("/next", b"next")
    assert not dummy_fs.exists("/next")
    dummy_fs.end_transaction()
    assert dummy_fs.cat_file("/next") == b"next"


def _run_transaction_child(action):
    child = multiprocessing.get_context("fork").Process(target=action)
    child.start()
    try:
        child.join(5)
        assert child.exitcode == 0
    finally:
        if child.is_alive():
            child.kill()
            child.join(5)


@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires fork")
def test_collecting_inherited_transaction_does_not_flush_parent_spool(tmp_path):
    script = textwrap.dedent("""
        import gc
        import os
        import sys
        import weakref

        import fsspec
        import nfs4fs

        fs = fsspec.filesystem(
            "nfs4", backend="dummy", dummy_root=sys.argv[1],
            transaction_spool_threshold=2, skip_instance_cache=True,
        )
        transaction = fs.start_transaction()
        file = fs.open("/staged", "wb")
        file.write(b"abcdef")
        file.write(b"gh")
        assert file._spool._rolled

        child = os.fork()
        if child == 0:
            ref = weakref.ref(file)
            del file, transaction, fs
            gc.collect()
            os._exit(int(ref() is not None))
        assert os.waitpid(child, 0)[1] == 0

        file.close()
        transaction.complete()
        assert fs.cat_file("/staged") == b"abcdefgh"
        fs.close()
        """)
    subprocess.run(
        [sys.executable, "-c", script, str(tmp_path / "remote")],
        check=True,
        timeout=10,
    )


@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires fork")
@pytest.mark.parametrize(
    "mode,compression", [("wb", None), ("wt", None), ("wb", "gzip")]
)
def test_forked_staged_writer_cannot_touch_parent_spool(dummy_fs, mode, compression):
    import gzip

    fs = dummy_fs
    fs.transaction_spool_threshold = 2
    payload = b"abcdefgh" if "b" in mode else "abcdefgh"
    with fs.transaction as transaction:
        writer = fs.open("/staged", mode, compression=compression)
        file = transaction.files[0]
        writer.write(payload[:6])
        writer.flush()
        writer.write(payload[6:])
        assert file._spool._rolled

        def close_inherited_writer():
            for operation in (
                lambda: writer.write(payload),
                writer.flush,
                lambda: file.seek(0),
                lambda: file.truncate(0),
                file.tell,
                file.prepare,
            ):
                with pytest.raises(ConnectionError, match="after fork"):
                    operation()
            if writer is file:
                writer.close()
            else:
                with pytest.raises(ConnectionError, match="after fork"):
                    writer.close()
            assert file.closed and file._spool.closed
            file.discard()
            with pytest.raises(ConnectionError, match="after fork"):
                transaction.complete()

        _run_transaction_child(close_inherited_writer)
        assert not fs.exists("/staged")
        writer.close()
    data = fs.cat_file("/staged")
    if compression:
        data = gzip.decompress(data)
    assert data == (payload if "b" in mode else payload.encode())


@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires fork")
@pytest.mark.parametrize("commit", [False, True])
def test_forked_transaction_cannot_publish_or_remove_parent_stage(dummy_fs, commit):
    fs = dummy_fs
    fs.transaction_spool_threshold = 2
    with fs.transaction as transaction:
        writer = fs.open("/staged", "wb")
        writer.write(b"parent stage")
        writer.prepare()
        stage = writer.temp_path
        assert fs.exists(stage)

        def finish_inherited_transaction():
            with pytest.raises(ConnectionError, match="after fork"):
                writer.finalize()
            if commit:
                with pytest.raises(ConnectionError, match="after fork"):
                    transaction.complete()
            else:
                transaction.complete(commit=False)
            assert writer.closed and writer._spool.closed
            writer.discard()

        _run_transaction_child(finish_inherited_transaction)
        assert fs.cat_file(stage) == b"parent stage"
        assert not fs.exists("/staged")
        writer.close()
    assert fs.cat_file("/staged") == b"parent stage"
    assert not fs.exists(stage)


def test_transactional_rolled_spool_completes_short_write(dummy_fs, monkeypatch):
    fs = dummy_fs
    fs.transaction_spool_threshold = 2
    with fs.transaction:
        with fs.open("/staged", "wb") as writer:
            assert writer.write(b"seed") == 4
            assert writer._spool._rolled
            attempts = []
            write = writer._spool.write

            def short_write(data):
                attempts.append(bytes(data))
                return write(data if len(attempts) > 1 else data[:2])

            monkeypatch.setattr(writer._spool, "write", short_write)
            assert writer.write(b"more") == 4
            assert attempts == [b"more", b"re"]
    assert fs.cat_file("/staged") == b"seedmore"


@pytest.mark.parametrize("legacy", [False, True])
def test_transactional_append_does_not_wait_for_fifo_peer(tmp_path, legacy):
    script = textwrap.dedent("""
        import errno
        import fsspec
        import nfs4fs
        import os
        import sys
        from pathlib import Path

        root = Path(sys.argv[1])
        with fsspec.filesystem(
            "nfs4", backend="dummy", dummy_root=str(root),
            skip_instance_cache=True,
        ) as fs:
            if sys.argv[2] == "True":
                fs._nonblocking_download = False
            os.mkfifo(root / "target")
            try:
                with fs.transaction:
                    fs.open("/target", "ab")
            except OSError as error:
                assert error.errno == errno.EINVAL, error
            else:
                raise AssertionError("transactional append opened a FIFO")
            assert fs.info("/target")["type"] == "fifo"
            assert list(root.iterdir()) == [root / "target"]
            assert not fs._client._fds
            assert not fs._intrans
        """)
    result = subprocess.run(
        [sys.executable, "-c", script, str(tmp_path), str(legacy)],
        capture_output=True,
        text=True,
        timeout=5,
    )
    assert result.returncode == 0, result.stdout + result.stderr


@pytest.mark.parametrize(
    "first, second",
    [
        ("/out/DATA", "/out/data"),
        ("/out/MISSING/data", "/out/missing/data"),
    ],
)
def test_transaction_rejects_append_destination_case_aliases(
    dummy_fs, monkeypatch, first, second
):
    fs = dummy_fs
    fs.mkdir("/out")
    fs.pipe_file("/out/data", b"original")
    monkeypatch.setattr(
        fs._client, "_directory_ignores_case", lambda path: path == "/out"
    )

    def unexpected_prepare():
        pytest.fail("a conflicting transaction cannot prepare a remote stage")

    with pytest.raises(ValueError, match="single writer"):
        with fs.transaction as transaction:
            with fs.open(first, "ab") as file:
                file.write(b"-first")
            with fs.open(second, "ab") as file:
                file.write(b"-second")
            for file in transaction.files:
                monkeypatch.setattr(file, "prepare", unexpected_prepare)

    assert fs.cat_file("/out/data") == b"original"
    assert fs.ls("/out", detail=False) == ["nfs4:///out/data"]
    assert not fs._client._fds
    assert not fs._intrans


def test_transaction_append_keeps_distinct_hardlink_names(dummy_fs):
    fs = dummy_fs
    fs.pipe_file("/first", b"original")
    fs.hardlink("/first", "/second")

    with fs.transaction:
        with fs.open("/first", "ab") as file:
            file.write(b"-first")
        with fs.open("/second", "ab") as file:
            file.write(b"-second")

    assert fs.cat_file("/first") == b"original-first"
    assert fs.cat_file("/second") == b"original-second"
    assert not fs._client._fds
