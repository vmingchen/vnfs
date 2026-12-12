"""Public error semantics survive structured native failures and batching."""

import errno
import os

import fsspec
import pytest
from fsspec.core import OpenFile, OpenFiles


@pytest.mark.parametrize("exist_ok", [False, True])
def test_makedirs_dangling_symlink_matches_local(dummy_fs, tmp_path, exist_ok):
    local = fsspec.filesystem("file")
    local_path = str(tmp_path / "dangling")
    local.symlink(str(tmp_path / "missing"), local_path)
    dummy_fs.symlink("missing", "/dangling")
    with pytest.raises(FileExistsError) as expected:
        local.makedirs(local_path, exist_ok=exist_ok)
    with pytest.raises(type(expected.value)) as actual:
        dummy_fs.makedirs("/dangling", exist_ok=exist_ok)
    assert actual.value.errno == expected.value.errno == errno.EEXIST
    assert dummy_fs.readlink("/dangling") == "missing"


@pytest.mark.parametrize("method", ["cat", "cat_ranges"])
@pytest.mark.parametrize("batch_size", [1, 16])
@pytest.mark.parametrize("missing_first", [False, True])
def test_bulk_read_error_index_uses_public_input_position(
    dummy_fs, method, batch_size, missing_first
):
    dummy_fs.batch_size = batch_size
    dummy_fs.pipe_file("/ok", b"data")
    dummy_fs.mkdir("/directory")
    paths = ["/missing" if missing_first else "/ok", "/directory"]
    if method == "cat":
        results = dummy_fs.cat(paths, on_error="return")
        value, error = results[paths[0]], results[paths[1]]
        assert (
            isinstance(value, FileNotFoundError) if missing_first else value == b"data"
        )
    else:
        value, error = dummy_fs.cat_ranges(
            paths, [0, 0], [None, None], on_error="return"
        )
        assert (
            isinstance(value, FileNotFoundError) if missing_first else value == b"data"
        )
    assert isinstance(error, IsADirectoryError)
    assert error.errno == errno.EISDIR
    assert error.filename == "/directory"
    assert error.index == 1


def test_copy_retry_rebases_filtered_file_indices_without_replaying_success(
    dummy_fs, monkeypatch
):
    dummy_fs.auto_mkdir = True
    dummy_fs.mkdir("/directory")
    dummy_fs.pipe({"/ok": b"data", "/retry": b"data"})
    calls = []
    missing = FileNotFoundError(errno.ENOENT, "missing parent")
    missing.index = 1
    denied = PermissionError(errno.EACCES, "server policy")
    denied.index = 0
    denied.status_domain = "nfs"
    denied.status_code = 13

    def copy_many(pairs):
        calls.append(pairs)
        if len(calls) == 1:
            return [4, None], {1: missing}
        return [None], {0: denied}

    monkeypatch.setattr(dummy_fs._client, "copy_many", copy_many)
    with pytest.raises(PermissionError) as caught:
        dummy_fs.copy(
            ["/directory", "/ok", "/retry"],
            ["/dir-copy", "/ok-copy", "/parents/retry"],
            symlinks=True,
        )
    assert caught.value is denied
    assert denied.index == 2
    assert (denied.status_domain, denied.status_code) == ("nfs", 13)
    assert calls == [
        [("/ok", "/ok-copy"), ("/retry", "/parents/retry")],
        [("/retry", "/parents/retry")],
    ]


def test_copy_does_not_retry_missing_destination_after_partial_progress(
    dummy_fs, monkeypatch
):
    dummy_fs.auto_mkdir = True
    dummy_fs.pipe_file("/source", b"payload")
    calls = []
    failure = FileNotFoundError(errno.ENOENT, "parent moved mid-copy")
    failure.bytes_written = 3

    def partial(pairs):
        calls.append(list(pairs))
        return [None], {0: failure}

    monkeypatch.setattr(dummy_fs._client, "copy_many", partial)
    with pytest.raises(FileNotFoundError) as error:
        dummy_fs.copy(["/source"], ["/missing/file"])
    assert error.value.bytes_written == 3
    assert calls == [[("/source", "/missing/file")]]
    assert not dummy_fs.exists("/missing")


def test_copy_error_rebases_after_special_source_filter(
    dummy_fs, tmp_path, monkeypatch
):
    os.mkfifo(tmp_path / "root" / "fifo")
    dummy_fs.pipe_file("/ok", b"data")
    denied = PermissionError(errno.EACCES, "server policy")
    denied.index = 0
    calls = []

    def copy_many(pairs):
        calls.append(pairs)
        return [None], {0: denied}

    monkeypatch.setattr(dummy_fs._client, "copy_many", copy_many)
    with pytest.raises(PermissionError) as caught:
        dummy_fs.copy(["/fifo", "/ok"], ["/fifo-copy", "/ok-copy"])
    assert caught.value is denied
    assert denied.index == 1
    assert calls == [[("/ok", "/ok-copy")]]


@pytest.mark.parametrize("duplicate", [False, True])
def test_group_read_error_uses_openfiles_position(dummy_fs, monkeypatch, duplicate):
    paths = ["/first", "/first" if duplicate else "/second"]
    dummy_fs.pipe({path: b"data" for path in paths})
    error = PermissionError(errno.EACCES, "injected read failure")
    error.index = 0

    def fail_current(fds, offsets, lengths):
        return [error] + [b""] * (len(fds) - 1)

    with OpenFiles([OpenFile(dummy_fs, path) for path in paths], fs=dummy_fs) as files:
        monkeypatch.setattr(dummy_fs._client, "preadv", fail_current)
        monkeypatch.setattr(
            dummy_fs,
            "info",
            lambda *args, **kwargs: pytest.fail(
                "error attribution must not fetch metadata"
            ),
        )
        with pytest.raises(PermissionError) as caught:
            files[1].read(1)
        assert caught.value is error
        assert error.index == 1
    assert not dummy_fs._client._fds


@pytest.mark.parametrize("operation", ["rm_file", "rm", "rm_many"])
@pytest.mark.parametrize("failure", ["denied", "missing", "unreported"])
def test_nonrecursive_remove_requires_successful_metadata(
    dummy_fs, monkeypatch, operation, failure
):
    dummy_fs.mkdir("/blocked")
    dummy_fs.pipe_file("/safe", b"keep")
    paths = ["/safe", "/blocked"] if operation == "rm_many" else ["/blocked"]
    index = len(paths) - 1
    cause = None
    if failure != "unreported":
        cause = OSError(
            errno.EACCES if failure == "denied" else errno.ENOENT, "metadata failure"
        )
        cause.index = 99
        cause.status_domain = "nfs"
        cause.status_code = 13 if failure == "denied" else 2
    original = dummy_fs._client.lstat_many
    removed = []

    def metadata(native_paths):
        stats, errors = original(native_paths)
        blocked = dummy_fs._native_path("/blocked")
        if blocked in native_paths:
            position = native_paths.index(blocked)
            stats[position] = None
            if cause is not None:
                errors[position] = cause
        return stats, errors

    with monkeypatch.context() as patch:
        patch.setattr(dummy_fs._client, "lstat_many", metadata)
        remove = dummy_fs._client._remove_many_typed

        def remove_many(native_paths, directories):
            removed.append(native_paths)
            return remove(native_paths, directories)

        patch.setattr(dummy_fs._client, "_remove_many_typed", remove_many)
        with pytest.raises(OSError) as caught:
            if operation == "rm_many":
                dummy_fs.rm(paths)
            else:
                getattr(dummy_fs, operation)(paths[0])
        assert removed == (
            [[dummy_fs._native_path("/safe")]] if operation == "rm_many" else []
        )
        if cause is not None:
            assert caught.value is cause
            assert cause.index == index
            assert cause.filename == "/blocked"
            assert cause.status_domain == "nfs"
        else:
            assert caught.value.errno == errno.EIO
            assert caught.value.index == index
    assert dummy_fs.isdir("/blocked")
    if operation == "rm_many":
        assert not dummy_fs.exists("/safe")
    else:
        assert dummy_fs.cat_file("/safe") == b"keep"


@pytest.mark.parametrize("directory_first", [False, True])
@pytest.mark.parametrize("batch_size", [1, 16])
def test_get_error_index_survives_filtering_and_batching(
    dummy_fs, tmp_path, directory_first, batch_size
):
    dummy_fs.batch_size = batch_size
    dummy_fs.pipe_file("/ok", b"keep")
    sources = ["/ok", "/missing"]
    if directory_first:
        dummy_fs.mkdir("/directory")
        sources.insert(0, "/directory")
    targets = [str(tmp_path / f"download-{i}") for i in range(len(sources))]
    with pytest.raises(FileNotFoundError) as caught:
        dummy_fs.get(sources, targets)
    assert caught.value.index == len(sources) - 1
    assert caught.value.filename == "/missing"
    assert (tmp_path / f"download-{int(directory_first)}").read_bytes() == b"keep"
    assert not os.path.exists(targets[-1])


@pytest.mark.parametrize("explicit_options", [False, True])
def test_streamed_get_attributes_disappeared_source_without_creating_parents(
    dummy_fs, tmp_path, monkeypatch, explicit_options
):
    dummy_fs.max_batch_bytes = 8
    dummy_fs.pipe({"/small": b"ok", "/large": b"0123456789"})
    original = dummy_fs.open

    def open_after_disappearance(path, *args, **kwargs):
        if path == "/large":
            dummy_fs.rm_file(path)
        return original(path, *args, **kwargs)

    monkeypatch.setattr(dummy_fs, "open", open_after_disappearance)
    small = tmp_path / "small"
    large = tmp_path / "absent" / "large"
    options = {"cache_type": "none"} if explicit_options else {}
    with pytest.raises(FileNotFoundError) as caught:
        dummy_fs.get(["/small", "/large"], [str(small), str(large)], **options)
    assert getattr(caught.value, "index", None) == 1
    assert caught.value.filename == "/large"
    assert small.read_bytes() == b"ok"
    assert not large.parent.exists()


@pytest.mark.parametrize("operation", ["pipe", "put", "put_with_directory"])
def test_write_transfer_error_index_survives_filtering_and_batching(
    dummy_fs, tmp_path, operation
):
    dummy_fs.batch_size = 1
    with pytest.raises(FileNotFoundError) as caught:
        if operation == "pipe":
            expected = 1
            dummy_fs.pipe({"/ok": b"keep", "/missing/file": b"no"})
        else:
            first = tmp_path / "first"
            second = tmp_path / "second"
            first.write_bytes(b"keep")
            second.write_bytes(b"no")
            sources = [str(first), str(second)]
            targets = ["/ok", "/missing/file"]
            if operation == "put_with_directory":
                directory = tmp_path / "directory"
                directory.mkdir()
                sources.insert(0, str(directory))
                targets.insert(0, "/directory")
            expected = len(sources) - 1
            dummy_fs.put(sources, targets)
    assert caught.value.index == expected
    assert caught.value.filename == "/missing/file"
    assert dummy_fs.cat_file("/ok") == b"keep"
    assert not dummy_fs.exists("/missing/file")


def test_get_rebases_raised_transport_error_without_replaying_downloads(
    dummy_fs, tmp_path, monkeypatch
):
    dummy_fs.batch_size = 1
    dummy_fs.mkdir("/directory")
    dummy_fs.pipe({"/ok": b"keep", "/later": b"not downloaded"})
    targets = [str(tmp_path / f"target-{i}") for i in range(3)]
    (tmp_path / "target-2").write_bytes(b"old local data")
    cause = TimeoutError(errno.ETIMEDOUT, "deadline")
    cause.index = 0
    cause.transport_kind = "timeout"
    original = dummy_fs._client.read_all_many
    calls = []

    def read_many(paths, budget):
        calls.append(list(paths))
        if paths == [dummy_fs._native_path("/later")]:
            raise cause
        return original(paths, budget)

    monkeypatch.setattr(dummy_fs._client, "read_all_many", read_many)
    with pytest.raises(TimeoutError) as caught:
        dummy_fs.get(["/directory", "/ok", "/later"], targets)
    assert caught.value is cause
    assert cause.index == 2
    assert cause.filename == "/later"
    assert cause.transport_kind == "timeout"
    assert len(calls) == 2
    assert (tmp_path / "target-1").read_bytes() == b"keep"
    assert (tmp_path / "target-2").read_bytes() == b"old local data"


@pytest.mark.parametrize("metadata_first", [False, True])
def test_remove_combines_sparse_metadata_and_native_errors_in_public_input_order(
    dummy_fs, monkeypatch, metadata_first
):
    paths = (
        ["/unclassified", "/remove-denied"]
        if metadata_first
        else ["/remove-denied", "/unclassified"]
    )
    dummy_fs.pipe(dict.fromkeys(paths, b"keep"))
    metadata_error = PermissionError(errno.EACCES, "metadata denied")
    mutation_error = PermissionError(errno.EPERM, "remove denied")
    mutation_error.index = 0
    original = dummy_fs._client.lstat_many

    def metadata(native):
        stats, errors = original(native)
        index = native.index(dummy_fs._native_path("/unclassified"))
        stats[index] = None
        errors[index] = metadata_error
        return stats, errors

    calls = []

    def remove(native, directories):
        assert not directories
        calls.append(list(native))
        raise mutation_error

    with monkeypatch.context() as patch:
        patch.setattr(dummy_fs._client, "lstat_many", metadata)
        patch.setattr(dummy_fs._client, "_remove_many_typed", remove)
        with pytest.raises(PermissionError) as caught:
            dummy_fs.rm(paths)
    expected = metadata_error if metadata_first else mutation_error
    assert caught.value is expected
    assert caught.value.index == 0
    assert calls == [[dummy_fs._native_path("/remove-denied")]]
    assert all(dummy_fs.cat_file(path) == b"keep" for path in paths)


@pytest.mark.parametrize("copy_budget", [4, 16])
def test_copy_error_preserves_confirmed_bytes(tmp_path, copy_budget):
    import resource
    import signal

    root = tmp_path / "limited-copy"
    with fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(root),
        read_all_max_total_bytes=copy_budget,
        skip_instance_cache=True,
    ) as fs:
        fs.pipe_file("/source", b"abcdefgh")
        original = resource.getrlimit(resource.RLIMIT_FSIZE)
        original_signal = signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
        try:
            resource.setrlimit(resource.RLIMIT_FSIZE, (5, original[1]))
            copied, failures = fs._client.copy_many([("/source", "/native")])
            with pytest.raises(OSError) as error:
                fs.cp_file("/source", "/public")
        finally:
            resource.setrlimit(resource.RLIMIT_FSIZE, original)
            signal.signal(signal.SIGXFSZ, original_signal)
        assert copied == [None]
        for failure in (failures[0], error.value):
            assert failure.errno in (errno.EFBIG, errno.EIO)
            assert failure.bytes_written == 5
            assert failure.failure_state == "failed"
    assert (root / "native").read_bytes() == b"abcde"
    assert (root / "public").read_bytes() == b"abcde"


def test_copy_with_progress_does_not_retry_missing_destination(dummy_fs, monkeypatch):
    fs = dummy_fs
    fs.auto_mkdir = True
    fs.pipe_file("/source", b"payload")
    failure = FileNotFoundError(errno.ENOENT, "destination changed after copy started")
    failure.bytes_written = 3
    failure.failure_state = "failed"
    calls = []

    def copy_many(pairs):
        calls.append(pairs)
        return [None], {0: failure}

    monkeypatch.setattr(fs._client, "copy_many", copy_many)
    with pytest.raises(FileNotFoundError) as caught:
        fs.copy(["/source"], ["/missing/out"])
    assert caught.value is failure
    assert caught.value.index == 0
    assert len(calls) == 1
    assert not fs.exists("/missing")


@pytest.mark.parametrize("maxdepth", [None, 1])
def test_recursive_remove_reports_owning_input_for_missing_descendant(
    dummy_fs, tmp_path, monkeypatch, maxdepth
):
    fs = dummy_fs
    fs.mkdir("/first")
    fs.mkdir("/second")
    fs.pipe({f"/first/{name}": b"value" for name in ("a", "b", "c")})
    fs.pipe_file("/second/z", b"value")
    remove = fs._client._remove_many_typed

    def remove_after_external_unlink(paths, directories):
        if "/second/z" in paths:
            assert paths.index("/second/z") == 3
            (tmp_path / "root" / "second" / "z").unlink()
        return remove(paths, directories)

    monkeypatch.setattr(fs._client, "_remove_many_typed", remove_after_external_unlink)
    with pytest.raises(FileNotFoundError) as caught:
        fs.rm(["/first", "/second"], recursive=True, maxdepth=maxdepth)
    assert caught.value.filename == "/second/z"
    assert caught.value.index == 1


@pytest.mark.parametrize("operation", ["get", "get_grown", "put", "pipe"])
@pytest.mark.parametrize("unsupported", [False, True])
def test_large_transfer_preserves_streamed_io_error_index(
    dummy_fs, tmp_path, monkeypatch, operation, unsupported
):
    fs = dummy_fs
    fs.max_batch_bytes = 4
    fs.write_buffering = False
    payload = b"large payload"
    failure = (
        NotImplementedError("injected unsupported stream operation")
        if unsupported
        else OSError(errno.EIO, "injected streamed failure")
    )
    failure.status_domain = "nfs"
    failure.status_code = 5
    paths = ["/small", "/large"]
    local_paths = [tmp_path / "small", tmp_path / "large"]

    def fail_stream(*args):
        raise failure

    if operation.startswith("get"):
        fs.pipe(dict(zip(paths, (b"ok", payload))))
        if operation == "get_grown":
            stat_many = fs._client.stat_many

            def stale_size(*args, **kwargs):
                attrs, errors = stat_many(*args, **kwargs)
                attrs[1] = {**attrs[1], "size": 2}
                return attrs, errors

            monkeypatch.setattr(fs._client, "stat_many", stale_size)
        monkeypatch.setattr(fs._client, "pread", fail_stream)
    else:
        failure.failure_state = "known"
        failure.bytes_written = 1
        local_paths[0].write_bytes(b"ok")
        local_paths[1].write_bytes(payload)
        monkeypatch.setattr(fs._client, "pwrite", fail_stream)

    with pytest.raises(type(failure)) as caught:
        if operation.startswith("get"):
            fs.get(paths, [str(path) for path in local_paths])
        elif operation == "put":
            fs.put([str(path) for path in local_paths], paths)
        else:
            fs.pipe(dict(zip(paths, (b"ok", payload))))

    assert caught.value is failure
    assert failure.index == 1
    if not unsupported:
        assert failure.filename == paths[1]
    assert (failure.status_domain, failure.status_code) == ("nfs", 5)
    if operation.startswith("get"):
        assert local_paths[0].read_bytes() == b"ok"
    else:
        assert failure.bytes_written == 1
        assert fs.cat_file("/small") == b"ok"
    assert not fs._client._fds


@pytest.mark.parametrize("operation", ["put", "pipe"])
def test_zero_progress_streamed_write_reports_input_index(
    dummy_fs, tmp_path, monkeypatch, operation
):
    fs = dummy_fs
    fs.max_batch_bytes = 4
    fs.write_buffering = False
    payload = b"large payload"
    first, second = tmp_path / "first", tmp_path / "second"
    first.write_bytes(b"ok")
    second.write_bytes(payload)
    monkeypatch.setattr(fs._client, "pwrite", lambda *args: 0)

    with pytest.raises(OSError) as caught:
        if operation == "put":
            fs.put([first, second], ["/first", "/second"])
        else:
            fs.pipe({"/first": b"ok", "/second": payload})
    assert caught.value.errno == errno.EIO
    assert caught.value.index == 1
    assert caught.value.filename == "/second"
    assert fs.cat_file("/first") == b"ok"
    assert not fs._client._fds


@pytest.mark.parametrize("streamed", [False, True])
def test_download_reports_the_index_of_a_failed_local_write(
    dummy_fs, tmp_path, monkeypatch, streamed
):
    from contextlib import contextmanager

    from vfsi_fsspec import _fs

    fs = dummy_fs
    fs.pipe({"/first": b"ok", "/second": b"large payload"})
    if streamed:
        fs.max_batch_bytes = 4
    first, second = tmp_path / "first", tmp_path / "second"
    failure = OSError(errno.ENOSPC, "local disk full")
    open_local_transfer = _fs._open_local_transfer

    class FullDisk:
        def write(self, data):
            raise failure

    @contextmanager
    def open_output(path, *args, **kwargs):
        with open_local_transfer(path, *args, **kwargs) as (file, stat):
            yield (FullDisk() if os.fspath(path) == str(second) else file), stat

    monkeypatch.setattr(_fs, "_open_local_transfer", open_output)
    with pytest.raises(OSError) as caught:
        fs.get(["/first", "/second"], [str(first), str(second)])
    assert caught.value is failure
    assert failure.index == 1
    assert failure.filename == str(second)
    assert first.read_bytes() == b"ok"
    assert not fs._client._fds


@pytest.mark.parametrize("failure_at", ["preflight", "open", "read"])
def test_put_attributes_local_source_setup_errors(
    dummy_fs, tmp_path, monkeypatch, failure_at
):
    import builtins
    from contextlib import contextmanager

    from vfsi_fsspec import _fs

    fs = dummy_fs
    first, second = tmp_path / "first", tmp_path / "second"
    first.write_bytes(b"keep")
    if failure_at != "preflight":
        second.write_bytes(b"unavailable")
    failure = PermissionError(errno.EACCES, "source access failed", str(second))

    if failure_at == "open":
        native_open = builtins.open

        def open_source(path, *args, **kwargs):
            if os.fspath(path) == str(second):
                raise failure
            return native_open(path, *args, **kwargs)

        monkeypatch.setattr(_fs, "open", open_source, raising=False)
    elif failure_at == "read":
        real_transfer = _fs._open_local_transfer

        class FailingSource:
            def read(self, length):
                raise failure

        @contextmanager
        def open_source(path, *args, **kwargs):
            with real_transfer(path, *args, **kwargs) as (file, attrs):
                yield (
                    FailingSource() if os.fspath(path) == str(second) else file
                ), attrs

        monkeypatch.setattr(_fs, "_open_local_transfer", open_source)

    with pytest.raises(OSError) as caught:
        fs.put([first, second], ["/first", "/second"])
    if failure_at == "preflight":
        assert caught.value.errno == errno.ENOENT
    else:
        assert caught.value is failure
    assert caught.value.index == 1
    assert caught.value.filename == str(second)
    assert not fs._client._fds


@pytest.mark.parametrize("streamed", [False, True])
def test_get_attributes_local_parent_failure(dummy_fs, tmp_path, streamed):
    fs = dummy_fs
    fs.pipe({"/first": b"ok", "/second": b"large payload"})
    if streamed:
        fs.max_batch_bytes = 4
    parent = tmp_path / "blocked"
    parent.write_bytes(b"parent is a file")
    with pytest.raises(OSError) as caught:
        fs.get(["/first", "/second"], [tmp_path / "first", parent / "second"])
    assert caught.value.errno in (errno.EEXIST, errno.ENOTDIR)
    assert caught.value.index == 1
    assert caught.value.filename == str(parent)
    assert (tmp_path / "first").read_bytes() == b"ok"
    assert not fs._client._fds
