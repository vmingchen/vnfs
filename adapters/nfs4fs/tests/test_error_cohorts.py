"""Public positions and cleanup across filtered cache and I/O cohorts."""

import errno

import fsspec
import pytest
from fsspec.core import OpenFile, OpenFiles


def _open_files(fs, paths):
    return OpenFiles(
        [OpenFile(fs, path, mode="rb") for path in paths], mode="rb", fs=fs
    )


def test_grouped_metadata_error_rebases_legacy_errno_map(
    dummy_fs, tmp_path, monkeypatch
):
    dummy_fs.pipe({"/cached": b"cached", "/present": b"present"})
    cached = fsspec.filesystem(
        "blockcache",
        fs=dummy_fs,
        cache_storage=str(tmp_path / "cache"),
        check_files=False,
    )
    with cached.open("/cached", "rb") as file:
        assert file.read() == b"cached"
    stat_many = dummy_fs._client.stat_many

    def legacy_stat_many(paths):
        stats, errors = stat_many(paths)
        return stats, {index: error.errno for index, error in errors.items()}

    monkeypatch.setattr(dummy_fs._client, "stat_many", legacy_stat_many)
    with pytest.raises(FileNotFoundError) as caught:
        cached.open_many(_open_files(cached, ["/cached", "/present", "/missing"]))
    assert caught.value.index == 2
    assert caught.value.filename == "/missing"
    assert not dummy_fs._client._fds


@pytest.mark.parametrize("operation", ["cat", "cat_ranges"])
@pytest.mark.parametrize("native_index", [0, None, -1, 99, True])
def test_raised_read_errors_keep_public_positions(
    dummy_fs, monkeypatch, operation, native_index
):
    dummy_fs.batch_size = 1
    dummy_fs.auto_reconnect = False
    dummy_fs.pipe({"/first": b"a", "/later": b"b"})
    method = "read_all_many" if operation == "cat" else "read_many"
    original = getattr(dummy_fs._client, method)
    error = TimeoutError("lost read reply")
    error.transport_kind = "timeout"
    error.index = native_index
    cause = OSError("original transport cause")
    error.__cause__ = cause
    calls = []

    def read(paths, *args, **kwargs):
        calls.append(list(paths))
        if len(calls) == 2:
            raise error
        return original(paths, *args, **kwargs)

    monkeypatch.setattr(dummy_fs._client, method, read)
    with pytest.raises(TimeoutError) as raised:
        if operation == "cat":
            dummy_fs.cat(["/first", "/later"], on_error="return")
        else:
            dummy_fs.cat_ranges(["/first", "/later"], [0, 0], [1, 1])
    assert raised.value is error
    assert error.__cause__ is cause
    assert error.transport_kind == "timeout"
    assert error.index == (
        1 if type(native_index) is int and native_index == 0 else native_index
    )
    assert calls == [["/first"], ["/later"]]


@pytest.mark.parametrize("phase", ["metadata", "open", "fstat"])
def test_persistent_cache_errors_keep_public_positions(tmp_path, monkeypatch, phase):
    target = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "remote"),
        block_size=4,
        skip_instance_cache=True,
    )
    cached = fsspec.filesystem(
        "blockcache",
        fs=target,
        cache_storage=str(tmp_path / "cache"),
        cache_check=0,
        check_files=False,
        expiry_time=0,
        skip_instance_cache=True,
    )
    try:
        target.pipe(
            {path: b"abcdefgh" for path in ["/complete", "/partial-a", "/partial-b"]}
        )
        with cached.open("/complete", "rb", block_size=4) as file:
            assert file.read() == b"abcdefgh"
        if phase == "metadata":
            paths = ["/complete", "/missing"]
            expected_index = 1
            expected_error = FileNotFoundError
            failure = None
        else:
            for path, block_size in [("/partial-a", 4), ("/partial-b", 2)]:
                with cached.open(path, "rb", block_size=block_size) as file:
                    assert file.read(1) == b"a"
            paths = ["/complete", "/partial-a", "/partial-b"]
            expected_index = 2
            expected_error = TimeoutError
            failure = TimeoutError("lost cohort reply")
            failure.index = 0
            failure.transport_kind = "timeout"
            method = "open_many" if phase == "open" else "fstat_many"
            original = getattr(target._client, method)
            calls = []

            def fail_second_cohort(*args, **kwargs):
                calls.append(args)
                if len(calls) == 2:
                    raise failure
                return original(*args, **kwargs)

            monkeypatch.setattr(target._client, method, fail_second_cohort)
        with pytest.raises(expected_error) as raised:
            with _open_files(cached, paths):
                pytest.fail("failed grouped open unexpectedly succeeded")
        assert raised.value.index == expected_index
        if failure is not None:
            assert raised.value is failure
            assert failure.transport_kind == "timeout"
            assert len(calls) == 2
        assert not target._client._fds
        assert not target._client._deferred_close
    finally:
        cached.clear_cache()
        target.close()


@pytest.mark.parametrize("range_kind", ["eof", "negative", "sentinel"])
@pytest.mark.parametrize("missing", [False, True])
def test_ranges_probe_metadata_only_when_needed(
    dummy_fs, monkeypatch, range_kind, missing
):
    dummy_fs.pipe({"/bounded": b"abcdef", "/sized": b"abcdef"})
    if missing:
        dummy_fs.rm("/sized")
    original = dummy_fs._client.stat_many
    calls = []

    def stat(paths, **kwargs):
        calls.append(list(paths))
        stats, errors = original(paths, **kwargs)
        for index, path in enumerate(paths):
            if path == "/bounded":
                stats[index] = None
                errors[index] = PermissionError(errno.EACCES, "metadata denied", path)
        return stats, errors

    monkeypatch.setattr(dummy_fs._client, "stat_many", stat)
    start, end, expected = {
        "eof": (0, None, b"abcdef"),
        "negative": (-2, None, b"ef"),
        "sentinel": (2, 1, b"cdef"),
    }[range_kind]
    results = dummy_fs.cat_ranges(["/bounded", "/sized"], [0, start], [1, end])
    assert results[0] == b"a"
    if missing:
        assert isinstance(results[1], FileNotFoundError)
        assert results[1].index == 1
    else:
        assert results[1] == expected
    assert calls == [["/sized"]]


@pytest.mark.parametrize("failure_timing", ["flush", "close"])
@pytest.mark.parametrize("failed_index", [0, 1])
def test_plain_failed_group_writer_can_close_without_replay(
    dummy_fs, monkeypatch, failure_timing, failed_index
):
    dummy_fs.write_buffering = True
    files = dummy_fs.open_many(
        [OpenFile(dummy_fs, path, mode="wb") for path in ["/a", "/b"]]
    )
    failure = ConnectionError("ambiguous grouped write")
    attempts = []
    original = dummy_fs._client.pwritev

    def fail(*args, **kwargs):
        attempts.append(args)
        raise failure

    failed = files[failed_index]
    healthy = files[1 - failed_index]
    try:
        failed.write(b"bad")
        monkeypatch.setattr(dummy_fs._client, "pwritev", fail)
        if failure_timing == "flush":
            with pytest.raises(ConnectionError) as raised:
                failed.flush()
            assert raised.value is failure
        with pytest.raises(ConnectionError) as raised:
            failed.close()
        if failure_timing == "close":
            assert raised.value is failure
        else:
            assert (
                str(raised.value) == "buffered writer is unusable after a failed flush"
            )
        assert failed.closed
        assert not healthy.closed
        assert len(attempts) == 1
        monkeypatch.setattr(dummy_fs._client, "pwritev", original)
        healthy.write(b"good")
        healthy.close()
        assert all(file.closed for file in files)
        assert not dummy_fs._client._fds
        assert not dummy_fs._client._deferred_close
        assert dummy_fs.cat_file(healthy.path) == b"good"
        assert dummy_fs.cat_file(failed.path) == b""
        assert len(attempts) == 1
    finally:
        monkeypatch.setattr(dummy_fs._client, "pwritev", original)
        try:
            dummy_fs.commit_many(files)
        except ConnectionError:
            pass


def test_mixed_mode_open_rebases_metadata_errors(dummy_fs, monkeypatch):
    dummy_fs.pipe_file("/read", b"data")
    failure = PermissionError(errno.EACCES, "handle metadata denied", "/read")
    failure.index = 0

    def fail(fds):
        assert len(fds) == 1
        raise failure

    monkeypatch.setattr(dummy_fs._client, "fstat_many", fail)
    entries = [
        OpenFile(dummy_fs, "/write", mode="wb"),
        OpenFile(dummy_fs, "/read", mode="rb"),
    ]
    with pytest.raises(PermissionError) as raised:
        dummy_fs.open_many(entries)
    assert raised.value is failure
    assert failure.index == 1
    assert not dummy_fs._client._fds


def test_range_metadata_transport_error_rebases_subset(dummy_fs, monkeypatch):
    dummy_fs.pipe({"/bounded": b"a", "/eof": b"b"})
    failure = TimeoutError("lost metadata reply")
    failure.transport_kind = "timeout"
    failure.index = 0

    def fail(paths):
        assert paths == ["/eof"]
        raise failure

    monkeypatch.setattr(dummy_fs._client, "stat_many", fail)
    with pytest.raises(TimeoutError) as raised:
        dummy_fs.cat_ranges(["/bounded", "/eof"], [0, 0], [1, None])
    assert raised.value is failure
    assert failure.index == 1
    assert failure.transport_kind == "timeout"


@pytest.mark.parametrize("retry", [False, True])
@pytest.mark.parametrize("native_index", [0, None])
def test_raised_copy_errors_keep_filtered_public_positions(
    dummy_fs, monkeypatch, retry, native_index
):
    dummy_fs.auto_mkdir = True
    dummy_fs.mkdir("/directory")
    dummy_fs.pipe({"/first": b"data", "/later": b"data"})
    failure = TimeoutError("lost copy reply")
    failure.transport_kind = "timeout"
    failure.index = native_index
    calls = []

    def copy_many(pairs):
        calls.append(list(pairs))
        if retry and len(calls) == 1:
            return [4, None], {1: FileNotFoundError(errno.ENOENT, "missing parent")}
        raise failure

    monkeypatch.setattr(dummy_fs._client, "copy_many", copy_many)
    with pytest.raises(TimeoutError) as raised:
        dummy_fs.copy(
            ["/directory", "/first", "/later"],
            ["/directory-copy", "/first-copy", "/parent/later"],
            symlinks=True,
        )
    assert raised.value is failure
    assert failure.transport_kind == "timeout"
    assert failure.index == ((2 if retry else 1) if native_index == 0 else None)
    assert calls[0] == [("/first", "/first-copy"), ("/later", "/parent/later")]
    if retry:
        assert calls[1:] == [[("/later", "/parent/later")]]
    else:
        assert len(calls) == 1


@pytest.mark.parametrize(
    "body_error",
    [
        None,
        ValueError("application failure"),
        KeyboardInterrupt("application interrupted"),
    ],
)
@pytest.mark.parametrize(
    "cleanup_error", [OSError("shutdown failed"), RuntimeError("shutdown poisoned")]
)
def test_filesystem_context_preserves_body_error(
    dummy_fs, monkeypatch, body_error, cleanup_error
):
    shutdown = dummy_fs._client.shutdown
    calls = []

    def fail_shutdown():
        calls.append(True)
        shutdown()
        raise cleanup_error

    monkeypatch.setattr(dummy_fs._client, "shutdown", fail_shutdown)
    expected = body_error if body_error is not None else cleanup_error
    with pytest.raises(type(expected)) as raised:
        with dummy_fs:
            if body_error is not None:
                raise body_error
    assert raised.value is expected
    if body_error is not None:
        assert raised.value.__cause__ is cleanup_error
    assert calls == [True]
    assert dummy_fs.closed


def test_invalid_scalar_write_reply_poisons_handle_without_replay(
    dummy_fs, monkeypatch
):
    file = dummy_fs.open("/uncertain", "wb", cache_type="none")
    original = dummy_fs._client.pwrite
    failure = OSError(errno.EIO, "pwrite: backend contract violation")
    failure.transport_kind = "invalid_reply"
    attempts = []

    def invalid_reply(*args, **kwargs):
        attempts.append(args)
        original(*args, **kwargs)
        raise failure

    monkeypatch.setattr(dummy_fs._client, "pwrite", invalid_reply)
    try:
        with pytest.raises(OSError) as raised:
            file.write(b"abc")
        assert raised.value is failure
        with pytest.raises(ConnectionError):
            file.write(b"replay")
        assert len(attempts) == 1
    finally:
        file.close()
    assert dummy_fs.cat_file("/uncertain") == b"abc"
    assert not dummy_fs._client._fds


@pytest.mark.parametrize("operation", ["put", "copy"])
@pytest.mark.parametrize("occupied_kind", ["file", "dangling_link"])
def test_directory_destination_collision_reports_public_index(
    dummy_fs, tmp_path, operation, occupied_kind
):
    fs = dummy_fs
    if occupied_kind == "file":
        fs.pipe_file("/occupied", b"keep")
    else:
        fs.symlink("missing-target", "/occupied")
    fs.mkdir("/existing-dir")
    if operation == "put":
        sources = [tmp_path / name for name in ["file", "first-dir", "second-dir"]]
        sources[0].write_bytes(b"upload")
        for source in sources[1:]:
            source.mkdir()
        transfer = fs.put
        options = {}
    else:
        sources = ["/source-file", "/first-dir", "/second-dir"]
        fs.pipe_file(sources[0], b"copy")
        for source in sources[1:]:
            fs.mkdir(source)
        transfer = fs.copy
        options = {"symlinks": True}

    with pytest.raises(FileExistsError) as caught:
        transfer(sources, ["/new-file", "/existing-dir", "/occupied"], **options)

    assert caught.value.index == 2
    assert caught.value.filename == "/occupied"
    assert not fs.exists("/new-file")
    if occupied_kind == "file":
        assert fs.cat_file("/occupied") == b"keep"
    else:
        assert fs.readlink("/occupied") == "missing-target"


@pytest.mark.parametrize("duplicate_dest", [False, True])
def test_directory_copy_error_keeps_public_input_position(dummy_fs, duplicate_dest):
    dummy_fs.pipe({"/source-file": b"data", "/occupied": b"file"})
    dirs = ["/dir-a", "/dir-b", "/dir-c"] if duplicate_dest else ["/dir-a"]
    for path in dirs:
        dummy_fs.mkdir(path)
    sources = ["/source-file", *dirs]
    destinations = (
        ["/out", "/same", "/same", "/occupied/child"]
        if duplicate_dest
        else ["/out", "/occupied/child"]
    )
    with pytest.raises(NotADirectoryError) as raised:
        dummy_fs.copy(sources, destinations, symlinks=True)
    assert raised.value.index == len(sources) - 1
    if duplicate_dest:
        # The duplicate destination starts a separate cohort. The first
        # cohort's successful file copy remains visible on a later error.
        assert dummy_fs.cat_file("/out") == b"data"
    else:
        assert not dummy_fs.exists("/out")


@pytest.mark.parametrize("shared_parent", [False, True])
def test_directory_copy_generated_parent_errors_are_attributed_only_when_unique(
    dummy_fs, monkeypatch, shared_parent
):
    dummy_fs.pipe_file("/source-file", b"data")
    dummy_fs.mkdir("/dir-a")
    dummy_fs.mkdir("/dir-b")
    destinations = (
        ["/shared/a", "/shared/b"]
        if shared_parent
        else ["/other/child", "/blocked/child"]
    )
    failure = PermissionError(errno.EACCES, "mkdir denied")
    failure.index = 0
    failure.status_domain = "nfs"
    failure.status_code = 13
    calls = []

    def mkdir(paths, mode):
        calls.append(list(paths))
        assert paths == (["/shared"] if shared_parent else ["/blocked", "/other"])
        raise failure

    monkeypatch.setattr(dummy_fs._client, "mkdir_many", mkdir)
    with pytest.raises(PermissionError) as raised:
        dummy_fs.copy(
            ["/source-file", "/dir-a", "/dir-b"],
            ["/out", *destinations],
            symlinks=True,
        )
    assert raised.value is failure
    assert getattr(failure, "index", None) == (None if shared_parent else 2)
    assert (failure.status_domain, failure.status_code) == ("nfs", 13)
    assert len(calls) == 1


def test_directory_copy_followed_metadata_error_rebases_filtered_subset(
    dummy_fs, monkeypatch
):
    dummy_fs.pipe_file("/source-file", b"data")
    for path in ["/dir-a", "/dir-b", "/exists"]:
        dummy_fs.mkdir(path)
    failure = TimeoutError("lost directory metadata reply")
    failure.transport_kind = "timeout"
    failure.index = 0

    def stat(paths):
        assert paths == ["/exists"]
        raise failure

    monkeypatch.setattr(dummy_fs._client, "stat_many", stat)
    with pytest.raises(TimeoutError) as raised:
        dummy_fs.copy(
            ["/source-file", "/dir-a", "/dir-b"],
            ["/out", "/missing", "/exists"],
            symlinks=True,
        )
    assert raised.value is failure
    assert failure.index == 2
    assert failure.transport_kind == "timeout"


@pytest.mark.parametrize("mode", ["wb", "ab"])
@pytest.mark.parametrize("native_index", [0, None])
def test_legacy_grouped_write_error_keeps_public_file_position(
    dummy_fs, monkeypatch, mode, native_index
):
    dummy_fs.pipe({"/a": b"old-a", "/b": b"old-b"})
    dummy_fs.write_buffering = True
    dummy_fs.batch_size = 1
    monkeypatch.setattr(dummy_fs._client, "_native_has_vector_outcomes", False)
    method = "append_many" if mode == "ab" else "pwrite_many"
    original = getattr(dummy_fs._client, method)
    failure = PermissionError(errno.EACCES, "legacy write denied")
    failure.index = native_index
    failure.status_domain = "nfs"
    failure.status_code = 13
    calls = []

    def write(*args, **kwargs):
        calls.append(args)
        if len(calls) == 2:
            raise failure
        return original(*args, **kwargs)

    monkeypatch.setattr(dummy_fs._client, method, write)
    with pytest.raises(PermissionError) as raised:
        entries = OpenFiles(
            [OpenFile(dummy_fs, path, mode=mode) for path in ["/a", "/b"]],
            mode=mode,
            fs=dummy_fs,
        )
        with entries as files:
            files[0].write(b"new-a")
            files[1].write(b"new-b")
    assert raised.value is failure
    assert failure.index == (1 if native_index == 0 else None)
    if native_index == 0:
        assert failure.filename == "/b"
    assert (failure.status_domain, failure.status_code) == ("nfs", 13)
    assert len(calls) == 2
    assert dummy_fs.cat_file("/a") == (b"old-a" if mode == "ab" else b"") + b"new-a"
    assert dummy_fs.cat_file("/b") == (b"old-b" if mode == "ab" else b"")
    assert not dummy_fs._client._fds
    assert not dummy_fs._client._deferred_close
