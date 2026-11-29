"""Stream exit preserves failures and owns handles whose CLOSE must retry."""

import bz2
import errno
import gzip
from contextlib import ExitStack
from io import BytesIO

import fsspec
import pytest
from fsspec.compression import compr
from fsspec.core import OpenFile, OpenFiles


@pytest.mark.parametrize("route", ["download", "wrappers", "pipeline"])
def test_interrupted_cleanup_registration_keeps_descriptor_ownership(
    dummy_fs, monkeypatch, route
):
    from nfs4fs import _fs as nfs_impl
    from vfsi_fsspec import _fs as shared_impl

    fs = dummy_fs
    fs.pipe_file("/data", b"reader data")
    interrupted = KeyboardInterrupt("cleanup registration interrupted")
    stacks = []

    class InterruptedStack(ExitStack):
        def __enter__(self):
            stacks.append(self)
            return super().__enter__()

        def push(self, callback):
            if self is stacks[0]:
                raise interrupted
            return super().push(callback)

    with monkeypatch.context() as patch:
        if route == "pipeline":
            patch.setattr(nfs_impl, "ExitStack", InterruptedStack)
        else:
            patch.setattr(shared_impl, "ExitStack", InterruptedStack)
        with pytest.raises(KeyboardInterrupt) as error:
            if route == "download":
                fs.get_file("/data", outfile=BytesIO())
            elif route == "wrappers":
                fs.open("/data", "rt")
            else:
                fs.read_stream_pipelined("/data", lambda *_: None, workers=1)
        assert error.value is interrupted
        assert not fs._client._fds
        assert not fs._client._deferred_close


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


@pytest.mark.parametrize("source", ["nfs4", "vfsi", "blockcache"])
@pytest.mark.parametrize("mode", ["rb", "rt"])
def test_fsspec_lazy_read_obeys_decoded_limit(tmp_path, source, mode):
    options = {
        "backend": "dummy",
        "dummy_root": str(tmp_path / "root"),
        "read_all_max_total_bytes": 128,
        "skip_instance_cache": True,
    }
    target = fsspec.filesystem("nfs4", **options)
    try:
        target.pipe_file("/data.gz", gzip.compress(b"x" * 10_000))
        if source == "blockcache":
            wrapped = fsspec.filesystem(
                "blockcache", fs=target, cache_storage=str(tmp_path / "cache")
            )
            entry = OpenFile(wrapped, "/data.gz", mode, compression="gzip")
        else:
            entry = fsspec.open(
                f"{source}:///data.gz", mode, compression="infer", **options
            )
        with entry as stream:
            with pytest.raises(OSError) as error:
                stream.read()
            assert error.value.errno == errno.EFBIG
            assert stream.read(4) == (b"xxxx" if mode == "rb" else "xxxx")
        with entry as stream:
            assert stream.read(4) == (b"xxxx" if mode == "rb" else "xxxx")
        assert not entry.fobjects
        assert not target._client._fds
    finally:
        target.close()


@pytest.mark.parametrize("route", ["direct", "lazy", "group"])
@pytest.mark.parametrize("codec", [None, "gzip"])
def test_text_wrappers_complete_short_writes(dummy_fs, monkeypatch, route, codec):
    fs = dummy_fs
    pwrite = fs._client.pwrite

    def write_prefix(token, data, offset):
        return pwrite(token, data[:2], offset)

    with monkeypatch.context() as patch:
        patch.setattr(fs._client, "pwrite", write_prefix)
        if route == "group":
            entries = [OpenFile(fs, "/data", "wt", compression=codec)]
            files = fs.open_many(entries)
            assert files[0].write("payload") == 7
            fs.commit_many(files)
        else:
            opened = (
                fs.open("/data", "wt", compression=codec)
                if route == "direct"
                else OpenFile(fs, "/data", "wt", compression=codec)
            )
            with opened as stream:
                assert stream.write("payload") == 7

    stored = fs.cat_file("/data")
    assert (gzip.decompress(stored) if codec else stored) == b"payload"
    assert not fs._client._fds


def test_failed_lazy_open_group_preserves_primary_close_error(dummy_fs, monkeypatch):
    fs = dummy_fs
    fs.pipe_file("/present", b"data")
    cleanup = KeyboardInterrupt("interrupted reader cleanup")

    def interrupt_close(*args, **kwargs):
        raise cleanup

    with monkeypatch.context() as patch:
        patch.setattr(fs._client, "_close_live_tokens", interrupt_close)
        with pytest.raises(FileNotFoundError) as error:
            with fs.transaction:
                fs.open_many(
                    [
                        OpenFile(fs, "/present", "rt"),
                        OpenFile(fs, "/absent", "rt"),
                        OpenFile(fs, "/new", "wb"),
                    ]
                )
        assert error.value.__cause__ is cleanup
        assert set(fs._client._fds) == fs._client._deferred_close
        assert fs._client._deferred_close
    assert fs.exists("/present")
    assert not fs._client._fds


def test_lazy_entry_reuse_does_not_retain_previous_scalar_owner(dummy_fs):
    fs = dummy_fs
    fs.pipe({"/first": b"first", "/second": b"second"})
    entry = OpenFile(fs, "/first", "rt")
    entry.open()
    grouped = fs.open_many([entry, OpenFile(fs, "/second", "rt")])
    assert [stream.read() for stream in grouped] == ["first", "second"]
    fs.commit_many(grouped)
    entry.close()
    assert not fs._client._fds


@pytest.mark.parametrize("codec", [None, "gzip"])
def test_openfiles_preserves_body_error_and_retires_siblings(
    dummy_fs, monkeypatch, codec
):
    from fsspec.core import OpenFiles

    fs = dummy_fs
    paths = ["/first", "/second"]
    fs.pipe({path: gzip.compress(b"data") if codec else b"data" for path in paths})
    entries = [OpenFile(fs, path, "rt", compression=codec) for path in paths]
    primary = RuntimeError("group body failed")
    cleanup = OSError("first close failed")

    def fail_close():
        raise cleanup

    with monkeypatch.context() as patch:
        with pytest.raises(RuntimeError) as caught:
            with OpenFiles(entries, mode="rt", fs=fs) as (first, second):
                patch.setattr(first, "close", fail_close)
                assert first.read() == second.read() == "data"
                raise primary
        assert caught.value is primary and primary.__cause__ is cleanup
        assert second.closed
        assert all(not entry.fobjects for entry in entries)
        assert not fs._client._fds


@pytest.mark.parametrize("transaction_owner", ["direct", "target", "cache"])
@pytest.mark.parametrize("body_fails", [False, True])
def test_detached_transaction_text_stream_still_finishes_its_siblings(
    dummy_fs, tmp_path, transaction_owner, body_fails
):
    from fsspec.core import OpenFiles

    fs = dummy_fs
    source = fs
    if transaction_owner != "direct":
        source = fsspec.filesystem(
            "blockcache", fs=fs, cache_storage=str(tmp_path / "cache")
        )
    owner = source if transaction_owner == "cache" else fs
    entries = [OpenFile(source, path, "wt") for path in ("/first", "/second")]
    primary = RuntimeError("body error before transactional cleanup")
    error_type = RuntimeError if body_fails else ValueError
    with owner.transaction:
        with pytest.raises(error_type) as caught:
            with OpenFiles(entries, mode="wt", fs=source) as (first, second):
                detached = first.detach()
                second.write("second text")
                if body_fails:
                    raise primary
        if body_fails:
            assert caught.value is primary
            assert isinstance(primary.__cause__, ValueError)
        assert second.closed
        assert all(not entry.fobjects for entry in entries)
        # detach() transferred the binary stream back to the caller.
        detached.write(b"first data")

    assert fs.cat_file("/first") == b"first data"
    assert fs.cat_file("/second") == b"second text"
    assert not fs._client._fds


@pytest.mark.parametrize("mode", ["rb", "rt"])
def test_overlapping_openfiles_close_only_their_returned_streams(dummy_fs, mode):
    from fsspec.core import OpenFiles

    fs = dummy_fs
    fs.pipe({"/first": b"first", "/second": b"second"})
    entries = [OpenFile(fs, path, mode) for path in ("/first", "/second")]
    older = OpenFiles(entries, mode=mode, fs=fs)
    newer = OpenFiles(entries, mode=mode, fs=fs)
    old_files = older.__enter__()
    try:
        with newer as new_files:
            older.__exit__(None, None, None)
            assert all(file.closed for file in old_files)
            assert not any(file.closed for file in new_files)
            expected = [b"first", b"second"] if mode == "rb" else ["first", "second"]
            assert [file.read() for file in new_files] == expected
    finally:
        fs.commit_many(old_files)
    assert not fs._client._fds


@pytest.mark.parametrize("body_fails", [False, True])
def test_openfiles_retains_writing_commit_hook(dummy_fs, monkeypatch, body_fails):
    from contextlib import nullcontext

    from fsspec.core import OpenFiles

    fs = dummy_fs
    entry = OpenFile(fs, "/data", "wt", compression="gzip")
    original_commit = fs.commit_many
    calls = []

    def commit_many(files):
        calls.append(files)
        original_commit(files)
        return len(files)

    monkeypatch.setattr(fs, "commit_many", commit_many)
    guard = (
        pytest.raises(RuntimeError, match="write body failed")
        if body_fails
        else nullcontext()
    )
    with guard:
        with OpenFiles([entry], mode="wt", fs=fs) as files:
            files[0].write("text")
            if body_fails:
                raise RuntimeError("write body failed")
    assert calls == [files]
    assert gzip.decompress(fs.cat_file("/data")) == b"text"
    assert not fs._client._fds


@pytest.mark.parametrize("codec", [None, "gzip"])
def test_cached_openfiles_body_error_closes_all_readers(
    dummy_fs, monkeypatch, tmp_path, codec
):
    from fsspec.core import OpenFiles

    fs = dummy_fs
    paths = ["/first", "/second"]
    fs.pipe({path: gzip.compress(b"data") if codec else b"data" for path in paths})
    cache = fsspec.filesystem(
        "blockcache", fs=fs, cache_storage=str(tmp_path / "cache"), compression=codec
    )
    entries = [OpenFile(cache, path, "rt") for path in paths]
    primary = RuntimeError("cached group body failed")
    cleanup = OSError("first cached close failed")

    def fail_close():
        raise cleanup

    with monkeypatch.context() as patch:
        with pytest.raises(RuntimeError) as caught:
            with OpenFiles(entries, mode="rt", fs=cache) as (first, second):
                patch.setattr(first, "close", fail_close)
                assert first.read() == second.read() == "data"
                raise primary
        assert caught.value is primary and primary.__cause__ is cleanup
        assert second.closed
    assert fs.info(paths[0])["type"] == "file"
    assert not fs._client._fds


def test_custom_openfiles_commit_receives_live_binary_writers(dummy_fs, monkeypatch):
    from fsspec.core import OpenFiles

    fs = dummy_fs
    paths = ["/first", "/second"]
    entries = [OpenFile(fs, path, "wb") for path in paths]
    original_commit = fs.commit_many
    observed = []

    def commit_many(files):
        observed.append([file.closed for file in files])
        for file in files:
            file.flush()
        return original_commit(files)

    monkeypatch.setattr(fs, "commit_many", commit_many)
    with OpenFiles(entries, mode="wb", fs=fs) as files:
        for file in files:
            file.write(b"published")
    assert observed == [[False, False]]
    assert fs.cat(paths) == dict.fromkeys(paths, b"published")
    assert not fs._client._fds


@pytest.mark.parametrize("mode, codec", [("wb", None), ("wt", "gzip")])
def test_delegated_cached_writer_exit_defers_interrupted_closes(
    dummy_fs, monkeypatch, tmp_path, mode, codec
):
    from fsspec.core import OpenFiles

    fs = dummy_fs
    cache = fsspec.filesystem(
        "blockcache", fs=fs, cache_storage=str(tmp_path / "cache")
    )
    paths = ["/first", "/second"]
    entries = [OpenFile(cache, path, mode, compression=codec) for path in paths]
    primary = RuntimeError("cache writer body failed")
    cleanup = KeyboardInterrupt("native group close interrupted")
    pool = fs._client

    def interrupt(*args, **kwargs):
        raise cleanup

    with monkeypatch.context() as patch:
        with pytest.raises(RuntimeError) as caught:
            with OpenFiles(entries, mode=mode, fs=cache) as files:
                for file in files:
                    file.write("data" if codec else b"data")
                patch.setattr(pool, "_close_live_tokens", interrupt)
                raise primary
        assert caught.value is primary and primary.__cause__ is cleanup
        assert set(pool._fds) == pool._deferred_close
        assert len(pool._deferred_close) == len(paths)
    values = fs.cat(paths)
    for value in values.values():
        assert (gzip.decompress(value) if codec else value) == b"data"
    assert not pool._fds
    assert not pool._deferred_close


@pytest.mark.parametrize("cached", [False, True])
def test_scalar_binary_openfile_preserves_body_and_defers_native_close(
    dummy_fs, monkeypatch, tmp_path, cached
):
    fs = dummy_fs
    fs.pipe_file("/data", b"binary")
    source = fs
    if cached:
        source = fsspec.filesystem(
            "blockcache", fs=fs, cache_storage=str(tmp_path / "cache")
        )
    primary = RuntimeError("binary lazy body failed")
    cleanup = KeyboardInterrupt("binary lazy close interrupted")
    pool = fs._client

    def interrupt(*args, **kwargs):
        raise cleanup

    with monkeypatch.context() as patch:
        with pytest.raises(RuntimeError) as caught:
            with OpenFile(source, "/data", "rb") as file:
                assert file.read() == b"binary"
                patch.setattr(pool, "_close_live_tokens", interrupt)
                raise primary
        assert caught.value is primary and primary.__cause__ is cleanup
        assert set(pool._fds) == pool._deferred_close
        assert len(pool._deferred_close) == 1
    assert fs.info("/data")["size"] == 6
    assert not pool._fds
    assert not pool._deferred_close


@pytest.mark.parametrize("duplicate", [False, True])
def test_overlapping_cached_writers_do_not_restore_stale_entry_hooks(
    dummy_fs, tmp_path, duplicate
):
    from fsspec.core import OpenFiles

    fs = dummy_fs
    cache = fsspec.filesystem(
        "blockcache", fs=fs, cache_storage=str(tmp_path / "cache")
    )
    paths = ["/first", "/second"]
    entries = [OpenFile(cache, path, "wt", compression="gzip") for path in paths]
    if duplicate:
        entries[1] = entries[0]
        paths = paths[:1]
    older = OpenFiles(entries, mode="wt", fs=cache)
    newer = OpenFiles(entries, mode="wt", fs=cache)
    old_files = older.__enter__()
    try:
        for file in old_files:
            file.write("older")
        with newer as new_files:
            older.__exit__(None, None, None)
            assert all(file.closed for file in old_files)
            assert not any(file.closed for file in new_files)
            for file in new_files:
                file.write("newer")
    finally:
        fs.commit_many(old_files)
    assert all("__exit__" not in vars(entry) for entry in entries)
    assert all(gzip.decompress(value) == b"newer" for value in fs.cat(paths).values())
    assert not fs._client._fds
