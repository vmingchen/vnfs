"""Progress callback coverage for vectorized fsspec transfers."""

import errno

import pytest
from fsspec.callbacks import Callback


class RecordingCallback(Callback):
    """Capture parent and branched-child state without relying on tqdm."""

    def __init__(self, root=None, paths=None):
        super().__init__()
        self.root = self if root is None else root
        self.paths = paths
        self.events = []
        if root is None:
            self.children = []

    def call(self, **kwargs):
        self.events.append((self.size, self.value))

    def branched(self, path_1, path_2, **kwargs):
        child = type(self)(root=self.root, paths=(path_1, path_2))
        self.root.children.append(child)
        return child


def _children(callback):
    return {child.paths: child for child in callback.children}


def _assert_complete(callback, size):
    assert callback.size == size
    assert callback.value == size
    assert callback.events[-1] == (size, size)


def test_cat_callbacks_cover_batched_streamed_ranges_and_errors(dummy_fs):
    dummy_fs.max_batch_bytes = 5
    dummy_fs.transfer_chunk_size = 2
    dummy_fs.pipe({"/small": b"abc", "/large": b"1234567"})

    callback = RecordingCallback()
    assert dummy_fs.cat(["/small", "/large"], callback=callback) == {
        "/small": b"abc",
        "/large": b"1234567",
    }
    _assert_complete(callback, 2)
    children = _children(callback)
    _assert_complete(children[("/small", "<memory>")], 3)
    _assert_complete(children[("/large", "<memory>")], 7)
    assert [value for _, value in children[("/large", "<memory>")].events] == [
        0,
        2,
        4,
        6,
        7,
    ]

    direct = RecordingCallback()
    assert dummy_fs.cat_file("/large", start=1, end=5, callback=direct) == b"2345"
    _assert_complete(direct, 4)
    assert direct.children == []

    ranges = RecordingCallback()
    result = dummy_fs.cat_ranges(
        ["/small", "/missing", "/large"],
        [0, 0, 2],
        [2, 1, 5],
        callback=ranges,
    )
    assert result[0] == b"ab"
    assert isinstance(result[1], FileNotFoundError)
    assert result[2] == b"345"
    _assert_complete(ranges, 3)
    range_children = _children(ranges)
    _assert_complete(range_children[("/small", "<memory>")], 2)
    _assert_complete(range_children[("/large", "<memory>")], 3)
    assert ("/missing", "<memory>") not in range_children


def test_pipe_callbacks_cover_bulk_direct_streaming_and_create(dummy_fs):
    dummy_fs.max_batch_bytes = 5
    dummy_fs.transfer_chunk_size = 2

    callback = RecordingCallback()
    dummy_fs.pipe({"/small": b"abc", "/large": b"1234567"}, callback=callback)
    _assert_complete(callback, 2)
    children = _children(callback)
    _assert_complete(children[("<memory>", "/small")], 3)
    _assert_complete(children[("<memory>", "/large")], 7)
    assert [value for _, value in children[("<memory>", "/large")].events] == [
        0,
        2,
        4,
        6,
        7,
    ]

    direct = RecordingCallback()
    dummy_fs.pipe_file("/exclusive", b"abcdef", mode="create", callback=direct)
    _assert_complete(direct, 6)
    assert [value for _, value in direct.events] == [0, 2, 4, 6]


def test_put_and_get_callbacks_finish_parent_and_report_file_bytes(dummy_fs, tmp_path):
    dummy_fs.max_batch_bytes = 5
    dummy_fs.transfer_chunk_size = 2
    local_a = tmp_path / "a.bin"
    local_b = tmp_path / "b.bin"
    local_a.write_bytes(b"abc")
    local_b.write_bytes(b"1234567")

    put_callback = RecordingCallback()
    dummy_fs.put(
        [str(local_a), str(local_b)],
        ["/a.bin", "/b.bin"],
        callback=put_callback,
    )
    _assert_complete(put_callback, 2)
    put_children = _children(put_callback)
    _assert_complete(put_children[(str(local_a), "/a.bin")], 3)
    _assert_complete(put_children[(str(local_b), "/b.bin")], 7)

    out_a = tmp_path / "out-a.bin"
    out_b = tmp_path / "out-b.bin"
    get_callback = RecordingCallback()
    dummy_fs.get(
        ["/a.bin", "/b.bin"],
        [str(out_a), str(out_b)],
        callback=get_callback,
    )
    _assert_complete(get_callback, 2)
    get_children = _children(get_callback)
    _assert_complete(get_children[("/a.bin", str(out_a))], 3)
    _assert_complete(get_children[("/b.bin", str(out_b))], 7)
    assert out_a.read_bytes() == b"abc"
    assert out_b.read_bytes() == b"1234567"


def test_copy_callbacks_cover_single_list_glob_and_recursive(dummy_fs):
    dummy_fs.mkdir("/src")
    dummy_fs.pipe({"/src/a.bin": b"abc", "/src/b.bin": b"12345"})

    direct = RecordingCallback()
    dummy_fs.cp_file("/src/a.bin", "/direct.bin", callback=direct)
    _assert_complete(direct, 3)

    dummy_fs.mkdir("/list")
    listed = RecordingCallback()
    dummy_fs.copy(
        ["/src/a.bin", "/src/b.bin"],
        ["/list/a.bin", "/list/b.bin"],
        callback=listed,
    )
    _assert_complete(listed, 2)
    listed_children = _children(listed)
    _assert_complete(listed_children[("/src/a.bin", "/list/a.bin")], 3)
    _assert_complete(listed_children[("/src/b.bin", "/list/b.bin")], 5)

    dummy_fs.mkdir("/glob")
    globbed = RecordingCallback()
    dummy_fs.copy("/src/*.bin", "/glob/", callback=globbed)
    _assert_complete(globbed, 2)
    assert dummy_fs.cat_file("/glob/a.bin") == b"abc"
    assert dummy_fs.cat_file("/glob/b.bin") == b"12345"

    recursive = RecordingCallback()
    dummy_fs.copy("/src", "/tree", recursive=True, callback=recursive)
    _assert_complete(recursive, 2)
    assert dummy_fs.cat_file("/tree/a.bin") == b"abc"
    assert dummy_fs.cat_file("/tree/b.bin") == b"12345"


def test_none_callback_is_accepted_for_all_transfer_entry_points(dummy_fs, tmp_path):
    source = tmp_path / "source"
    target = tmp_path / "target"
    source.write_bytes(b"data")

    dummy_fs.pipe_file("/a", b"data", callback=None)
    dummy_fs.pipe({"/b": b"data"}, callback=None)
    assert dummy_fs.cat_file("/a", callback=None) == b"data"
    assert dummy_fs.cat(["/a", "/b"], callback=None) == {
        "/a": b"data",
        "/b": b"data",
    }
    assert dummy_fs.cat_ranges(["/a"], 0, 2, callback=None) == [b"da"]
    dummy_fs.put(str(source), "/put", callback=None)
    dummy_fs.get("/put", str(target), callback=None)
    dummy_fs.cp_file("/a", "/cp-file", callback=None)
    dummy_fs.copy(["/a"], ["/copy"], callback=None)
    assert target.read_bytes() == b"data"


@pytest.mark.parametrize("fs_fixture", ["nfs_fs"])
def test_callback_smoke_on_network_backends(request, fs_fixture, tmp_path):
    fs = request.getfixturevalue(fs_fixture)
    fs.mkdir("/callback")

    pipe_callback = RecordingCallback()
    fs.pipe({"/callback/a": b"abc", "/callback/b": b"defg"}, callback=pipe_callback)
    _assert_complete(pipe_callback, 2)

    cat_callback = RecordingCallback()
    assert fs.cat(["/callback/a", "/callback/b"], callback=cat_callback) == {
        "/callback/a": b"abc",
        "/callback/b": b"defg",
    }
    _assert_complete(cat_callback, 2)

    copy_callback = RecordingCallback()
    fs.copy(
        ["/callback/a", "/callback/b"],
        ["/callback/c", "/callback/d"],
        callback=copy_callback,
    )
    _assert_complete(copy_callback, 2)

    source = tmp_path / f"{fs_fixture}-source"
    target = tmp_path / f"{fs_fixture}-target"
    source.write_bytes(b"transfer")
    put_callback = RecordingCallback()
    fs.put(str(source), "/callback/upload", callback=put_callback)
    _assert_complete(put_callback, 1)
    get_callback = RecordingCallback()
    fs.get("/callback/upload", str(target), callback=get_callback)
    _assert_complete(get_callback, 1)
    assert target.read_bytes() == b"transfer"


@pytest.mark.parametrize("large", [False, True])
@pytest.mark.parametrize("on_error", ["raise", "return", "omit"])
@pytest.mark.parametrize("stage", ["branch", "enter", "size", "update", "exit"])
def test_cat_callback_oserror_is_not_a_file_error(dummy_fs, large, on_error, stage):
    import errno

    cause = PermissionError(errno.EACCES, "callback failure")
    dummy_fs.pipe_file("/payload", b"data")
    dummy_fs.max_batch_bytes = 1 if large else 16
    dummy_fs.transfer_chunk_size = 2

    class Child(Callback):
        def __enter__(self):
            if stage == "enter":
                raise cause
            return self

        def __exit__(self, *args):
            if stage == "exit":
                raise cause

        def set_size(self, size):
            if stage == "size":
                raise cause
            super().set_size(size)

        def relative_update(self, increment=1):
            if stage == "update":
                raise cause
            super().relative_update(increment)

    class Parent(Callback):
        def branched(self, *args, **kwargs):
            if stage == "branch":
                raise cause
            return Child()

    with pytest.raises(PermissionError) as caught:
        dummy_fs.cat(["/payload"], on_error=on_error, callback=Parent())
    assert caught.value is cause
    assert not hasattr(cause, "index"), "callback failures have no source-file slot"
    assert not dummy_fs._client._fds


@pytest.mark.parametrize("large", [False, True])
@pytest.mark.parametrize("on_error", ["raise", "return", "omit"])
def test_cat_real_read_errors_keep_per_file_policy(dummy_fs, large, on_error):
    import errno

    dummy_fs.pipe_file("/denied", b"data")
    dummy_fs.max_batch_bytes = 1 if large else 16
    dummy_fs.transfer_chunk_size = 2
    native_path = dummy_fs._native_path("/denied")
    dummy_fs._client.chmod(native_path, 0)
    try:
        if on_error == "raise":
            with pytest.raises(PermissionError) as caught:
                dummy_fs.cat(["/denied"], on_error=on_error)
            error = caught.value
        else:
            result = dummy_fs.cat(["/denied"], on_error=on_error)
            if on_error == "omit":
                assert result == {}
                return
            error = result["/denied"]
        assert isinstance(error, PermissionError)
        assert error.errno == errno.EACCES
        assert error.index == 0
    finally:
        dummy_fs._client.chmod(native_path, 0o600)
    assert not dummy_fs._client._fds


@pytest.mark.parametrize("occupied", [False, True])
def test_put_counts_directories_only_after_creation(dummy_fs, tmp_path, occupied):
    source = tmp_path / "directory"
    source.mkdir()
    callback = RecordingCallback()
    if occupied:
        dummy_fs.pipe_file("/target", b"original")
        with pytest.raises(FileExistsError):
            dummy_fs.put([source], ["/target"], callback=callback)
        assert callback.size == 1
        assert callback.value == 0
        assert dummy_fs.cat_file("/target") == b"original"
    else:
        dummy_fs.put([source], ["/target"], callback=callback)
        _assert_complete(callback, 1)
        assert dummy_fs.isdir("/target")


@pytest.mark.parametrize("operation", ["pipe", "batched_put", "streamed_put"])
@pytest.mark.parametrize(
    "failure_at", ["child_exit", "parent_update", "suppressed_chunk"]
)
def test_caught_callback_failure_discards_only_its_transaction_writer(
    dummy_fs, tmp_path, operation, failure_at
):
    fs = dummy_fs
    first, second = tmp_path / "first", tmp_path / "second"
    first.write_bytes(b"ok")
    second.write_bytes(b"unpublished payload")
    if operation == "streamed_put":
        fs.max_batch_bytes = 4
    failure = OSError(errno.EIO, "callback could not finish")

    class Child(Callback):
        def __init__(self, destination):
            super().__init__()
            self.destination = destination

        def relative_update(self, inc=1):
            if self.destination == "/second" and failure_at == "suppressed_chunk":
                raise failure
            return super().relative_update(inc)

        def __exit__(self, *args):
            if self.destination == "/second":
                if failure_at == "child_exit":
                    raise failure
                if failure_at == "suppressed_chunk" and args[1] is failure:
                    return True
            return super().__exit__(*args)

    class Progress(Callback):
        def branched(self, path_1, path_2, **kwargs):
            return Child(path_2)

        def relative_update(self, inc=1):
            if self.value == 1 and failure_at == "parent_update":
                raise failure
            return super().relative_update(inc)

    with fs.transaction:
        with pytest.raises(OSError) as caught:
            if operation == "pipe":
                fs.pipe(
                    {"/first": b"ok", "/second": b"unpublished payload"},
                    callback=Progress(),
                )
            else:
                fs.put([first, second], ["/first", "/second"], callback=Progress())
        assert caught.value is failure
        assert not hasattr(failure, "index")

    assert fs.cat_file("/first") == b"ok"
    assert not fs.exists("/second")
    assert not fs._client._fds


@pytest.mark.parametrize("operation", ["cat", "recursive", "get", "put"])
def test_child_callback_cannot_hide_an_interrupted_transfer(
    dummy_fs, tmp_path, operation
):
    fs = dummy_fs
    fs.mkdir("/src")
    fs.pipe_file("/src/file", b"payload")
    fs.max_batch_bytes = 4
    fs.transfer_chunk_size = 2
    local = tmp_path / "local-file"
    cause = RuntimeError("interrupted")

    class Child(Callback):
        def relative_update(self, increment=1):
            raise cause

        def __exit__(self, *args):
            return True

    class Parent(Callback):
        def branched(self, *args, **kwargs):
            return Child()

    callback = Parent()
    with pytest.raises(RuntimeError) as caught:
        if operation == "cat":
            fs.cat(["/src/file"], callback=callback)
        elif operation == "recursive":
            fs.cat("/src", recursive=True, callback=callback)
        elif operation == "get":
            fs.get("/src/file", local, callback=callback)
        else:
            local.write_bytes(b"payload")
            fs.put(local, "/uploaded", callback=callback)
    assert caught.value is cause
    assert callback.value == 0
    assert not fs._client._fds


@pytest.mark.parametrize("mixed", [False, True])
def test_short_batch_progress_includes_siblings(dummy_fs, monkeypatch, mixed):
    callback = RecordingCallback()

    def write_many(paths, datas, truncate):
        if mixed:
            error = OSError(errno.EIO, "write failed")
            error.index = 0
            error.failure_state = "unknown"
            error.bytes_written = 2
            error._completed_writes = [1]
            error._partial_writes = [(2, 1)]
            raise error
        return [2, 4, 1]

    monkeypatch.setattr(dummy_fs._client, "write_many", write_many)
    with pytest.raises(OSError) as caught:
        dummy_fs._write_batch(
            ["/a", "/b", "/c"],
            [b"data"] * 3,
            callback=callback,
            callback_pairs=[("src", path) for path in "abc"],
            input_indices=[7, 8, 9],
        )
    assert caught.value.index == 7
    assert caught.value.bytes_written == 2
    assert caught.value.failure_state == ("unknown" if mixed else "failed")
    assert callback.value == 1
    assert {c.paths[1]: c.value for c in callback.children} == {"a": 2, "b": 4, "c": 1}


@pytest.mark.parametrize("written", [[], [5], [-1], [True]])
def test_invalid_write_count_never_reports_completion(dummy_fs, monkeypatch, written):
    callback = RecordingCallback()
    monkeypatch.setattr(dummy_fs._client, "write_many", lambda *a, **kw: written)
    with pytest.raises(OSError) as caught:
        dummy_fs._write_batch(["/a"], [b"data"], callback=callback)
    assert caught.value.failure_state == "unknown"
    assert callback.value == 0


@pytest.mark.parametrize("operation", ["create", "put"])
def test_child_cleanup_preserves_mutation_failure(
    dummy_fs, tmp_path, monkeypatch, operation
):
    cause = OSError(errno.EIO, "interrupted")
    cause.failure_state = "unknown"
    cause.bytes_written = 1
    cleanup = RuntimeError("callback cleanup failed")

    class Child(Callback):
        def __exit__(self, *args):
            raise cleanup

    class Parent(Callback):
        def branched(self, *args, **kwargs):
            return Child()

    def fail(*args, **kwargs):
        raise cause

    monkeypatch.setattr(dummy_fs._client, "pwrite", fail)
    with pytest.raises(OSError) as caught:
        if operation == "create":
            dummy_fs.pipe({"/dest": b"abc"}, mode="create", callback=Parent())
        else:
            local = tmp_path / "data"
            local.write_bytes(b"abc")
            dummy_fs.max_batch_bytes = 2
            dummy_fs.put(str(local), "/dest", callback=Parent())
    assert caught.value.failure_state == "unknown"
    assert caught.value.bytes_written == 1
    assert caught.value.__cause__ is cleanup


def test_pipe_file_measures_the_actual_buffer(dummy_fs, monkeypatch):
    class Understated(bytes):
        def __len__(self):
            return 1

    def unexpected(*args, **kwargs):
        pytest.fail("oversized payload sent in a single batch")

    dummy_fs.max_batch_bytes = 2
    monkeypatch.setattr(dummy_fs._client, "write_many", unexpected)
    callback = RecordingCallback()
    dummy_fs.pipe_file("/value", Understated(b"abcde"), callback=callback)
    assert callback.size == callback.value == 5
    assert dummy_fs.cat_file("/value") == b"abcde"
