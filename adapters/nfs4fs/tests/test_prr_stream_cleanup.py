"""Stream exit preserves failures and owns handles whose CLOSE must retry."""

import bz2
import errno
import gzip
from contextlib import ExitStack

import fsspec
import pytest
from fsspec.compression import compr
from fsspec.core import OpenFile, OpenFiles


@pytest.mark.parametrize(
    "failure_at", ["success", "callback", "cancel", "read", "metadata"]
)
@pytest.mark.parametrize("close_error_type", [OSError, KeyboardInterrupt])
def test_pipelined_failed_close_preserves_primary_and_defers_cleanup(
    tmp_path, monkeypatch, failure_at, close_error_type
):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "root"),
        connection_pool_size=2,
        skip_instance_cache=True,
    ) as fs:
        fs.pipe_file("/data", b"AAAABBBB")
        primary = (
            KeyboardInterrupt("injected cancellation")
            if failure_at == "cancel"
            else (
                RuntimeError("injected callback failure")
                if failure_at == "callback"
                else OSError(errno.EIO, "injected operation failure")
            )
        )
        cleanup = close_error_type("first injected CLOSE failure")
        later_cleanup = close_error_type("later injected CLOSE failure")
        attempted = []
        chunks = []

        def fail_close(fd):
            attempted.append(fd)
            raise cleanup if len(set(attempted)) == 1 else later_cleanup

        def fail_operation(*args, **kwargs):
            raise primary

        def receive(offset, data):
            chunks.append((offset, data))
            if failure_at in ("callback", "cancel"):
                raise primary

        with monkeypatch.context() as patch:
            patch.setattr(fs._client, "close", fail_close)
            if failure_at in ("read", "metadata"):
                patch.setattr(
                    fs._client,
                    "pread" if failure_at == "read" else "fstat",
                    fail_operation,
                )
            expected = cleanup if failure_at == "success" else primary
            with pytest.raises(type(expected)) as error:
                fs.read_stream_pipelined(
                    "/data", receive, workers=2, chunk_size=4, max_in_flight=1
                )
            assert error.value is expected
            assert len(set(attempted)) == 2
            assert fs._client._fds
            assert set(fs._client._fds) <= fs._client._deferred_close
        # A subsequent path call owns the retry even though stream readers died.
        assert fs.info("/data")["size"] == 8
        assert not fs._client._fds
        assert not fs._client._deferred_close
        assert fs.cat_file("/data") == b"AAAABBBB"
        if failure_at == "success":
            assert chunks == [(0, b"AAAA"), (4, b"BBBB")]


@pytest.mark.parametrize("codec", [None, "gzip"])
@pytest.mark.parametrize("body_fails", [False, True])
def test_text_context_defers_close_interrupted_before_native_dispatch(
    dummy_fs, monkeypatch, codec, body_fails
):
    fs = dummy_fs
    payload = b"first\nsecond\n"
    encoded = gzip.compress(payload) if codec else payload
    fs.pipe_file("/data", encoded)
    pool = fs._client
    primary = RuntimeError("context body failed")
    cleanup = KeyboardInterrupt("interrupted while waiting for close owner")
    attempts = []

    def interrupt_close(owner, tokens, **kwargs):
        attempts.extend(tokens)
        raise cleanup

    expected = RuntimeError if body_fails else KeyboardInterrupt
    with monkeypatch.context() as patch:
        # Fail before the pool's native close dispatch can record deferral.
        patch.setattr(pool, "_close_live_tokens", interrupt_close)
        with pytest.raises(expected) as caught:
            with fs.open("/data", "rt", compression=codec) as stream:
                assert next(stream) == "first\n"
                (token,) = pool._fds
                if body_fails:
                    raise primary
        assert caught.value is (primary if body_fails else cleanup)
        if body_fails:
            assert primary.__cause__ is cleanup
        assert attempts == [token]
        assert set(pool._fds) == pool._deferred_close == {token}
    assert fs.info("/data")["size"] == len(encoded)
    assert not pool._fds and not pool._deferred_close
    stream.close()
    assert stream.closed


@pytest.mark.parametrize("codec", [None, "gzip"])
def test_interrupted_text_member_exit_retains_group_close_request(
    dummy_fs, monkeypatch, codec
):
    fs = dummy_fs
    paths = ["/first", "/second"]
    payloads = [b"first\n", b"second\n"]
    fs.pipe(
        {
            path: gzip.compress(data) if codec else data
            for path, data in zip(paths, payloads)
        }
    )
    files = fs.open_many(
        [OpenFile(fs, path, "rt", compression=codec) for path in paths]
    )
    first, second = files
    raw_first, raw_second = files.raw_files
    first_token, second_token = raw_first._fd, raw_second._fd
    pool = fs._client
    primary = RuntimeError("first context body failed")
    cleanup = KeyboardInterrupt("first close interrupted before binary cleanup")

    def interrupt_close():
        raise cleanup

    with monkeypatch.context() as patch:
        patch.setattr(first, "close", interrupt_close)
        with pytest.raises(RuntimeError) as caught:
            with first:
                assert next(first) == "first\n"
                raise primary
        assert caught.value is primary and primary.__cause__ is cleanup
        assert set(pool._fds) == {first_token, second_token}
        assert pool._deferred_close == {first_token}
        assert not second.closed

    with second:
        assert next(second) == "second\n"
    assert second.closed
    assert not pool._fds and not pool._deferred_close
    first.close()
    assert first.closed


@pytest.mark.parametrize("failure_at", ["first", "last", "unbound"])
def test_failed_text_close_defers_reopened_descriptor(
    dummy_fs, monkeypatch, failure_at
):
    fs = dummy_fs
    paths = ["/first", "/second"]
    fs.pipe({"/first": b"first", "/second": b"second"})
    files = fs.open_many([OpenFile(fs, path, "rt") for path in paths])
    first, second = files
    raw, sibling = (file._raw for file in files.raw_files)
    pool = fs._client
    initial_fd = raw._fd
    cleanup = KeyboardInterrupt("close interrupted after reconnect and reopen")
    reopened = []

    if failure_at == "last":
        second.close()
        assert pool.descriptor_valid(sibling._fd)
    elif failure_at == "unbound":
        pool.reconnect_descriptor(initial_fd)
        fs.mv("/first", "/moved")
        with pytest.raises(OSError) as stale:
            raw._ensure_open()
        assert stale.value.errno == errno.ESTALE
        assert raw._fd is None
        fs.mv("/moved", "/first")

    def interrupt_close():
        pool.reconnect_descriptor(initial_fd)
        reopened.append(raw._ensure_open())
        raise cleanup

    with monkeypatch.context() as patch:
        patch.setattr(first, "close", interrupt_close)
        with pytest.raises(KeyboardInterrupt) as caught:
            with first:
                pass
        assert caught.value is cleanup
        (new_fd,) = reopened
        assert new_fd != initial_fd and not pool.descriptor_valid(initial_fd)
        assert pool.descriptor_valid(new_fd)
        assert pool._deferred_close == {new_fd}

    fs.commit_many(files)
    assert not pool._fds and not pool._deferred_close


@pytest.mark.parametrize("body_fails", [False, True])
def test_fsspec_open_close_interrupt_preserves_failure_and_defers_handle(
    tmp_path, monkeypatch, body_fails
):
    entry = fsspec.open(
        "nfs4:///data",
        "rt",
        backend="dummy",
        dummy_root=str(tmp_path / "root"),
        skip_instance_cache=True,
    )
    with entry.fs as fs:
        fs.pipe_file("/data", b"data")
        pool = fs._client
        primary = RuntimeError("lazy context body failed")
        cleanup = KeyboardInterrupt("interrupted while waiting for close owner")

        def interrupt_close(*args, **kwargs):
            raise cleanup

        with monkeypatch.context() as patch:
            patch.setattr(pool, "_close_live_tokens", interrupt_close)
            with pytest.raises(
                RuntimeError if body_fails else KeyboardInterrupt
            ) as caught:
                if body_fails:
                    with entry as reader:
                        assert reader.read() == "data"
                        raise primary
                else:
                    assert entry.open().read() == "data"
                    entry.close()
            assert caught.value is (primary if body_fails else cleanup)
            if body_fails:
                assert primary.__cause__ is cleanup
            assert len(pool._fds) == 1
            assert set(pool._fds) == pool._deferred_close
        assert fs.info("/data")["size"] == 4
        assert not pool._fds and not pool._deferred_close
        entry.close()
        assert not entry.fobjects
        with entry as reader:
            assert reader.read() == "data"


@pytest.mark.parametrize("protocol", ["nfs4", "vfsi", "blockcache"])
def test_fsspec_open_inferred_codec_obeys_decoded_read_limit(tmp_path, protocol):
    options = dict(
        backend="dummy",
        dummy_root=str(tmp_path / "root"),
        read_all_max_total_bytes=128,
        skip_instance_cache=True,
    )
    if protocol == "blockcache":
        entry = fsspec.open(
            "blockcache::nfs4:///data.gz",
            "rb",
            compression="infer",
            nfs4=options,
            blockcache=dict(cache_storage=str(tmp_path / "cache")),
        )
    else:
        entry = fsspec.open(
            f"{protocol}:///data.gz", "rb", compression="infer", **options
        )
    with entry.fs.fs if protocol == "blockcache" else entry.fs as fs:
        fs.pipe_file("/data.gz", gzip.compress(b"p" * 10000))
        with entry as reader:
            with pytest.raises(OSError) as caught:
                reader.read()
            assert caught.value.errno == errno.EFBIG
            assert reader.read(4) == b"pppp"
        assert not fs._client._fds


@pytest.mark.parametrize("entry_type", ["subclass", "custom_close", "local"])
def test_fsspec_lazy_open_preserves_nonstock_entries(dummy_fs, tmp_path, entry_type):
    class CustomOpenFile(OpenFile):
        def close(self):
            closed.append(True)
            return super().close()

    closed = []
    if entry_type == "local":
        path = tmp_path / "local"
        path.write_bytes(b"data")
        entry = fsspec.open(str(path), "rt")
    else:
        dummy_fs.pipe_file("/data", b"data")
        entry = (CustomOpenFile if entry_type == "subclass" else OpenFile)(
            dummy_fs, "/data", "rt"
        )
        if entry_type == "custom_close":
            close = entry.close

            def custom_close():
                closed.append(True)
                return close()

            entry.close = custom_close
    with entry as reader:
        assert reader.read() == "data"
        assert len(entry.fobjects) == 2
    assert not entry.fobjects
    assert closed == ([] if entry_type == "local" else [True])


def test_fsspec_lazy_failed_reopen_keeps_original_chain_and_glob_diagnostic(dummy_fs):
    fs = dummy_fs
    path = "/literal[ab]"
    fs.pipe_file(path, b"data")
    entry = OpenFile(fs, path, "rt")
    original = entry.open()
    objects = entry.fobjects
    try:
        fs.rm_file(path)
        with pytest.raises(FileNotFoundError, match="expand=True") as caught:
            entry.open()
        assert isinstance(caught.value.__cause__, FileNotFoundError)
        assert entry.fobjects is objects
        assert original.read() == "data"
    finally:
        entry.close()
    assert not fs._client._fds


@pytest.mark.parametrize(
    "data", [b"two codec layers", b"p" * 10000], ids=["small", "too_large"]
)
@pytest.mark.parametrize(
    "route", ["scalar", "group", "target_transaction", "cache_transaction"]
)
def test_fsspec_lazy_open_retains_configured_and_explicit_cache_codecs(
    tmp_path, data, route
):
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "root"),
        skip_instance_cache=True,
        read_all_max_total_bytes=128,
    ) as fs:
        paths = ["/first", "/second"]
        fs.pipe({path: gzip.compress(bz2.compress(data)) for path in paths})
        cache = fsspec.filesystem(
            "blockcache",
            fs=fs,
            cache_storage=str(tmp_path / "cache"),
            compression="gzip",
            skip_instance_cache=True,
        )
        entries = [OpenFile(cache, path, "rb", compression="bz2") for path in paths]
        owner = {"target_transaction": fs, "cache_transaction": cache}.get(route)
        with ExitStack() as stack:
            if route == "scalar":
                readers = [stack.enter_context(entries[0])]
            else:
                if owner is not None:
                    stack.enter_context(owner.transaction)
                    entries.append(OpenFile(cache, "/written", "wb"))
                group = OpenFiles(
                    entries, mode="wb" if owner is not None else "rb", fs=cache
                )
                streams = stack.enter_context(group)
                readers = streams[:2]
                if owner is not None:
                    streams[-1].write(b"staged")
                    assert not fs.exists("/written")
            for reader in readers:
                if len(data) > 128:
                    with pytest.raises(OSError) as caught:
                        reader.read()
                    assert caught.value.errno == errno.EFBIG
                    assert reader.read(4) == data[:4]
                else:
                    assert reader.read() == data
        if owner is not None:
            assert fs.cat_file("/written") == b"staged"
        assert not fs._client._fds


@pytest.mark.parametrize("codec", [None, "gzip"])
def test_fsspec_lazy_text_writer_completes_short_writes(dummy_fs, monkeypatch, codec):
    fs = dummy_fs
    write = fs._client.pwrite

    def short_write(fd, data, offset):
        return write(fd, data[:2], offset)

    with monkeypatch.context() as patch:
        patch.setattr(fs._client, "pwrite", short_write)
        with OpenFile(fs, "/data", "wt", compression=codec) as writer:
            assert writer.write("payload") == 7
    data = fs.cat_file("/data")
    assert (gzip.decompress(data) if codec else data) == b"payload"


def test_fsspec_lazy_open_keeps_older_vector_chain(dummy_fs):
    fs = dummy_fs
    fs.pipe({"/first": b"first", "/second": b"second"})
    entries = [OpenFile(fs, path, "rt") for path in ["/first", "/second"]]
    group = fs.open_many(OpenFiles(entries, mode="rt", fs=fs))
    older_objects = entries[0].fobjects
    pool = fs._client
    try:
        older_tokens = set(pool._fds)
        assert len(older_tokens) == 2
        with entries[0] as reader:
            assert reader is not group[0]
            assert reader.read() == "first"
        assert not entries[0].fobjects
        assert older_objects
        assert set(pool._fds) == older_tokens
        assert [reader.read() for reader in group] == ["first", "second"]
    finally:
        fs.commit_many(group)
    assert not older_objects and not pool._fds


@pytest.mark.parametrize("cache_owned", [False, True])
def test_lazy_codec_setup_failure_leaves_existing_transaction_append(
    dummy_fs, monkeypatch, tmp_path, cache_owned
):
    target = dummy_fs
    cache = fsspec.filesystem(
        "blockcache",
        fs=target,
        cache_storage=str(tmp_path / "cache"),
        compression="gzip",
        skip_instance_cache=True,
    )
    owner = cache if cache_owned else target
    target.pipe_file("/data", b"seed")
    failed_setup = OSError(errno.EIO, "codec initialization failed")

    def fail_setup(file, mode):
        raise failed_setup

    codec = "test-codec-setup-failure"
    monkeypatch.setitem(compr, codec, fail_setup)
    entry = OpenFile(cache, "/data", "wt", compression=codec)
    with owner.transaction as transaction:
        with owner.open("/data", "ab") as writer:
            writer.write(b"+healthy")
        (retained,) = transaction.files
        with pytest.raises(OSError) as caught:
            entry.open()
        assert caught.value is failed_setup
        assert not entry.fobjects
        assert list(transaction.files) == [retained]
        assert target.cat_file("/data") == b"seed"
    assert target.cat_file("/data") == b"seed+healthy"
    assert target.ls("/", detail=False) == ["nfs4:///data"]
