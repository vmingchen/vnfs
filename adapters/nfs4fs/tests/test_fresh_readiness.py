"""Regression coverage for the October 11 production readiness review."""

import errno
import gzip
import shutil

import pytest
from fsspec.callbacks import Callback
from fsspec.core import OpenFile, OpenFiles


@pytest.fixture(params=["dummy_fs", "nfs_fs"])
def fs(request):
    return request.getfixturevalue(request.param)


@pytest.mark.parametrize("operation", ["scalar", "group", "pipe", "put"])
@pytest.mark.parametrize("commit", [False, True])
def test_transaction_write_entry_points_defer_all_sizes(
    fs, tmp_path, operation, commit
):
    fs.max_batch_bytes = 8
    fs.transfer_chunk_size = 4
    fs.auto_mkdir = True
    values = [b"x" * size for size in (7, 8, 13)]
    paths = ["/existing", "/new", "/missing/child"]
    fs.pipe_file(paths[0], b"original")
    transaction = fs.transaction
    transaction.__enter__()
    try:
        if operation == "group":
            with OpenFiles(
                [OpenFile(fs, p, "wb") for p in paths], mode="wb", fs=fs
            ) as files:
                for file, value in zip(files, values):
                    file.write(value)
        elif operation == "pipe":
            fs.pipe(dict(zip(paths, values)))
        elif operation == "put":
            local = [tmp_path / f"source-{i}" for i in range(3)]
            for path, value in zip(local, values):
                path.write_bytes(value)
            fs.put([str(p) for p in local], paths)
        else:
            for path, value in zip(paths, values):
                with fs.open(path, "wb") as file:
                    file.write(value)
        assert fs.cat_file(paths[0]) == b"original"
        assert not fs.exists("/new")
        assert not fs.exists("/missing")
    finally:
        transaction.complete(commit=commit)
    if commit:
        assert [fs.cat_file(path) for path in paths] == values
    else:
        assert fs.cat_file(paths[0]) == b"original"
        assert not fs.exists("/new")
        assert not fs.exists("/missing")
    assert not fs._client._fds


@pytest.mark.parametrize("mode", ["wb", "ab", "xb"])
@pytest.mark.parametrize("compression", [None, "gzip"])
def test_transaction_group_wrappers_finalize_before_publication(fs, mode, compression):
    with fs.transaction:
        entries = [
            OpenFile(fs, "/wrapped", mode.replace("b", "t"), compression=compression)
        ]
        with OpenFiles(entries, mode=mode, fs=fs) as files:
            files[0].write("hello\n")
        assert not fs.exists("/wrapped")
    data = fs.cat_file("/wrapped")
    assert (gzip.decompress(data) if compression else data) == b"hello\n"


@pytest.mark.parametrize("mode", ["rb+", "wb+", "ab+", "xb+"])
@pytest.mark.parametrize("grouped", [False, True])
def test_transaction_update_modes_rejected_without_mutation(fs, mode, grouped):
    fs.pipe_file("/existing", b"original")
    with fs.transaction:
        with pytest.raises(NotImplementedError, match="update"):
            if grouped:
                fs.open_many([OpenFile(fs, "/existing", mode)])
            else:
                fs.open("/existing", mode)
    assert fs.cat_file("/existing") == b"original"
    assert not fs._client._fds


@pytest.mark.parametrize("permissions", [0o600, 0o640, None])
def test_transaction_stage_is_private_and_preserves_destination_mode(
    fs, monkeypatch, permissions
):
    if permissions is not None:
        fs.pipe_file("/secret", b"old")
        fs._client.chmod(fs._native_path("/secret"), permissions)
    write = fs._client.pwrite
    observed = []

    def check_private(fd, data, offset):
        observed.append(fs._client.fstat(fd)["mode"] & 0o777)
        assert observed[-1] == 0o600
        return write(fd, data, offset)

    monkeypatch.setattr(fs._client, "pwrite", check_private)
    with fs.transaction:
        with fs.open("/secret", "wb") as file:
            file.write(b"private contents")
    assert observed
    assert fs.info("/secret")["mode"] & 0o777 == (
        0o600 if permissions is None else permissions
    )
    assert fs.cat_file("/secret") == b"private contents"
    assert not any(".nfs4fs-txn-" in p for p in fs.ls("/", detail=False))


def test_transaction_metadata_failure_preserves_original_and_cleans_stage(
    fs, monkeypatch
):
    fs.pipe_file("/secret", b"old")
    fs._client.chmod(fs._native_path("/secret"), 0o640)

    def fail(*args):
        raise PermissionError(errno.EACCES, "injected metadata failure")

    monkeypatch.setattr(fs._client, "chmod", fail)
    with pytest.raises(PermissionError, match="metadata failure"):
        with fs.transaction:
            with fs.open("/secret", "wb") as file:
                file.write(b"new")
    assert fs.cat_file("/secret") == b"old"
    assert fs.info("/secret")["mode"] & 0o777 == 0o640
    assert not any(".nfs4fs-txn-" in p for p in fs.ls("/", detail=False))
    assert not fs._client._fds


@pytest.mark.parametrize("size", [7, 8, 13])
def test_put_invalid_mode_has_no_side_effects(fs, tmp_path, size):
    fs.max_batch_bytes = 8
    fs.auto_mkdir = True
    fs.pipe_file("/existing", b"original")
    source = tmp_path / "source"
    source.write_bytes(b"x" * size)
    with pytest.raises(ValueError, match="mode"):
        fs.put(str(source), "/existing", mode="typo")
    assert fs.cat_file("/existing") == b"original"
    directory = tmp_path / "tree"
    directory.mkdir()
    (directory / "child").write_bytes(b"x" * size)
    with pytest.raises(ValueError, match="mode"):
        fs.put(str(directory), "/new-directory", recursive=True, mode="typo")
    assert not fs.exists("/new-directory")


@pytest.mark.parametrize("cache", ["none", "readahead"])
@pytest.mark.parametrize("grouped", [False, True])
@pytest.mark.parametrize("data", [b"x" * 7 + b"\n", b"x" * 8 + b"\n", b"x" * 32])
@pytest.mark.parametrize("method", ["readline", "readuntil", "__next__"])
def test_line_reads_obey_aggregate_budget(fs, cache, grouped, data, method):
    fs.read_all_max_total_bytes = 8
    fs.block_size = 4
    fs.cache_type = cache
    fs.pipe_file("/line", data)
    context = (
        OpenFiles([OpenFile(fs, "/line", "rb")], mode="rb", fs=fs)
        if grouped
        else fs.open("/line", "rb")
    )
    with context as opened:
        file = opened[0] if grouped else opened
        if len(data) > 8:
            with pytest.raises(OSError) as error:
                getattr(file, method)()
            assert error.value.errno == errno.EFBIG
        else:
            assert getattr(file, method)() == data


@pytest.mark.parametrize("cache", ["none", "readahead", "mmap"])
@pytest.mark.parametrize("line", [b"abcd\n", b"abcdef\n"])
@pytest.mark.parametrize("method", ["readline", "readuntil"])
def test_over_budget_line_read_retains_cursor(fs, cache, line, method):
    fs.read_all_max_total_bytes = 4
    fs.block_size = 2
    fs.pipe_file("/line", b"!" + line)
    with fs.open("/line", "rb", cache_type=cache) as file:
        file.seek(1)
        with pytest.raises(OSError) as error:
            getattr(file, method)()
        assert error.value.errno == errno.EFBIG
        assert file.tell() == 1
        assert file.read(2) == b"ab"


@pytest.mark.parametrize("cache", ["none", "readahead"])
def test_readuntil_cross_block_delimiter_and_nonzero_offset(fs, cache):
    fs.read_all_max_total_bytes = 8
    fs.block_size = 4
    fs.pipe_file("/line", b"skipabcENDtail")
    with fs.open("/line", "rb", cache_type=cache) as file:
        file.seek(4)
        assert file.readuntil(b"END") == b"abcEND"
        assert file.tell() == 10
        assert file.read(4) == b"tail"


@pytest.mark.parametrize("cache", ["none", "readahead"])
@pytest.mark.parametrize("grouped", [False, True])
@pytest.mark.parametrize("method", ["readline", "readuntil", "__next__"])
@pytest.mark.parametrize("data,offset", [(b"", 0), (b"line\n", 0), (b"line\n", 5)])
def test_zero_budget_line_reads_distinguish_eof(
    fs, cache, grouped, method, data, offset
):
    fs.pipe_file("/zero-budget", data)
    fs.read_all_max_total_bytes = 0
    fs.cache_type = cache
    context = (
        OpenFiles([OpenFile(fs, "/zero-budget", "rb")], mode="rb", fs=fs)
        if grouped
        else fs.open("/zero-budget", "rb")
    )
    with context as opened:
        file = opened[0] if grouped else opened
        file.seek(offset)
        if offset < len(data):
            with pytest.raises(OSError) as error:
                getattr(file, method)()
            assert error.value.errno == errno.EFBIG
        elif method == "__next__":
            with pytest.raises(StopIteration):
                next(file)
        else:
            assert getattr(file, method)() == b""
        assert file.tell() == offset


def test_zero_budget_uncached_line_probe_observes_growth(fs):
    fs.pipe_file("/growing-line", b"")
    fs.read_all_max_total_bytes = 0
    with fs.open("/growing-line", "rb", cache_type="none") as file:
        fs.pipe_file("/growing-line", b"grown\n")
        with pytest.raises(OSError) as error:
            file.readline()
        assert error.value.errno == errno.EFBIG
        assert file.tell() == 0


@pytest.mark.parametrize("alias", ["same", "hardlink", "symlink", "directory"])
def test_oversized_copy_alias_never_modifies_source(fs, alias):
    fs.mkdir("/real")
    payload = b"a" * (16 * 1024 * 1024) + b"end-marker"
    fs.pipe_file("/real/source", payload)
    if alias == "same":
        dest = "/real/source"
    elif alias == "directory":
        fs.symlink("real", "/alias")
        dest = "/alias/source"
    else:
        dest = "/alias"
        if alias == "hardlink":
            fs.hardlink("/real/source", dest)
        else:
            fs.symlink("real/source", dest)
    with pytest.raises(shutil.SameFileError):
        fs.cp_file("/real/source", dest)
    assert fs.size("/real/source") == len(payload)
    with fs.open("/real/source", "rb", cache_type="none") as source:
        for start in range(0, len(payload), 1024 * 1024):
            assert source.read(1024 * 1024) == payload[start : start + 1024 * 1024]


@pytest.mark.parametrize("commit", [False, True])
def test_transaction_append_preserves_existing_data(fs, commit):
    fs.pipe_file("/append", b"original")
    transaction = fs.transaction
    transaction.__enter__()
    with OpenFiles([OpenFile(fs, "/append", "ab")], mode="ab", fs=fs) as files:
        files[0].write(b"+new")
    assert fs.cat_file("/append") == b"original"
    transaction.complete(commit=commit)
    assert fs.cat_file("/append") == (b"original+new" if commit else b"original")


@pytest.mark.parametrize("upload", ["recursive", "scalar-overwrite", "scalar-create"])
def test_transaction_directory_upload_rejected_before_creation(fs, tmp_path, upload):
    source = tmp_path / "tree"
    source.mkdir()
    (source / "child").write_bytes(b"data")
    with fs.transaction:
        with pytest.raises(NotImplementedError, match="directory"):
            if upload == "recursive":
                fs.put(str(source), "/new-tree", recursive=True)
            else:
                fs.put_file(source, "/new-tree", mode=upload.removeprefix("scalar-"))
    assert not fs.exists("/new-tree")
    if upload != "recursive":
        fs.put_file(source, "/new-tree", mode=upload.removeprefix("scalar-"))
        assert fs.isdir("/new-tree")


def test_transaction_preparation_interrupt_removes_private_stage(fs, monkeypatch):
    fs.pipe_file("/existing", b"original")

    def interrupted(*args):
        raise KeyboardInterrupt()

    monkeypatch.setattr(fs._client, "pwrite", interrupted)
    with pytest.raises(KeyboardInterrupt):
        with fs.transaction:
            with fs.open("/existing", "wb") as file:
                file.write(b"replacement")
    assert fs.cat_file("/existing") == b"original"
    assert not any(".nfs4fs-txn-" in p for p in fs.ls("/", detail=False))
    assert not fs._client._fds


def test_transaction_file_list_retains_vector_publication(fs, tmp_path, monkeypatch):
    sources = [tmp_path / f"file-{i}" for i in range(3)]
    for source in sources:
        source.write_bytes(b"value")
    batches = []
    rename = fs._client.rename_many

    def record(pairs):
        batches.append(len(pairs))
        return rename(pairs)

    monkeypatch.setattr(fs._client, "rename_many", record)
    with fs.transaction:
        fs.put([str(source) for source in sources], ["/a", "/b", "/c"])
    assert batches == [3]


def test_transaction_permissions_do_not_trust_cached_metadata(fs, monkeypatch):
    fs.pipe_file("/secret", b"old")
    fs._client.chmod(fs._native_path("/secret"), 0o600)
    with fs.transaction:
        with fs.open("/secret", "wb") as file:
            file.write(b"new")
        with monkeypatch.context() as patch:
            patch.setattr(fs, "info", lambda path, **kwargs: {"mode": 0o644})
            file.prepare()
    assert fs.info("/secret")["mode"] & 0o777 == 0o600


@pytest.mark.parametrize("failed_index", [0, 2])
def test_transaction_group_setup_failure_closes_failed_and_previous_entries(
    fs, failed_index
):
    fs.pipe_file("/reader", b"readable")
    entries = [
        OpenFile(fs, "/reader", "rb"),
        OpenFile(fs, "/writer", "wb"),
        OpenFile(fs, "/reader", "rb"),
    ]
    entries[failed_index] = OpenFile(fs, "/reader", "rt", encoding="invalid-codec")
    try:
        with pytest.raises(LookupError, match="invalid-codec"):
            with fs.transaction:
                fs.open_many(entries)
        assert not fs._client._fds
        assert all(not entry.fobjects for entry in entries)
        assert not fs.exists("/writer")
    finally:
        for entry in entries:
            entry.close()


@pytest.mark.parametrize("operation", ["group", "pipe", "put"])
def test_caught_transaction_write_error_preserves_previous_enrollment(
    fs, tmp_path, operation
):
    class StopAfterWrite(Callback):
        def relative_update(self, delta=1):
            with fs.open("/checkpoint", "wb") as checkpoint:
                checkpoint.write(b"staged from callback")
            raise ValueError("stop after a staged write")

    fs.transfer_chunk_size = 4
    fs.pipe_file("/existing", b"original")
    source = tmp_path / "upload"
    source.write_bytes(b"partial failure")

    with fs.transaction:
        fs.pipe_file("/independent", b"commit")
        if operation == "group":
            with pytest.raises(FileNotFoundError):
                fs.open_many(
                    [OpenFile(fs, "/existing", "wb"), OpenFile(fs, "/missing", "rb")]
                )
        else:
            with pytest.raises(ValueError, match="stop after a staged write"):
                if operation == "pipe":
                    fs.pipe_file(
                        "/existing", b"partial failure", callback=StopAfterWrite()
                    )
                else:
                    fs.put_file(source, "/existing", callback=StopAfterWrite())
    assert fs.cat_file("/existing") == b"original"
    assert fs.cat_file("/independent") == b"commit"
    if operation != "group":
        assert fs.cat_file("/checkpoint") == b"staged from callback"
    assert not fs._client._fds


@pytest.mark.parametrize("signature", ["legacy", "uninspectable"])
@pytest.mark.parametrize(
    "operation", ["manual", "append", "scalar", "group", "pipe", "put"]
)
def test_transaction_rejects_old_native_before_spooling(
    tmp_path, monkeypatch, signature, operation
):
    from types import SimpleNamespace

    from nfs4fs import Nfs4FileSystem, _native
    from vfsi_fsspec import _fs as engine

    class LegacyClient:
        def __init__(self, *args, **kwargs):
            self.native = _native.NfsClient(*args, **kwargs)

        def __getattr__(self, name):
            return getattr(self.native, name)

        def open(self, path, mode):
            return self.native.open(path, mode)

        def read_all_many(self, paths, max_total_bytes=None):
            if max_total_bytes is None:
                return self.native.read_all_many(paths)
            return self.native.read_all_many(paths, max_total_bytes=max_total_bytes)

    if signature == "uninspectable":
        LegacyClient.open.__signature__ = object()

    class LegacyFs(Nfs4FileSystem):
        _native_module = SimpleNamespace(NfsClient=LegacyClient)

    source = tmp_path / "source"
    source.write_bytes(b"new")
    with LegacyFs(
        backend="dummy",
        dummy_root=str(tmp_path / "remote"),
        skip_instance_cache=True,
        auto_mkdir=True,
    ) as target:
        # Ordinary I/O remains usable with an older native adapter.
        target.pipe_file("/existing", b"original")
        with target.open("/existing", "rb") as reader:
            assert reader.read() == b"original"
        spool = engine.tempfile.SpooledTemporaryFile
        allocations = []

        def record_spool(*args, **kwargs):
            allocations.append(True)
            return spool(*args, **kwargs)

        monkeypatch.setattr(engine.tempfile, "SpooledTemporaryFile", record_spool)
        with target.transaction:
            with pytest.raises(ImportError, match="upgrade"):
                if operation in ("manual", "append"):
                    target.open(
                        "/existing",
                        "ab" if operation == "append" else "wb",
                        autocommit=False,
                    )
                elif operation == "scalar":
                    target.open("/missing/file", "wb")
                elif operation == "group":
                    target.open_many([OpenFile(target, "/missing/file", "wb")])
                elif operation == "pipe":
                    target.pipe_file("/missing/file", b"new")
                else:
                    target.put(str(source), "/missing/file")
            assert not target.transaction.files
        assert allocations == []
        assert target.cat_file("/existing") == b"original"
        assert not target.exists("/missing")
        assert not target._client._fds


@pytest.mark.parametrize("withdirs", [False, True])
def test_du_maxdepth_excludes_deeper_files(dummy_fs, withdirs):
    root = "/du-maxdepth"
    dummy_fs.mkdir(f"{root}/child", create_parents=True)
    dummy_fs.pipe_file(f"{root}/root.txt", b"r")
    dummy_fs.pipe_file(f"{root}/child/deeper.txt", b"d")
    expected = {"nfs4:///du-maxdepth/root.txt": 1}
    if withdirs:
        expected["nfs4:///du-maxdepth"] = dummy_fs.info(root)["size"]
        expected["nfs4:///du-maxdepth/child"] = dummy_fs.info(f"{root}/child")["size"]

    assert dummy_fs.du(root, total=False, withdirs=withdirs, maxdepth=1) == expected


def test_walk_error_handler_reaches_unreadable_subdirectory(dummy_fs, monkeypatch):
    root = "/walk-on-error"
    locked = f"{root}/top/locked"
    readable = f"{root}/top/readable"
    dummy_fs.mkdir(locked, create_parents=True)
    dummy_fs.mkdir(readable, create_parents=True)

    def fail_bulk_walk(internal, fill_epoch, maxdepth=None):
        raise PermissionError(f"no access to {locked}")

    monkeypatch.setattr(dummy_fs, "_native_walk_tree", fail_bulk_walk)
    original_ls = dummy_fs.ls

    def ls(path, detail=True, refresh=False, **kwargs):
        if dummy_fs._checked_strip_protocol(path) == locked:
            raise PermissionError(f"no access to {locked}")
        return original_ls(path, detail=detail, refresh=refresh, **kwargs)

    monkeypatch.setattr(dummy_fs, "ls", ls)
    expected = [
        (root, ["top"], []),
        (f"{root}/top", ["locked", "readable"], []),
        (readable, [], []),
    ]

    assert list(dummy_fs.walk(root, refresh=True)) == expected
    with pytest.raises(PermissionError, match=f"no access to {locked}"):
        list(dummy_fs.walk(root, on_error="raise", refresh=True))

    handled = []
    assert list(dummy_fs.walk(root, on_error=handled.append, refresh=True)) == expected
    assert [str(error) for error in handled] == [f"no access to {locked}"]


def test_walk_fallback_keeps_hard_depth_limit(tmp_path, monkeypatch):
    import fsspec

    fs = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "walk-hard-depth"),
        walk_max_depth=1,
        skip_instance_cache=True,
    )
    fs.mkdir("/one/two", create_parents=True)
    fs.pipe_file("/one/two/file", b"x")

    def fail_bulk_walk(internal, fill_epoch, maxdepth=None):
        raise PermissionError("injected nested traversal failure")

    monkeypatch.setattr(fs, "_native_walk_tree", fail_bulk_walk)
    try:
        with pytest.raises(OSError) as exc_info:
            list(fs.walk("/", topdown=False))
        assert exc_info.value.errno == errno.EFBIG
    finally:
        fs.close()


def test_walk_matches_fsspec_depth_and_bottomup_order(dummy_fs):
    root = "/walk-contract/dir1"
    dir11 = f"{root}/dir11"
    dir12 = f"{root}/dir12"
    dir111 = f"{dir11}/dir111"
    dummy_fs.mkdir(dir111, create_parents=True)
    dummy_fs.mkdir(dir12, create_parents=True)
    dummy_fs.pipe_file(f"{root}/file11", b"")
    dummy_fs.pipe_file(f"{dir11}/file111", b"")
    dummy_fs.pipe_file(f"{dir12}/file121", b"")
    dummy_fs.pipe_file(f"{dir111}/file1111", b"")

    expected_topdown = [
        (root, ["dir11", "dir12"], ["file11"]),
        (dir11, ["dir111"], ["file111"]),
        (dir111, [], ["file1111"]),
        (dir12, [], ["file121"]),
    ]
    assert list(dummy_fs.walk(root, topdown=True)) == expected_topdown
    assert list(dummy_fs.walk(root, topdown=False)) == [
        (dir111, [], ["file1111"]),
        (dir11, ["dir111"], ["file111"]),
        (dir12, [], ["file121"]),
        (root, ["dir11", "dir12"], ["file11"]),
    ]
    assert list(dummy_fs.walk(root, maxdepth=2)) == [
        (root, ["dir11", "dir12"], ["file11"]),
        (dir11, ["dir111"], ["file111"]),
        (dir12, [], ["file121"]),
    ]
    assert list(dummy_fs.walk(root, maxdepth=1)) == [
        (root, ["dir11", "dir12"], ["file11"]),
    ]

    def prune_dir111():
        for path, dirs, files in dummy_fs.walk(root):
            yield path, dirs.copy(), files
            if "dir111" in dirs:
                dirs.remove("dir111")

    assert list(prune_dir111()) == [
        (root, ["dir11", "dir12"], ["file11"]),
        (dir11, ["dir111"], ["file111"]),
        (dir12, [], ["file121"]),
    ]

    def reverse_dirs(topdown):
        for path, dirs, files in dummy_fs.walk(root, topdown=topdown):
            yield path, dirs.copy(), files
            dirs.reverse()

    assert [path for path, _, _ in reverse_dirs(topdown=True)] == [
        root,
        dir12,
        dir11,
        dir111,
    ]
    assert [path for path, _, _ in reverse_dirs(topdown=False)] == [
        dir111,
        dir11,
        dir12,
        root,
    ]


def test_walk_pruning_defers_child_listing(tmp_path, monkeypatch):
    import fsspec

    dummy_fs = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path),
        use_listings_cache=True,
        skip_instance_cache=True,
    )
    root = "/walk-pruned"
    blocked = f"{root}/blocked"
    dummy_fs.mkdir(blocked, create_parents=True)
    dummy_fs.pipe_file(f"{blocked}/file", b"x")
    original_ls = dummy_fs.ls
    # A complete cached subtree must still defer child reads until after yield.
    original_ls(root, detail=True, refresh=True)
    original_ls(blocked, detail=True, refresh=True)
    assert dummy_fs._cached_listing(root) is not None
    assert dummy_fs._cached_listing(blocked) is not None
    visited = []

    def ls(path, *args, **kwargs):
        visited.append(path)
        if path == blocked:
            raise PermissionError(f"no access to {blocked}")
        return original_ls(path, *args, **kwargs)

    monkeypatch.setattr(dummy_fs, "ls", ls)
    iterator = dummy_fs.walk(root, on_error="raise")
    path, dirs, files = next(iterator)
    assert path == root
    assert dirs == ["blocked"]
    assert files == []
    dirs.clear()
    assert list(iterator) == []
    assert visited == [root]

    iterator = dummy_fs.walk(root, on_error="raise")
    assert next(iterator)[0] == root
    assert visited == [root, root]
    with pytest.raises(PermissionError, match="blocked"):
        next(iterator)
    assert visited == [root, root, blocked]
    dummy_fs.close()


def test_expand_path_preserves_literal_query_and_fragment_chars(dummy_fs):
    root = "/expand-special"
    dummy_fs.mkdir(root)
    names = ["file[1].txt", "file?.txt", "file#.txt", "normal.txt"]
    for name in names:
        dummy_fs.pipe_file(f"{root}/{name}", b"x")

    assert sorted(dummy_fs.expand_path(root, recursive=True)) == sorted(
        [root, *(f"{root}/{name}" for name in names)]
    )
    assert sorted(dummy_fs.expand_path(f"{root}/file*.txt", recursive=True)) == sorted(
        f"{root}/{name}" for name in names[:3]
    )


def test_walk_rejects_depth_beyond_hard_limit_without_silent_truncation(tmp_path):
    import fsspec

    fs = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "walk-hard-depth"),
        walk_max_depth=1,
        skip_instance_cache=True,
    )
    root = "/walk-hard-depth"
    fs.mkdir(f"{root}/one/two", create_parents=True)
    fs.pipe_file(f"{root}/one/two/file", b"x")

    try:
        with pytest.raises(OSError) as exc_info:
            list(fs.walk(root, maxdepth=3))
        assert exc_info.value.errno == errno.EFBIG
    finally:
        fs.close()


@pytest.mark.parametrize("operand", ["/", "/missing/..", ["keep", "/"]])
def test_recursive_rm_rejects_native_root_before_deleting_descendants(
    dummy_fs, operand
):
    dummy_fs.pipe_file("/keep", b"safe")
    with pytest.raises(OSError) as caught:
        dummy_fs.rm(operand, recursive=True)
    assert caught.value.errno == errno.EBUSY
    if isinstance(operand, list):
        assert caught.value.index == 1
    assert dummy_fs.cat_file("/keep") == b"safe"


def test_recursive_rm_can_delete_a_prefixed_presentation_root(tmp_path):
    from nfs4fs import Nfs4FileSystem

    dummy_root = tmp_path / "root"
    prefix = dummy_root / "folder"
    prefix.mkdir(parents=True)
    (prefix / "child").write_bytes(b"remove")
    (dummy_root / "keep").write_bytes(b"preserve")
    with Nfs4FileSystem(
        backend="dummy",
        dummy_root=str(dummy_root),
        root="folder",
        skip_instance_cache=True,
    ) as fs:
        for operand in ("", ["/child", ""]):
            with pytest.raises(OSError) as caught:
                fs.rm(operand, recursive=True)
            assert caught.value.errno == errno.EINVAL
            if isinstance(operand, list):
                assert caught.value.index == 1
            assert (prefix / "child").read_bytes() == b"remove"
        for action in (
            fs.rmdir,
            fs.rm_file,
            lambda p: fs.mv(p, "/other"),
            lambda p: fs.mv("/child", p),
        ):
            with pytest.raises(OSError) as caught:
                action("")
            assert caught.value.errno == errno.EINVAL
        fs.rm("/", recursive=True)
    assert not prefix.exists()
    assert (dummy_root / "keep").read_bytes() == b"preserve"


def test_recursive_rm_respects_maxdepth(dummy_fs):
    root = "/rm-maxdepth"
    dummy_fs.mkdir(f"{root}/child/deep", create_parents=True)
    dummy_fs.pipe(
        {
            f"{root}/root.txt": b"root",
            f"{root}/child/child.txt": b"child",
            f"{root}/child/deep/deep.txt": b"deep",
        }
    )

    dummy_fs.rm(root, recursive=True, maxdepth=1)

    assert not dummy_fs.exists(f"{root}/root.txt")
    assert dummy_fs.exists(f"{root}/child/child.txt")
    assert dummy_fs.exists(f"{root}/child/deep/deep.txt")


def test_recursive_rm_rejects_zero_maxdepth_without_mutation(dummy_fs):
    dummy_fs.pipe_file("/rm-invalid-depth", b"keep")

    with pytest.raises(ValueError, match="maxdepth"):
        dummy_fs.rm("/rm-invalid-depth", recursive=True, maxdepth=0)

    assert dummy_fs.cat_file("/rm-invalid-depth") == b"keep"


def test_recursive_rm_maxdepth_removes_emptied_root(dummy_fs):
    root = "/rm-maxdepth-empty-root"
    dummy_fs.mkdir(root, create_parents=True)
    dummy_fs.pipe_file(f"{root}/root.txt", b"root")

    dummy_fs.rm(root, recursive=True, maxdepth=1)

    assert not dummy_fs.exists(root)


def test_recursive_rm_maxdepth_removes_empty_shallow_child(dummy_fs):
    root = "/rm-maxdepth-empty-child"
    empty_child = f"{root}/empty"
    deep_file = f"{root}/keep/deep/file.txt"
    dummy_fs.mkdir(empty_child, create_parents=True)
    dummy_fs.mkdir(f"{root}/keep/deep", create_parents=True)
    dummy_fs.pipe_file(deep_file, b"keep")

    dummy_fs.rm(root, recursive=True, maxdepth=1)

    assert not dummy_fs.exists(empty_child)
    assert dummy_fs.exists(root)
    assert dummy_fs.cat_file(deep_file) == b"keep"


def test_recursive_rm_maxdepth_rejects_depth_beyond_walk_limit(tmp_path):
    import fsspec

    fs = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "rm-hard-depth"),
        walk_max_depth=1,
        skip_instance_cache=True,
    )
    root = "/rm-hard-depth"
    fs.mkdir(f"{root}/one/two", create_parents=True)
    fs.pipe(
        {
            f"{root}/root.txt": b"root",
            f"{root}/one/one.txt": b"one",
            f"{root}/one/two/two.txt": b"two",
        }
    )

    try:
        with pytest.raises(OSError) as exc_info:
            fs.rm(root, recursive=True, maxdepth=3)
        assert exc_info.value.errno == errno.EFBIG
        assert fs.exists(f"{root}/root.txt")
        assert fs.exists(f"{root}/one/one.txt")
        assert fs.exists(f"{root}/one/two/two.txt")
    finally:
        fs.close()


def test_created_modified_use_subsecond_metadata(dummy_fs, monkeypatch):
    import datetime

    metadata = {
        "created": 1_700_000_000,
        "created_ns": 1_700_000_000_123_456_789,
        "modified": 1_700_000_001,
        "modified_ns": 1_700_000_001_987_654_321,
    }
    monkeypatch.setattr(dummy_fs, "info", lambda path: metadata)

    assert dummy_fs.created("/timestamp") == datetime.datetime(
        2023, 11, 14, 22, 13, 20, 123456, tzinfo=datetime.timezone.utc
    )
    assert dummy_fs.modified("/timestamp") == datetime.datetime(
        2023, 11, 14, 22, 13, 21, 987654, tzinfo=datetime.timezone.utc
    )


@pytest.mark.parametrize(
    "operation", ["write", "truncate", "seek", "tell", "flush", "enter"]
)
@pytest.mark.parametrize("commit", [False, True])
def test_closed_transaction_file_rejects_public_io_but_can_finalize(
    dummy_fs, operation, commit
):
    transaction = dummy_fs.transaction
    transaction.__enter__()
    try:
        file = dummy_fs.open("/closed", "wb")
        file.write(b"retained payload")
        file.close()
        assert file.closed
        call = {
            "write": lambda: file.write(b"unexpected"),
            "truncate": lambda: file.truncate(0),
            "seek": lambda: file.seek(0),
            "tell": file.tell,
            "flush": file.flush,
            "enter": file.__enter__,
        }[operation]
        with pytest.raises(ValueError, match="closed"):
            call()
    finally:
        transaction.complete(commit=commit)
    if commit:
        assert dummy_fs.cat_file("/closed") == b"retained payload"
    else:
        assert not dummy_fs.exists("/closed")
    assert not dummy_fs._client._fds


@pytest.mark.parametrize("action", ["commit", "discard"])
@pytest.mark.parametrize("mode", ["wb", "ab", "xb"])
def test_transaction_skips_manually_finalized_files(
    dummy_fs, monkeypatch, action, mode
):
    if mode != "xb":
        dummy_fs.pipe_file("/manual", b"old")
    original_open = dummy_fs._client.open
    stage_opens = []

    def open_file(path, native_mode, **kwargs):
        if ".nfs4fs-txn-" in path:
            stage_opens.append(path)
        return original_open(path, native_mode, **kwargs)

    monkeypatch.setattr(dummy_fs._client, "open", open_file)
    with dummy_fs.transaction:
        with dummy_fs.open("/manual", mode) as file:
            file.write(b"new")
        getattr(file, action)()
        getattr(file, action)()  # Public finalization is idempotent.
        assert file.closed
        with dummy_fs.open("/healthy", "wb") as sibling:
            sibling.write(b"healthy")

    assert dummy_fs.cat_file("/healthy") == b"healthy"
    if action == "commit":
        assert dummy_fs.cat_file("/manual") == (b"oldnew" if mode == "ab" else b"new")
    elif mode == "xb":
        assert not dummy_fs.exists("/manual")
    else:
        assert dummy_fs.cat_file("/manual") == b"old"
    assert len(stage_opens) == (2 if action == "commit" else 1)
    assert len(set(stage_opens)) == len(stage_opens)
    assert not any(".nfs4fs-txn-" in path for path in dummy_fs.ls("/", detail=False))
    assert not dummy_fs._client._fds
    assert not dummy_fs._intrans
    assert dummy_fs._transaction is None


@pytest.mark.parametrize("cache", ["none", "readahead"])
@pytest.mark.parametrize(
    "method,args", [("readline", ()), ("readuntil", (b"!",)), ("readlines", (3,))]
)
def test_failed_line_read_retains_cursor(dummy_fs, monkeypatch, cache, method, args):
    dummy_fs.pipe_file("/line", b"?abcdefghijk!\n")
    with dummy_fs.open("/line", "rb", block_size=2, cache_type=cache) as file:
        file.seek(1)
        read = file.read
        failure = PermissionError(errno.EACCES, "read failed")

        def fail_after_first_block(size):
            if file.tell() > 1:
                raise failure
            return read(size)

        with monkeypatch.context() as patch:
            patch.setattr(file, "read", fail_after_first_block)
            with pytest.raises(PermissionError) as caught:
                getattr(file, method)(*args)
        assert caught.value is failure
        assert file.tell() == 1
        assert file.read(2) == b"ab"


@pytest.mark.parametrize("cache", ["none", "readahead"])
@pytest.mark.parametrize(
    "method,args", [("readline", ()), ("readlines", ()), ("readlines", (2,))]
)
def test_first_line_block_interruption_rewinds(
    dummy_fs, monkeypatch, cache, method, args
):
    dummy_fs.pipe_file("/line", b"abcdefgh\n")
    with dummy_fs.open("/line", "rb", block_size=2, cache_type=cache) as file:
        read = file.read

        def interrupt(*args):
            read(*args)
            raise KeyboardInterrupt

        with monkeypatch.context() as patch:
            patch.setattr(file, "read", interrupt)
            with pytest.raises(KeyboardInterrupt):
                getattr(file, method)(*args)
        assert file.tell() == 0
        assert file.read(2) == b"ab"


def test_raw_read_close_after_partial_progress(dummy_fs, monkeypatch):
    dummy_fs.pipe_file("/data", b"abcd")
    with dummy_fs.open("/data", "rb", cache_type="none") as reader:
        pread = dummy_fs._client.pread

        def close_after_partial(fd, length, offset):
            data = pread(fd, 2, offset)
            dummy_fs.close()
            return data

        monkeypatch.setattr(dummy_fs._client, "pread", close_after_partial)
        with pytest.raises(ValueError) as caught:
            reader.read(4)
        assert caught.value.read_prefix == b"ab"
        assert caught.value.read_offset == 0
        assert reader.tell() == 0


@pytest.mark.parametrize(
    "mode,compression", [("wt", None), ("wt", "gzip"), ("wb", "gzip")]
)
def test_transaction_finishes_open_scalar_wrapper(fs, mode, compression):
    with fs.transaction:
        writer = fs.open("/wrapped", mode, compression=compression)
        writer.write("payload" if mode == "wt" else b"payload")
        assert not fs.exists("/wrapped")
    assert writer.closed
    data = fs.cat_file("/wrapped")
    assert (gzip.decompress(data) if compression else data) == b"payload"


def test_transaction_rejects_caught_codec_close_failure(fs, monkeypatch):
    fs.pipe_file("/wrapped", b"original")

    def fail():
        close()
        raise OSError(errno.EIO, "codec finalization failed")

    with pytest.raises(OSError, match="codec finalization failed"):
        with fs.transaction:
            writer = fs.open("/wrapped", "wb", compression="gzip")
            writer.write(b"payload")
            close = writer._stream.close
            with monkeypatch.context() as patch:
                patch.setattr(writer._stream, "close", fail)
                with pytest.raises(OSError, match="codec finalization failed"):
                    writer.close()
    assert fs.cat_file("/wrapped") == b"original"


def test_transaction_finishes_detached_codec(fs):
    with fs.transaction:
        writer = fs.open("/wrapped", "wt", compression="gzip")
        writer.write("one")
        binary = writer.detach()
        binary.write(b"two")
    assert binary.closed
    assert gzip.decompress(fs.cat_file("/wrapped")) == b"onetwo"


@pytest.mark.parametrize("mode", ["wb", "wt"])
@pytest.mark.parametrize("retain", [True, False])
def test_transaction_rollback_closes_codec(dummy_fs, mode, retain):
    with pytest.raises(RuntimeError, match="abort"):
        with dummy_fs.transaction:
            writer = dummy_fs.open("/wrapped", mode, compression="gzip")
            data = "text" if mode == "wt" else b"bytes"
            writer.write(data)
            if not retain:
                del writer
            raise RuntimeError("abort")
    if retain:
        assert writer.closed
        with pytest.raises(ValueError):
            writer.write(data)
    assert not dummy_fs.exists("/wrapped")


@pytest.mark.parametrize("failure", ["text_flush", "codec_write", "codec_flush"])
def test_transaction_rejects_caught_wrapper_error(dummy_fs, monkeypatch, failure):
    fs = dummy_fs
    fs.pipe_file("/wrapped", b"original")

    def fail(*args):
        raise OSError(errno.EIO, "wrapper failed")

    with pytest.raises(OSError, match="wrapper failed"):
        with fs.transaction:
            writer = fs.open("/wrapped", "wt", compression="gzip")
            writer.write("payload")
            with monkeypatch.context() as patch:
                if failure == "text_flush":
                    patch.setattr(writer, "flush", fail)
                else:
                    patch.setattr(writer.buffer._stream, failure.split("_")[1], fail)
                with pytest.raises(OSError, match="wrapper failed"):
                    if failure == "text_flush":
                        writer.close()
                    else:
                        writer.flush()
    assert fs.cat_file("/wrapped") == b"original"


@pytest.mark.parametrize("compression", [None, "gzip"])
@pytest.mark.parametrize(
    "errors,expected",
    [("strict", UnicodeEncodeError), ("unknown-handler", LookupError)],
)
def test_transaction_rejects_caught_encoding_failure(
    dummy_fs, compression, errors, expected
):
    fs = dummy_fs
    fs.pipe_file("/wrapped", b"original")
    with pytest.raises(expected):
        with fs.transaction:
            writer = fs.open(
                "/wrapped",
                "wt",
                encoding="ascii",
                errors=errors,
                compression=compression,
            )
            writer.write("prefix")
            with pytest.raises(expected):
                writer.write("é")
    assert fs.cat_file("/wrapped") == b"original"


@pytest.mark.parametrize("compression", [None, "gzip"])
def test_transaction_rejects_premature_buffer_close(dummy_fs, compression):
    fs = dummy_fs
    fs.pipe_file("/wrapped", b"original")
    with pytest.raises(ValueError, match="before text"):
        with fs.transaction:
            writer = fs.open("/wrapped", "wt", compression=compression)
            writer.write("pending")
            writer.buffer.close()
    assert fs.cat_file("/wrapped") == b"original"


@pytest.mark.parametrize("compression", [None, "gzip"])
def test_rejected_write_after_text_close_keeps_staged_data(dummy_fs, compression):
    with dummy_fs.transaction:
        with dummy_fs.open("/wrapped", "wt", compression=compression) as writer:
            writer.write("complete")
        with pytest.raises(ValueError):
            writer.write("late")
    data = dummy_fs.cat_file("/wrapped")
    assert (gzip.decompress(data) if compression else data) == b"complete"


@pytest.mark.parametrize("compression", ["gzip", "bz2", "xz"])
def test_transaction_codec_rejected_input_allows_retry(dummy_fs, compression):
    with dummy_fs.transaction:
        with dummy_fs.open("/wrapped", "wb", compression=compression) as writer:
            with pytest.raises(TypeError):
                writer.write("not bytes")
            writer.write(b"valid")
    with dummy_fs.open("/wrapped", "rb", compression=compression) as reader:
        assert reader.read() == b"valid"


@pytest.mark.parametrize("caught", [True, False])
def test_transaction_cleanup_preserves_encoder_cause(dummy_fs, monkeypatch, caught):
    cause = OSError(errno.EIO, "underlying failure")

    def fail(data):
        raise RuntimeError("encoder failed") from cause

    with pytest.raises(RuntimeError, match="encoder failed") as error:
        with dummy_fs.transaction:
            writer = dummy_fs.open("/wrapped", "wb", compression="gzip")
            monkeypatch.setattr(writer._stream, "write", fail)
            try:
                writer.write(b"payload")
            except RuntimeError:
                if not caught:
                    raise
    assert error.value.__cause__ is cause
    assert not dummy_fs.exists("/wrapped")


@pytest.mark.parametrize("mode", ["ab", "at"])
@pytest.mark.parametrize("route", ["direct", "transaction", "group"])
def test_zip_append_rejected_before_mutation(dummy_fs, mode, route):
    from contextlib import nullcontext

    fs = dummy_fs
    with fs.open("/data.zip", "wb", compression="zip") as writer:
        writer.write(b"original")
    original = fs.cat_file("/data.zip")
    fs.pipe_file("/other", b"keep")
    with fs.transaction if route == "transaction" else nullcontext():
        with pytest.raises(NotImplementedError, match="ZIP append"):
            if route == "group":
                fs.open_many(
                    [
                        OpenFile(fs, "/other", "wb"),
                        OpenFile(fs, "/data.zip", mode, compression="zip"),
                    ]
                )
            else:
                with fs.open("/data.zip", mode, compression="infer") as writer:
                    writer.write(b"new" if mode == "ab" else "new")
    assert fs.cat_file("/other") == b"keep"
    assert fs.cat_file("/data.zip") == original
    with fs.open("/data.zip", "rb", compression="zip") as reader:
        assert reader.read() == b"original"


def test_transaction_closes_zip_archive_after_encoding_error(dummy_fs, monkeypatch):
    import zipfile

    archives = []
    initialize = zipfile.ZipFile.__init__

    def track(archive, *args, **kwargs):
        initialize(archive, *args, **kwargs)
        archives.append(archive)

    monkeypatch.setattr(zipfile.ZipFile, "__init__", track)
    with pytest.raises(UnicodeEncodeError):
        with dummy_fs.transaction:
            writer = dummy_fs.open(
                "/out.zip", "wt", compression="zip", encoding="ascii"
            )
            writer.write("prefix")
            writer.write("é")
    assert writer.closed
    assert len(archives) == 1
    assert archives[0].fp is None
    assert not dummy_fs.exists("/out.zip")


@pytest.mark.parametrize("topdown", [True, False])
def test_single_file_walk_and_du(dummy_fs, topdown):
    dummy_fs.pipe_file("/single", b"abc")
    [(path, dirs, files)] = dummy_fs.walk("/single", detail=True, topdown=topdown)
    assert path == "/single"
    assert dirs == {}
    assert files[""]["size"] == 3
    assert dummy_fs.du("/single", withdirs=True, topdown=topdown) == 3
    assert list(dummy_fs.walk("/single", topdown=topdown)) == [("/single", [], [""])]
