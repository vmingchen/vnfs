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
from vfsi_fsspec import VfsiFile
from vfsi_fsspec._fs import _RawVfsiFile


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


@pytest.mark.parametrize("mode", ["wb", "xb"])
@pytest.mark.parametrize("retry", ["manual", "transaction"])
def test_published_transaction_writer_retries_only_cleanup(
    fs, monkeypatch, mode, retry
):
    fs.transaction_spool_threshold = 4
    attempts = []
    method = "rename_many" if mode == "wb" else "hardlink"
    publish = getattr(fs._client, method)

    def record(*args):
        attempts.append(args)
        return publish(*args)

    monkeypatch.setattr(fs._client, method, record)
    with fs.transaction:
        writer = fs.open("/target", mode)
        writer.write(b"published")
        close = writer._spool.close

        def fail_once():
            monkeypatch.setattr(writer._spool, "close", close)
            raise OSError(errno.EIO, "spool close failed")

        monkeypatch.setattr(writer._spool, "close", fail_once)
        with pytest.raises(OSError, match="spool close failed"):
            writer.commit()
        assert fs.cat_file("/target") == b"published"

        # This write is outside the transaction and must survive either retry.
        with fs.open("/target", "wb", autocommit=True) as other:
            other.write(b"independent update")
        if retry == "manual":
            writer.commit()

    assert len(attempts) == 1
    assert writer.closed and writer._spool.closed
    assert fs.cat_file("/target") == b"independent update"
    assert not fs.exists(writer.temp_path)
    assert not fs._client._fds


def test_published_writer_still_rejects_conflicting_staged_append(fs, monkeypatch):
    fs.pipe_file("/target", b"original")
    with pytest.raises(ValueError, match="single writer"):
        with fs.transaction:
            writer = fs.open("/target", "wb")
            writer.write(b"published")
            # This append captured the old contents before the overwrite.
            with fs.open("/target", "ab") as append:
                append.write(b"-tail")

            def fail_close():
                raise OSError(errno.EIO, "spool close failed")

            with monkeypatch.context() as patch:
                patch.setattr(writer._spool, "close", fail_close)
                with pytest.raises(OSError, match="spool close failed"):
                    writer.commit()
            assert fs.cat_file("/target") == b"published"

    assert writer.closed and writer._spool.closed
    assert fs.cat_file("/target") == b"published"
    assert not fs.exists(writer.temp_path)
    assert not fs._client._fds


@pytest.mark.parametrize("interrupt_at", ["initialize", "tell", "write"])
@pytest.mark.parametrize("fail_close", [False, True])
def test_staged_stream_interruption_keeps_descriptor_cleanup(
    fs, monkeypatch, interrupt_at, fail_close
):
    writer = fs.open("/target", "wb", autocommit=False)
    writer.write(b"staged")
    interrupted = KeyboardInterrupt("staged stream interrupted")
    close_error = OSError(errno.EIO, "stage descriptor close failed")
    initialize = VfsiFile.__init__
    tell = _RawVfsiFile.tell
    write = VfsiFile.write
    close_attempts = []
    deferred = []
    defer_close = fs._client.defer_close_many

    def interrupt(file, filesystem, path, *args, **kwargs):
        if path == writer.temp_path:
            raise interrupted
        return initialize(file, filesystem, path, *args, **kwargs)

    def interrupt_tell(file):
        if file.path == writer.temp_path:
            raise interrupted
        return tell(file)

    def interrupt_write(file, data):
        if file.path == writer.temp_path:
            raise interrupted
        return write(file, data)

    def fail(fd):
        close_attempts.append(fd)
        raise close_error

    def record_deferred(tokens):
        deferred.append(set(tokens))
        return defer_close(tokens)

    with monkeypatch.context() as patch:
        if interrupt_at == "initialize":
            patch.setattr(VfsiFile, "__init__", interrupt)
        elif interrupt_at == "tell":
            patch.setattr(_RawVfsiFile, "tell", interrupt_tell)
        else:
            patch.setattr(VfsiFile, "write", interrupt_write)
        if fail_close:
            patch.setattr(fs._client, "close", fail)
            patch.setattr(fs._client, "defer_close_many", record_deferred)
        with pytest.raises(KeyboardInterrupt) as error:
            writer.commit()
        assert error.value is interrupted
        assert set(fs._client._fds) == fs._client._deferred_close
        if fail_close:
            assert error.value.__cause__ is close_error
            assert len(close_attempts) == 1
            assert deferred == [set(close_attempts)]
    writer.discard()
    fs._client._retry_deferred_closes()
    assert not fs.exists(writer.temp_path)
    assert not fs.exists("/target")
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


def test_staged_replacement_requires_existing_mode(dummy_fs, monkeypatch):
    fs = dummy_fs
    fs.pipe_file("/target", b"retained")
    file = fs.open("/target", "wb", autocommit=False)
    file.write(b"replacement")
    stat = fs._client.stat

    def stat_without_mode(path):
        attrs = stat(path)
        return {name: value for name, value in attrs.items() if name != "mode"}

    try:
        with monkeypatch.context() as patch:
            patch.setattr(fs._client, "stat", stat_without_mode)
            with pytest.raises(OSError) as caught:
                file.prepare()
            assert caught.value.errno == errno.EIO
            assert caught.value.filename == "/target"
        assert not file._stage_owned
        assert not fs.exists(file.temp_path)
        assert fs.cat_file("/target") == b"retained"
    finally:
        file.discard()


@pytest.mark.parametrize("operation", ["pipe", "put"])
def test_transactional_bulk_write_invalidates_cache_only_on_publication(
    dummy_fs, tmp_path, monkeypatch, operation
):
    fs = dummy_fs
    fs.pipe_file("/target", b"old")
    original_listing = fs.ls("/")
    source = tmp_path / "input"
    source.write_bytes(b"replacement payload")
    invalidations = []
    invalidate = fs._invalidate_namespace

    def invalidate_on_publish(paths, evict_listings=True, *, follow_final=True):
        if fs._intrans and not evict_listings:
            raise OSError(errno.EIO, "persistent cache could not be invalidated")
        invalidations.append(fs._intrans)
        return invalidate(paths, evict_listings, follow_final=follow_final)

    monkeypatch.setattr(fs, "_invalidate_namespace", invalidate_on_publish)
    with fs.transaction:
        if operation == "pipe":
            fs.pipe({"/target": b"replacement payload"})
        else:
            fs.put([source], ["/target"])

        assert invalidations == []
        assert fs.ls("/") == original_listing
        assert fs.cat_file("/target") == b"old"

    assert invalidations and not any(invalidations)
    assert fs.ls("/")[0]["size"] == len(b"replacement payload")
    assert fs.cat_file("/target") == b"replacement payload"


def test_pipe_rechecks_transaction_after_callback_setup(dummy_fs, tmp_path):
    import fsspec
    from fsspec.callbacks import Callback

    fs = dummy_fs
    fs.pipe_file("/target", b"old")
    cached = fsspec.filesystem(
        "blockcache",
        fs=fs,
        cache_storage=str(tmp_path / "cache"),
        cache_check=0,
        expiry_time=0,
        check_files=False,
        skip_instance_cache=True,
    )

    class CommitDuringSetup(Callback):
        def set_size(self, size):
            fs.end_transaction()
            return super().set_size(size)

    try:
        with cached.open("/target", "rb") as file:
            assert file.read() == b"old"
        fs.start_transaction()
        fs.pipe_file("/target", b"new", callback=CommitDuringSetup())
        with cached.open("/target", "rb") as file:
            assert file.read() == b"new"
        assert fs.cat_file("/target") == b"new"
    finally:
        cached.clear_cache()


@pytest.mark.parametrize("operation", ["pipe", "batched_put", "streamed_put"])
@pytest.mark.parametrize("phase", ["setup", "first_chunk", "completion"])
def test_staged_write_rejects_commit_during_progress(
    dummy_fs, tmp_path, operation, phase
):
    from fsspec.callbacks import Callback

    fs = dummy_fs
    fs.transfer_chunk_size = 4
    source = tmp_path / "source"
    source.write_bytes(b"unpublished")
    if operation == "streamed_put":
        fs.max_batch_bytes = 4

    class Child(Callback):
        def set_size(self, size):
            if phase == "setup":
                fs.end_transaction()
            return super().set_size(size)

        def relative_update(self, inc=1):
            if phase == "first_chunk":
                fs.end_transaction()
            return super().relative_update(inc)

    class Parent(Callback):
        def branched(self, path_1, path_2, **kwargs):
            return Child()

        def relative_update(self, inc=1):
            if phase == "completion":
                fs.end_transaction()
            return super().relative_update(inc)

    with fs.transaction:
        fs.pipe_file("/prior", b"keep")
        with pytest.raises(
            RuntimeError, match="cannot complete a transaction during a managed write"
        ):
            if operation == "pipe":
                fs.pipe({"/target": b"unpublished"}, callback=Parent())
            else:
                fs.put([source], ["/target"], callback=Parent())
        assert not fs.exists("/target")
    assert fs.cat_file("/prior") == b"keep"
    assert not fs.exists("/target")
    assert not fs._client._fds


@pytest.mark.parametrize("manual", [True, False])
@pytest.mark.parametrize("alias", [True, False])
def test_append_snapshot_cannot_replace_newer_manual_publication(
    dummy_fs, manual, alias
):
    fs = dummy_fs
    fs.mkdir("/dir")
    fs.symlink("/dir", "/alias")
    fs.pipe_file("/dir/file", b"original")
    with pytest.raises(ValueError, match="single writer"):
        with fs.transaction:
            writer = fs.open("/dir/file", "wb")
            writer.write(b"published")
            append = fs.open("/alias/file" if alias else "/dir/file", "ab")
            append.write(b"-tail")
            writer.commit()
            if manual:
                append.commit()
                pytest.fail("manual append replaced a newer publication")
    assert fs.cat_file("/dir/file") == b"published"
    assert not fs.exists(append.temp_path)


@pytest.mark.parametrize("alias", [True, False])
def test_manual_batch_checks_append_conflict_before_rename(fs, alias):
    fs.mkdir("/dir")
    fs.symlink("/dir", "/alias")
    fs.pipe_file("/dir/file", b"original")
    with pytest.raises(ValueError, match="single writer"):
        with fs.transaction:
            writer = fs.open("/dir/file", "wb")
            writer.write(b"replacement")
            append = fs.open("/alias/file" if alias else "/dir/file", "ab")
            append.write(b"tail")
            writer.prepare()
            append.prepare()
            writer.finalize_many([writer, append])
            pytest.fail("batch published conflicting snapshots")
    assert fs.cat_file("/dir/file") == b"original"


@pytest.mark.parametrize("method", ["rename_many", "hardlink"])
def test_uncertain_publication_invalidates_older_append(fs, monkeypatch, method):
    exclusive = method == "hardlink"
    if not exclusive:
        fs.pipe_file("/file", b"original")
    publish = getattr(fs._client, method)

    def lose_reply(*args):
        publish(*args)
        raise TimeoutError("publication reply lost")

    with pytest.raises(ValueError, match="single writer"):
        with fs.transaction:
            append = fs.open("/file", "ab")
            append.write(b"tail")
            writer = fs.open("/file", "xb" if exclusive else "wb")
            writer.write(b"replacement")
            with monkeypatch.context() as patch:
                patch.setattr(fs._client, method, lose_reply)
                with pytest.raises(TimeoutError):
                    writer.commit()
            writer.discard()
    assert fs.cat_file("/file") == b"replacement"
    assert not fs.exists(writer.temp_path)


def test_partial_rename_invalidates_older_append(dummy_fs):
    fs = dummy_fs
    fs.pipe_file("/file", b"original")
    fs.mkdir("/dir")
    with pytest.raises(ValueError, match="single writer"):
        with fs.transaction:
            append = fs.open("/file", "ab")
            append.write(b"tail")
            first = fs.open("/file", "wb")
            first.write(b"published")
            second = fs.open("/dir", "wb")
            first.prepare()
            second.prepare()
            with pytest.raises(IsADirectoryError):
                first.finalize_many([first, second])
            first.discard()
            second.discard()
            assert fs.cat_file("/file") == b"published"
    assert fs.cat_file("/file") == b"published"


def test_removing_publication_alias_cannot_revive_stale_append(fs):
    fs.mkdir("/dir")
    fs.symlink("/dir", "/alias")
    fs.pipe_file("/dir/file", b"original")
    with pytest.raises(ValueError, match="single writer"):
        with fs.transaction:
            append = fs.open("/dir/file", "ab")
            append.write(b"tail")
            writer = fs.open("/alias/file", "wb")
            writer.write(b"published")
            writer.commit()
            fs.rm("/alias")
    assert fs.cat_file("/dir/file") == b"published"


@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires fork")
@pytest.mark.parametrize("mode", ["wb", "wt"])
def test_inherited_codec_discard_does_not_finalize_into_parent_spool(tmp_path, mode):
    script = textwrap.dedent("""
        import gc
        import os
        import sys

        import nfs4fs

        mode = sys.argv[2]
        def payload(text):
            return text.encode() if mode == "wb" else text

        with nfs4fs.Nfs4FileSystem(
            backend="dummy", dummy_root=sys.argv[1],
            transaction_spool_threshold=2, skip_instance_cache=True,
        ) as fs:
            for codec in ("gzip", "bz2", "xz", "zip"):
                with fs.transaction as transaction:
                    writer = fs.open("/data", mode, compression=codec)
                    writer.write(payload("parent"))
                    writer.flush()
                    writer.write(payload(" tail"))
                    child = os.fork()
                    if child == 0:
                        errors = []
                        sys.unraisablehook = lambda args: errors.append(str(args.exc_value))
                        transaction.complete(commit=False)
                        closed = writer.closed
                        del writer
                        gc.collect()
                        os._exit(int(not closed or bool(errors)))
                    assert os.waitpid(child, 0)[1] == 0, codec
                with fs.open("/data", "rt", compression=codec) as reader:
                    assert reader.read() == "parent tail"
        """)
    subprocess.run(
        [sys.executable, "-Werror::ResourceWarning", "-c", script, str(tmp_path), mode],
        check=True,
        timeout=15,
    )


@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires fork")
@pytest.mark.parametrize("failed", [False, True])
def test_abandoned_transaction_closes_wrappers_before_spool(tmp_path, failed):
    script = textwrap.dedent("""
        import gc
        import os
        import sys
        import weakref

        import nfs4fs

        errors = []
        sys.unraisablehook = lambda args: errors.append(str(args.exc_value))
        for codec in (None, "gzip", "bz2", "xz", "zip"):
            fs = nfs4fs.Nfs4FileSystem(
                backend="dummy", dummy_root=sys.argv[1],
                transaction_spool_threshold=2, skip_instance_cache=True,
            )
            transaction = fs.start_transaction()
            writer = fs.open("/data", "wt", compression=codec, encoding="ascii")
            writer.write("prefix")
            writer.flush()
            writer.write("tail")
            if sys.argv[2] == "True":
                try:
                    writer.write("é")
                except UnicodeEncodeError:
                    pass
            owner = weakref.ref(transaction.files[0])
            child = os.fork()
            del writer, transaction, fs
            gc.collect()
            assert owner() is None, codec
            if child == 0:
                os._exit(int(bool(errors)))
            assert os.waitpid(child, 0)[1] == 0, codec
            assert not errors, (codec, errors)
        """)
    subprocess.run(
        [
            sys.executable,
            "-Werror::ResourceWarning",
            "-c",
            script,
            str(tmp_path),
            str(failed),
        ],
        check=True,
        timeout=15,
    )
    assert not (tmp_path / "data").exists()


@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires fork")
def test_inherited_gzip_discard_after_parent_spool_failure(dummy_fs, monkeypatch):
    def fail(data):
        raise OSError(errno.ENOSPC, "spool full")

    with pytest.raises(OSError) as error:
        with dummy_fs.transaction as transaction:
            writer = dummy_fs.open("/failed", "wb", compression="gzip")
            monkeypatch.setattr(transaction.files[0]._spool, "write", fail)
            with pytest.raises(OSError):
                writer.write(b"payload")
                writer.flush()
            _run_transaction_child(lambda: transaction.complete(commit=False))
    assert error.value.errno == errno.ENOSPC
    assert not dummy_fs.exists("/failed")


@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires fork")
def test_inherited_transaction_never_calls_custom_codec_close(tmp_path):
    script = textwrap.dedent("""
        import gc
        import os
        import sys
        import nfs4fs
        from fsspec.compression import compr

        calls = []

        class Codec:
            def __init__(self, file, mode):
                self.file = file

            def close(self):
                calls.append(os.getpid())

        compr["test-codec"] = Codec
        fs = nfs4fs.Nfs4FileSystem(
            backend="dummy", dummy_root=sys.argv[1], skip_instance_cache=True
        )
        transaction = fs.start_transaction()
        writer = fs.open("/data", "wb", compression="test-codec")
        for explicit in (False, True):
            child = os.fork()
            if child == 0:
                if explicit:
                    try:
                        writer.close()
                    except ConnectionError:
                        assert writer.closed
                    else:
                        os._exit(2)
                del writer, transaction, fs
                gc.collect()
                os._exit(int(bool(calls)))
            assert os.waitpid(child, 0)[1] == 0, explicit
        transaction.complete(commit=False)
        assert calls == [os.getpid()]
        """)
    subprocess.run(
        [sys.executable, "-c", script, str(tmp_path)], check=True, timeout=15
    )
