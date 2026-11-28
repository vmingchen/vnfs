"""Reproductions for behavior divergences found when comparing the nfs4
filesystem with LocalFileSystem / the fsspec contract.

Each test runs against the dummy and NFS backends (when reachable). They are
written to fail on the pre-fix behavior and pass after the fixes.
"""

import datetime
import errno
import io
import shutil
import time

import pytest


@pytest.fixture(params=["dummy", "nfs"])
def fs(request):
    return request.getfixturevalue(f"{request.param}_fs")


def _require_capability(fs, name):
    from nfs4fs import _native

    if not fs._client.capabilities() & getattr(_native, name):
        pytest.skip(f"backend does not advertise {name}")


def test_checksum_changes_when_contents_change(fs):
    # The contract: if the checksum is the same, the contents are the same.
    fs.pipe_file("nfs4:///f.txt", b"v1")
    before = fs.checksum("nfs4:///f.txt")
    before_ukey = fs.ukey("nfs4:///f.txt")
    # Same-size, immediate replacement catches second-resolution metadata.
    fs.pipe_file("nfs4:///f.txt", b"v2")
    after = fs.checksum("nfs4:///f.txt")
    after_ukey = fs.ukey("nfs4:///f.txt")
    assert isinstance(before, int)
    assert before != after
    assert before_ukey != after_ukey


def test_absolute_symlink_targets_resolve_inside_root(fs):
    _require_capability(fs, "CAP_SYMLINKS")
    # The adapter prefixes absolute targets with its configured root. This
    # mapping does not confine relative symlinks to that prefix.
    fs.pipe_file("nfs4:///target.txt", b"t")
    fs.symlink("nfs4:///target.txt", "nfs4:///proto-link.txt")
    assert fs.cat_file("nfs4:///proto-link.txt") == b"t"
    fs.symlink("/target.txt", "nfs4:///abs-link.txt")
    assert fs.cat_file("nfs4:///abs-link.txt") == b"t"
    assert fs.info("nfs4:///abs-link.txt")["type"] == "file"


def test_relative_symlink_target_unchanged(fs):
    _require_capability(fs, "CAP_SYMLINKS")
    fs.pipe_file("nfs4:///target.txt", b"t")
    fs.symlink("target.txt", "nfs4:///rel-link.txt")
    assert fs.readlink("nfs4:///rel-link.txt") == "target.txt"
    assert fs.cat_file("nfs4:///rel-link.txt") == b"t"


def test_rm_non_recursive_does_not_remove_directories(fs):
    fs.mkdir("nfs4:///d", create_parents=True)
    with pytest.raises(ValueError, match="recursive=True"):
        fs.rm("nfs4:///d")
    assert fs.isdir("nfs4:///d")
    # Files are still removable without recursion.
    fs.pipe_file("nfs4:///d/f.txt", b"x")
    fs.rm("nfs4:///d/f.txt")
    assert not fs.exists("nfs4:///d/f.txt")


def test_rm_non_recursive_removes_symlink_to_directory(fs):
    _require_capability(fs, "CAP_SYMLINKS")
    # os.remove() removes the link itself; lstat-based guarding must not
    # refuse it.
    fs.mkdir("nfs4:///real", create_parents=True)
    fs.symlink("real", "nfs4:///lnk")
    fs.rm("nfs4:///lnk")
    assert not fs.exists("nfs4:///lnk")
    assert fs.isdir("nfs4:///real")


def test_write_str_raises_type_error(fs):
    with fs.open("nfs4:///f.txt", "wb") as fh:
        with pytest.raises(TypeError):
            fh.write("text")
    assert fs.cat_file("nfs4:///f.txt") == b""


def test_truncate_requires_writable_handle(fs):
    fs.pipe_file("nfs4:///f.txt", b"0123456789")
    with fs.open("nfs4:///f.txt", "rb") as fh:
        with pytest.raises(io.UnsupportedOperation):
            fh.truncate(3)
    assert fs.size("nfs4:///f.txt") == 10


def test_open_files_read_mode_closes_descriptors(fs):
    from fsspec.core import OpenFile, OpenFiles

    fs.mkdir("nfs4:///d", create_parents=True)
    fs.pipe_file("nfs4:///d/a.txt", b"a")
    fs.pipe_file("nfs4:///d/b.txt", b"b")
    open_files = OpenFiles(
        [
            OpenFile(fs, "nfs4:///d/a.txt", "rb"),
            OpenFile(fs, "nfs4:///d/b.txt", "rb"),
        ],
        mode="rb",
        fs=fs,
    )
    files = open_files.__enter__()
    assert all(f._fd is not None for f in files)
    assert [f.read() for f in files] == [b"a", b"b"]
    open_files.__exit__(None, None, None)
    assert all(f.closed for f in files)
    assert all(f._fd is None for f in files)


def test_ukey_changes_on_rename_like_local(fs):
    fs.pipe_file("nfs4:///a.txt", b"x")
    before = fs.ukey("nfs4:///a.txt")
    fs.mv("nfs4:///a.txt", "nfs4:///b.txt")
    after = fs.ukey("nfs4:///b.txt")
    assert before != after


def test_cat_file_and_ranges_negative_bounds(fs):
    # fsspec's cat_file/cat_ranges contract: negative start/end are offsets
    # backwards from the end, like Python slices.
    fs.pipe_file("nfs4:///f.txt", b"0123456789")
    assert fs.cat_file("nfs4:///f.txt", start=-3) == b"789"
    assert fs.cat_file("nfs4:///f.txt", end=-1) == b"012345678"
    assert fs.cat_file("nfs4:///f.txt", start=-4, end=-1) == b"678"
    ranges = fs.cat_ranges(["nfs4:///f.txt", "nfs4:///f.txt"], [-3, 0], [-1, 4])
    assert ranges == [b"78", b"0123"]
    with pytest.raises(ValueError, match="non-negative"):
        fs.cat_file("nfs4:///f.txt", end=-20)
    with pytest.raises(ValueError, match="non-negative"):
        fs.cat_file("nfs4:///f.txt", start=8, end=3)


def test_cat_glob_single_match_returns_dict(fs):
    # A glob that expands to a single file is still an expansion: base cat
    # returns {path: data}, not raw bytes.
    fs.pipe_file("nfs4:///only.txt", b"x")
    out = fs.cat("nfs4:///only.*")
    assert isinstance(out, dict)
    assert out == {"/only.txt": b"x"}


def test_mv_file_into_existing_directory(fs):
    # Like LocalFileSystem (shutil.move) and base mv (copy+rm), moving a file
    # onto an existing directory moves it inside.
    fs.mkdir("nfs4:///dest", create_parents=True)
    fs.pipe_file("nfs4:///src.txt", b"x")
    fs.mv("nfs4:///src.txt", "nfs4:///dest")
    assert not fs.exists("nfs4:///src.txt")
    assert fs.cat_file("nfs4:///dest/src.txt") == b"x"


def test_transaction_commits_on_exit(fs):
    # fsspec transaction contract (see test_local.py test_commit_discard):
    # writes are deferred until the transaction exits; on normal exit they
    # are committed.
    with fs.transaction:
        with fs.open("nfs4:///tx.txt", "wb") as fh:
            fh.write(b"tx")
        assert not fs.exists("nfs4:///tx.txt")
    assert fs._transaction is None
    assert fs.cat_file("nfs4:///tx.txt") == b"tx"
    assert not any(".nfs4fs-txn-" in path for path in fs.find("nfs4:///"))


def test_transaction_discards_on_error(fs):
    with pytest.raises(RuntimeError):
        with fs.transaction:
            with fs.open("nfs4:///tx2.txt", "wb") as fh:
                fh.write(b"tx2")
            raise RuntimeError("boom")
    assert fs._transaction is None
    assert not fs.exists("nfs4:///tx2.txt")
    assert not any(".nfs4fs-txn-" in path for path in fs.find("nfs4:///"))


def test_append_position_tracks_real_eof(fs):
    fs.pipe_file("nfs4:///append.txt", b"0123456789")
    with fs.open("nfs4:///append.txt", "a+b") as fh:
        assert fh.tell() == 10
        assert fh.write(b"!") == 1
        assert fh.tell() == 11
        fh.seek(0)
        assert fh.read() == b"0123456789!"


def test_created_modified_are_utc_aware(fs):
    # LocalFileSystem returns tz-aware UTC datetimes.
    fs.pipe_file("nfs4:///f.txt", b"x")
    created = fs.created("nfs4:///f.txt")
    modified = fs.modified("nfs4:///f.txt")
    # Never fabricate an unavailable creation time, but require every
    # timestamp that is exposed to be UTC-aware.
    if created is not None:
        assert created.tzinfo is not None
        assert created.utcoffset() == datetime.timedelta(0)
    assert modified is not None
    assert modified.tzinfo is not None and modified.utcoffset() == datetime.timedelta(0)


def test_large_file_bulk_operations(fs):
    # Files larger than the server's per-op READ/WRITE limit (~1 MiB) must
    # round-trip through every bulk path (pipe/cat/cp/write), not just the
    # chunked Nfs4File.read().
    big = b"x" * (2 * 1024 * 1024 + 123)
    fs.pipe_file("nfs4:///big.bin", big)
    assert fs.cat_file("nfs4:///big.bin") == big
    assert fs.cat_file("nfs4:///big.bin", start=len(big) - 3) == b"xxx"
    assert fs.cat_file("nfs4:///big.bin", end=10) == big[:10]
    fs.cp("nfs4:///big.bin", "nfs4:///copy.bin")
    assert fs.cat_file("nfs4:///copy.bin") == big
    with fs.open("nfs4:///wb.bin", "wb") as fh:
        fh.write(big)
    assert fs.cat_file("nfs4:///wb.bin") == big
    with fs.open("nfs4:///big.bin", "rb") as fh:
        assert fh.read() == big
    ranges = fs.cat_ranges(["nfs4:///big.bin"], [1024 * 1024 - 10], [1024 * 1024 + 10])
    assert ranges[0] == big[1024 * 1024 - 10 : 1024 * 1024 + 10]
    assert fs.du("nfs4:///big.bin") == len(big)


def test_mkdir_existing_with_parents_raises_like_local(fs):
    fs.mkdir("nfs4:///existing", create_parents=True)
    with pytest.raises(FileExistsError):
        fs.mkdir("nfs4:///existing", create_parents=True)


def test_touch_without_truncate_updates_timestamp_and_preserves_data(fs):
    path = "nfs4:///touch.txt"
    fs.pipe_file(path, b"preserve me")
    before = fs.ukey(path)
    # Ensure even filesystems with relatively coarse timestamp storage receive
    # a distinguishable value. NFS change attributes need no delay, but the
    # dummy backend derives ukey from timestamps.
    time.sleep(0.02)
    fs.touch(path, truncate=False)
    assert fs.cat_file(path) == b"preserve me"
    assert fs.ukey(path) != before


@pytest.mark.parametrize("cache_type", ["none", "readahead", "blockcache"])
def test_direct_read_open_validates_path_like_local(fs, cache_type):
    with pytest.raises(FileNotFoundError):
        fs.open("nfs4:///missing", "rb", cache_type=cache_type)

    fs.mkdir("nfs4:///directory", create_parents=True)
    with pytest.raises(IsADirectoryError):
        fs.open("nfs4:///directory", "rb", cache_type=cache_type)

    with pytest.raises(FileNotFoundError):
        fs.open("nfs4:///missing-update", "r+b")


@pytest.mark.parametrize("cache_type", ["none", "readahead", "blockcache"])
def test_negative_absolute_seek_raises_oserror_like_local(fs, cache_type):
    fs.pipe_file("nfs4:///seek.bin", b"data")
    with fs.open("nfs4:///seek.bin", "rb", cache_type=cache_type) as handle:
        with pytest.raises(OSError):
            handle.seek(-1)


def test_minus_one_effective_range_length_matches_local(fs):
    fs.pipe_file("nfs4:///empty", b"")
    fs.pipe_file("nfs4:///range", b"0123456789")

    assert fs.cat_file("nfs4:///empty", end=-1) == b""
    assert fs.cat_file("nfs4:///range", start=8, end=7) == b"89"
    assert fs.cat_ranges(["nfs4:///empty", "nfs4:///range"], [0, 8], [-1, 7]) == [
        b"",
        b"89",
    ]

    with pytest.raises(FileNotFoundError):
        fs.cat_file("nfs4:///missing-range", start=1, end=0)
    missing = fs.cat_ranges(["nfs4:///missing-range"], [1], [0])
    assert len(missing) == 1 and isinstance(missing[0], FileNotFoundError)


@pytest.mark.parametrize("cache_type", ["readahead", "none"])
@pytest.mark.parametrize("read_before_replace", [False, True])
def test_open_reader_stays_on_original_file_after_path_replacement(
    fs, cache_type, read_before_replace
):
    fs.pipe_file("nfs4:///open-identity", b"original")
    with fs.open("nfs4:///open-identity", "rb", cache_type=cache_type) as reader:
        if read_before_replace:
            assert reader.read() == b"original"
            reader.seek(0)
        fs.mv("nfs4:///open-identity", "nfs4:///renamed-identity")
        fs.pipe_file("nfs4:///open-identity", b"replacement")
        assert reader.read() == b"original"


@pytest.mark.parametrize("alias_kind", ["hardlink", "symlink"])
def test_copy_rejects_different_paths_to_same_file(fs, alias_kind):
    _require_capability(
        fs, "CAP_HARDLINKS" if alias_kind == "hardlink" else "CAP_SYMLINKS"
    )
    fs.pipe_file("nfs4:///copy-source", b"source contents")
    if alias_kind == "hardlink":
        fs.hardlink("nfs4:///copy-source", "nfs4:///copy-alias")
    else:
        fs.symlink("copy-source", "nfs4:///copy-alias")
    with pytest.raises(shutil.SameFileError):
        fs.cp_file("nfs4:///copy-source", "nfs4:///copy-alias")
    assert fs.cat_file("nfs4:///copy-source") == b"source contents"


def test_vector_move_retains_later_success_and_invalidates_all_affected_cache(fs):
    """A strict native exception does not imply an untouched suffix."""
    fs.pipe(
        {
            "/rename-first": b"first",
            "/rename-last": b"last",
            "/rename-target-first": b"old",
        }
    )
    # Populate metadata caches before the vector changes the namespace.
    for path in ["/rename-first", "/rename-last", "/rename-target-first"]:
        fs.info(path)
    with pytest.raises(FileNotFoundError):
        fs.mv(
            ["/rename-first", "/rename-missing", "/rename-last"],
            ["/rename-target-first", "/rename-target-missing", "/rename-target-last"],
        )
    assert fs.cat_file("/rename-target-first") == b"first"
    assert fs.cat_file("/rename-target-last") == b"last"
    assert not fs.exists("/rename-first")
    assert not fs.exists("/rename-last")
    assert not fs.exists("/rename-target-missing")


def test_rm_vector_keeps_nonprefix_successes_and_invalidates_all_cached_paths(fs):
    first = "nfs4:///remove-vector-first"
    missing = "nfs4:///remove-vector-missing"
    last = "nfs4:///remove-vector-last"
    fs.pipe({first: b"first", last: b"last"})
    listed = fs.ls("nfs4:///", detail=False)
    assert any(name.endswith("remove-vector-first") for name in listed)
    assert any(name.endswith("remove-vector-last") for name in listed)
    assert fs.info(last)["size"] == 4
    with pytest.raises(FileNotFoundError) as caught:
        fs.rm([first, missing, last])
    assert str(caught.value.filename).endswith("remove-vector-missing")
    assert not fs.exists(first)
    assert not fs.exists(last)
    listed = fs.ls("nfs4:///", detail=False)
    assert not any(
        name.endswith(("remove-vector-first", "remove-vector-last")) for name in listed
    )


def test_recursive_rm_batches_only_independent_directory_levels(fs, monkeypatch):
    for branch in ["left", "right"]:
        fs.mkdir(f"/remove-levels/{branch}/nested", create_parents=True)
        fs.pipe_file(f"/remove-levels/{branch}/nested/file", b"payload")

    original = fs._remove_checked
    calls = []

    def remove_reversed(paths, *, directories):
        paths = list(paths)
        calls.append(paths)
        # A vector's submission order cannot establish parent/child dependencies.
        return original(list(reversed(paths)), directories=directories)

    monkeypatch.setattr(fs, "_remove_checked", remove_reversed)
    fs.rm("/remove-levels", recursive=True)
    assert not fs.exists("/remove-levels")
    assert [len(paths) for paths in calls] == [2, 2, 2, 1]
    for paths in calls:
        assert len({path.count("/") for path in paths}) == 1


@pytest.mark.parametrize("reverse", [False, True])
def test_recursive_rm_deduplicates_overlapping_roots_through_symlink(fs, reverse):
    _require_capability(fs, "CAP_SYMLINKS")
    fs.makedirs("/real/sub")
    fs.pipe_file("/real/sub/data", b"content")
    fs.symlink("real", "/alias")
    paths = ["/real", "/alias/sub"]
    if reverse:
        paths.reverse()

    fs.rm(paths, recursive=True)

    assert not fs.exists("/real")
    assert fs.readlink("/alias") == "real"


@pytest.mark.parametrize("maxdepth", [None, 1])
def test_recursive_rm_retains_access_after_selected_alias_is_removed(fs, maxdepth):
    _require_capability(fs, "CAP_SYMLINKS")
    fs.makedirs("/real/sub")
    fs.pipe_file("/real/sub/data", b"content")
    fs.symlink("real", "/hop")
    fs.symlink("hop", "/alias")

    fs.rm(["/hop", "/alias/sub"], recursive=True, maxdepth=maxdepth)

    assert fs.isdir("/real")
    assert not fs.exists("/real/sub")
    with pytest.raises(FileNotFoundError):
        fs.readlink("/hop")


def test_recursive_rm_keeps_hardlink_names_distinct(fs):
    _require_capability(fs, "CAP_SYMLINKS")
    _require_capability(fs, "CAP_HARDLINKS")
    fs.makedirs("/real")
    fs.pipe_file("/real/a", b"content")
    fs.hardlink("/real/a", "/real/b")
    fs.symlink("real", "/alias")

    fs.rm(["/real/a", "/alias/a", "/real/b"], recursive=True)

    assert fs.ls("/real", detail=False) == []


@pytest.mark.parametrize("roots", [("/Tree", "/tree"), ("/tree", "/Tree/SUB")])
@pytest.mark.parametrize("maxdepth", [None, 2])
def test_recursive_rm_deduplicates_case_equivalent_entries(
    dummy_fs, monkeypatch, roots, maxdepth
):
    fs = dummy_fs
    fs.makedirs("/Tree/Sub")
    fs.pipe_file("/Tree/Sub/Name", b"content")
    fs.hardlink("/Tree/Sub/Name", "/Tree/Sub/other")
    spellings = {"tree": "Tree", "sub": "Sub", "name": "Name"}

    def physical(path):
        return "/".join(spellings.get(part.lower(), part) for part in path.split("/"))

    lstat_many = fs._client.lstat_many
    walk = fs._client.walk
    remove = fs._remove_checked
    removed = []

    def walk_with_requested_spelling(path, **kwargs):
        resolved = physical(path)
        return [
            (
                path + parent[len(resolved) :],
                [
                    dict(entry, name=path + entry["name"][len(resolved) :])
                    for entry in entries
                ],
            )
            for parent, entries in walk(resolved, **kwargs)
        ]

    def remove_casefolded(paths, *, directories):
        paths = list(map(physical, paths))
        removed.extend(paths)
        return remove(paths, directories=directories)

    monkeypatch.setattr(
        fs._client, "lstat_many", lambda paths: lstat_many(list(map(physical, paths)))
    )
    monkeypatch.setattr(fs._client, "walk", walk_with_requested_spelling)
    monkeypatch.setattr(fs._client, "_directory_ignores_case", lambda path: True)
    monkeypatch.setattr(fs, "_remove_checked", remove_casefolded)

    fs.rm(list(roots), recursive=True, maxdepth=maxdepth)

    assert removed == ["/Tree/Sub/Name", "/Tree/Sub/other", "/Tree/Sub", "/Tree"]
    assert not fs.exists("/Tree")


def test_canonical_recursive_rm_errors_retain_original_selection(fs, monkeypatch):
    _require_capability(fs, "CAP_SYMLINKS")
    fs.makedirs("/real/sub")
    fs.pipe_file("/real/sub/data", b"content")
    fs.pipe_file("/independent", b"content")
    fs.symlink("real", "/alias")
    failure = PermissionError(errno.EACCES, "injected REMOVE denial")

    def remove(paths, *, directories):
        assert not directories
        failure.filename = fs._native_path("/real/sub/data")
        failure.index = paths.index(failure.filename)
        raise failure

    monkeypatch.setattr(fs, "_remove_checked", remove)
    with pytest.raises(PermissionError) as caught:
        fs.rm(["/independent", "/alias/sub"], recursive=True)
    assert caught.value is failure
    assert caught.value.index == 1
    assert caught.value.filename == "/alias/sub/data"


def test_recursive_rm_plans_against_resolved_tree_after_parent_retarget(
    dummy_fs, monkeypatch
):
    fs = dummy_fs
    for name in ("old", "new"):
        fs.makedirs(f"/{name}/sub")
        fs.pipe_file(f"/{name}/sub/common", name.encode())
    fs.pipe_file("/old/sub/old-only", b"old")
    fs.pipe_file("/anchor", b"anchor")
    fs.symlink("old", "/alias")
    walk = fs._client.walk

    def change_parent(path, **kwargs):
        fs.rm_file("/alias")
        fs.symlink("new", "/alias")
        return walk(path, **kwargs)

    monkeypatch.setattr(fs._client, "walk", change_parent)
    fs.rm(["/anchor", "/alias/sub"], recursive=True)
    assert not fs.exists("/old/sub")
    assert fs.cat_file("/new/sub/common") == b"new"
    assert fs.readlink("/alias") == "new"


@pytest.mark.parametrize("during_emptiness_check", [False, True])
def test_canonical_recursive_walk_error_retains_original_selection(
    dummy_fs, monkeypatch, during_emptiness_check
):
    fs = dummy_fs
    fs.makedirs("/real/sub")
    fs.pipe_file("/anchor", b"keep on failed planning")
    fs.symlink("real", "/alias")
    walk = fs._client.walk
    attempts = 0
    failure = PermissionError(errno.EACCES, "injected walk denial", "/real/sub")

    def fail_walk(path, **kwargs):
        nonlocal attempts
        assert path == "/real/sub"
        attempts += 1
        if attempts > during_emptiness_check:
            raise failure
        return walk(path, **kwargs)

    monkeypatch.setattr(fs._client, "walk", fail_walk)
    with pytest.raises(PermissionError) as caught:
        fs.rm(["/anchor", "/alias/sub"], recursive=True, maxdepth=1)
    assert caught.value is failure
    assert caught.value.index == 1
    assert caught.value.filename == "/alias/sub"
    assert fs.isdir("/real/sub")
    assert fs.exists("/anchor") is not during_emptiness_check
