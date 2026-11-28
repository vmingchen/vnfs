"""Every public copy route must classify special sources before reading."""

import subprocess
import sys
import textwrap

import pytest


@pytest.mark.parametrize("on_error", ["ignore", "raise"])
@pytest.mark.parametrize("symlinks", [False, True])
@pytest.mark.parametrize("indirect", [False, True])
@pytest.mark.parametrize("route", ["paired", "recursive"])
def test_special_copy_completes_without_a_fifo_peer(
    tmp_path, on_error, symlinks, indirect, route
):
    script = textwrap.dedent("""
        import os
        import sys
        from pathlib import Path

        import fsspec
        import nfs4fs
        from fsspec.callbacks import Callback

        remote = Path(sys.argv[1]) / "remote"
        source = remote / "source"
        source.mkdir(parents=True)
        (source / "alpha").write_bytes(b"payload")
        on_error, symlinks, indirect, route = sys.argv[2:]
        symlinks, indirect = symlinks == "True", indirect == "True"
        if indirect:
            os.mkfifo(remote / "fifo-target", 0o600)
            os.symlink("../fifo-target", source / "special")
        else:
            os.mkfifo(source / "special", 0o600)
        if route == "paired":
            (remote / "out").mkdir()
        with fsspec.filesystem(
            "nfs4", backend="dummy", dummy_root=str(remote),
            skip_instance_cache=True,
        ) as fs:
            copies = []
            original = fs._client.copy_many
            def record(pairs):
                copies.append(list(pairs))
                return original(pairs)
            fs._client.copy_many = record
            callback = Callback()
            def copy():
                if route == "paired":
                    fs.copy(
                        ["/source/special", "/source/alpha"],
                        ["/out/special", "/out/alpha"],
                        on_error=on_error, symlinks=symlinks, callback=callback,
                    )
                else:
                    fs.copy(
                        "/source", "/out", recursive=True,
                        on_error=on_error, symlinks=symlinks, callback=callback,
                    )
            rejected = not (indirect and symlinks)
            if rejected and on_error == "raise":
                try:
                    copy()
                except FileNotFoundError:
                    pass
                else:
                    raise AssertionError("special source was not rejected")
            else:
                copy()
            assert fs.cat_file("/out/alpha") == b"payload"
            if rejected:
                assert not (remote / "out/special").exists()
            else:
                assert (remote / "out/special").is_symlink()
                assert os.readlink(remote / "out/special") == "../fifo-target"
            assert copies == [[("/source/alpha", "/out/alpha")]], copies
            assert callback.size == callback.value == 2
            assert not fs._client._fds
        """)
    result = subprocess.run(
        [
            sys.executable,
            "-c",
            script,
            str(tmp_path),
            on_error,
            str(symlinks),
            str(indirect),
            route,
        ],
        capture_output=True,
        text=True,
        timeout=5,
    )
    assert result.returncode == 0, result.stdout + result.stderr


@pytest.mark.parametrize("backend", ["dummy", "smb"])
def test_regular_paired_copies_keep_one_metadata_and_copy_batch(
    dummy_fs, tmp_path, monkeypatch, backend
):
    sources = [f"/source-{index}" for index in range(64)]
    destinations = [f"/copy-{index}" for index in range(64)]
    for index, source in enumerate(sources):
        (tmp_path / "root" / source[1:]).write_bytes(bytes([index]))
    attributes, copies = [], []
    metadata_name = "stat_many" if backend == "smb" else "lstat_many"
    metadata = getattr(dummy_fs._client, metadata_name)
    if backend == "smb":
        monkeypatch.setattr(dummy_fs, "backend", "smb")

        def unsupported_lstat(*args):
            pytest.fail("ordinary SMB copies do not support lstat")

        monkeypatch.setattr(dummy_fs._client, "lstat_many", unsupported_lstat)
    copy_many = dummy_fs._client.copy_many

    def record_attributes(paths):
        attributes.append(list(paths))
        return metadata(paths)

    def record_copies(pairs):
        copies.append(list(pairs))
        return copy_many(pairs)

    monkeypatch.setattr(dummy_fs._client, metadata_name, record_attributes)
    monkeypatch.setattr(dummy_fs._client, "copy_many", record_copies)
    dummy_fs.copy(sources, destinations)
    assert attributes == [sources + destinations]
    assert copies == [list(zip(sources, destinations))]
    for index, destination in enumerate(destinations):
        assert (tmp_path / "root" / destination[1:]).read_bytes() == bytes([index])


def test_regular_recursive_copies_reuse_walk_metadata(dummy_fs, tmp_path, monkeypatch):
    source = tmp_path / "root/source"
    source.mkdir()
    for index in range(64):
        (source / f"file-{index}").write_bytes(bytes([index]))
    attributes, copies = [], []
    stat_many = dummy_fs._client.stat_many
    copy_many = dummy_fs._client.copy_many

    def record_attributes(paths):
        attributes.append(list(paths))
        return stat_many(paths)

    def record_copies(pairs):
        copies.append(list(pairs))
        return copy_many(pairs)

    monkeypatch.setattr(dummy_fs._client, "stat_many", record_attributes)
    monkeypatch.setattr(dummy_fs._client, "copy_many", record_copies)
    dummy_fs.copy("/source", "/out", recursive=True)
    assert attributes == [["/source", "/out"]]
    assert len(copies) == 1 and len(copies[0]) == 64
    assert set(copies[0]) == {
        (f"/source/file-{index}", f"/out/file-{index}") for index in range(64)
    }
    for index in range(64):
        assert (tmp_path / "root/out" / f"file-{index}").read_bytes() == bytes([index])


def test_empty_paired_copy_does_not_probe_or_copy(dummy_fs, monkeypatch):
    def unexpected(*args):
        raise AssertionError("empty copy dispatched backend work")

    monkeypatch.setattr(dummy_fs._client, "stat_many", unexpected)
    monkeypatch.setattr(dummy_fs._client, "copy_many", unexpected)
    dummy_fs.copy([], [])


@pytest.mark.parametrize("target_kind", ["file", "directory"])
@pytest.mark.parametrize("on_error", ["raise", "ignore"])
def test_recursive_followed_links_keep_native_errors_and_copy_batch(
    dummy_fs, tmp_path, monkeypatch, target_kind, on_error
):
    remote = tmp_path / "root"
    (remote / "source").mkdir()
    (remote / "source/alpha").write_bytes(b"payload")
    if target_kind == "file":
        (remote / "target").write_bytes(b"target")
    else:
        (remote / "target").mkdir()
    (remote / "source/link").symlink_to("../target")
    attributes, copies = [], []
    stat_many = dummy_fs._client.stat_many
    copy_many = dummy_fs._client.copy_many

    def record_attributes(paths):
        attributes.append(list(paths))
        return stat_many(paths)

    def record_copies(pairs):
        copies.append(list(pairs))
        return copy_many(pairs)

    monkeypatch.setattr(dummy_fs._client, "stat_many", record_attributes)
    monkeypatch.setattr(dummy_fs._client, "copy_many", record_copies)

    def copy():
        dummy_fs.copy("/source", "/out", recursive=True, on_error=on_error)

    if target_kind == "directory" and on_error == "raise":
        with pytest.raises(IsADirectoryError):
            copy()
    else:
        copy()
    assert attributes == [["/source", "/out"], ["/source/link"]]
    assert len(copies) == 1
    assert set(copies[0]) == {
        ("/source/alpha", "/out/alpha"),
        ("/source/link", "/out/link"),
    }
    assert (remote / "out/alpha").read_bytes() == b"payload"
    if target_kind == "file":
        assert (remote / "out/link").read_bytes() == b"target"
    else:
        assert not (remote / "out/link").exists()


@pytest.mark.parametrize("directory_link", [False, True])
@pytest.mark.parametrize("on_error", ["raise", "ignore"])
def test_paired_special_filter_preserves_directory_errors_and_copy_cohort(
    dummy_fs, tmp_path, monkeypatch, directory_link, on_error
):
    import os

    from fsspec.callbacks import Callback

    remote = tmp_path / "root"
    (remote / "directory").mkdir()
    directory = "/directory"
    if directory_link:
        (remote / "directory-link").symlink_to("directory")
        directory = "/directory-link"
    os.mkfifo(remote / "fifo", 0o600)
    (remote / "alpha").write_bytes(b"payload")
    original = dummy_fs._client.copy_many
    copies = []

    def record(pairs):
        copies.append(list(pairs))
        assert all(source != "/fifo" for source, _ in pairs)
        return original(pairs)

    monkeypatch.setattr(dummy_fs._client, "copy_many", record)
    callback = Callback()

    def copy():
        dummy_fs.copy(
            [directory, "/fifo", "/alpha"],
            ["/out-directory", "/out-fifo", "/out-alpha"],
            on_error=on_error,
            callback=callback,
        )

    if on_error == "raise":
        with pytest.raises(IsADirectoryError):
            copy()
    else:
        copy()
    assert copies == [[(directory, "/out-directory"), ("/alpha", "/out-alpha")]]
    assert not (remote / "out-directory").exists()
    assert not (remote / "out-fifo").exists()
    assert (remote / "out-alpha").read_bytes() == b"payload"
    assert callback.size == callback.value == 3
    assert not dummy_fs._client._fds


@pytest.mark.parametrize("source_state", ["missing", "denied", "readable"])
def test_same_path_copy_preserves_source_error_precedence(dummy_fs, source_state):
    import errno
    import shutil

    if source_state != "missing":
        dummy_fs.pipe_file("/source", b"keep")
    if source_state == "denied":
        dummy_fs._client.chmod(dummy_fs._native_path("/source"), 0)
    try:
        error_type = {
            "missing": FileNotFoundError,
            "denied": PermissionError,
            "readable": shutil.SameFileError,
        }[source_state]
        with pytest.raises(error_type) as caught:
            dummy_fs.copy(["/source"], ["/source"])
        assert caught.value.index == 0
        if source_state == "missing":
            assert caught.value.errno == errno.ENOENT
            assert not dummy_fs.exists("/source")
        elif source_state == "denied":
            assert caught.value.errno == errno.EACCES
    finally:
        if source_state == "denied":
            dummy_fs._client.chmod(dummy_fs._native_path("/source"), 0o600)
    if source_state != "missing":
        assert dummy_fs.cat_file("/source") == b"keep"


@pytest.mark.parametrize("result", ["empty", "nonempty", "permission", "transport"])
def test_copy_skips_destination_probes_only_for_confirmed_empty_parent(
    dummy_fs, monkeypatch, result
):
    import errno

    fs = dummy_fs
    sources = ["/one", "/two", "/three"]
    destinations = ["/out/first", "/out/second", "/out/third"]
    fs.pipe(dict.fromkeys(sources, b"payload"))
    fs.mkdir("/out")
    if result == "nonempty":
        fs.pipe_file(destinations[0], b"previous")
    monkeypatch.setattr(fs, "_native_has_empty_dir_probe", True)
    original = fs._client.lstat_many
    metadata = []
    probe = []

    def record(paths):
        metadata.append(list(paths))
        return original(paths)

    failure = ConnectionError("empty directory probe lost connection")

    def directory_is_empty(path):
        probe.append(path)
        if result == "permission":
            raise PermissionError(errno.EACCES, "READDIR denied", path)
        if result == "transport":
            raise failure
        return result == "empty"

    monkeypatch.setattr(fs._client, "lstat_many", record)
    monkeypatch.setattr(fs._client, "_directory_is_empty", directory_is_empty)
    if result == "transport":
        with pytest.raises(ConnectionError) as caught:
            fs.copy(sources, destinations)
        assert caught.value is failure
        assert not hasattr(failure, "index")
        assert metadata == []
    else:
        fs.copy(sources, destinations)
        assert metadata == [sources if result == "empty" else sources + destinations]
        assert fs.cat(destinations) == dict.fromkeys(destinations, b"payload")
    assert probe == ["/out"]
