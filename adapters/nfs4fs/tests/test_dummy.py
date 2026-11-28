"""Unit tests for nfs4fs on the local-directory (dummy) backend."""

import subprocess
import sys

import fsspec
import pytest

from .common import run_correctness_suite


def test_correctness_suite(dummy_fs):
    run_correctness_suite(dummy_fs)


def test_protocol_registered():
    from fsspec.registry import registry

    assert "nfs4" in registry
    assert "vfsi" in registry


def test_protocol_discovered_without_explicit_import():
    """The installed entry point must be enough for normal fsspec discovery."""
    code = (
        "import fsspec; "
        "cls = fsspec.get_filesystem_class('nfs4'); "
        "assert cls.__module__ == 'nfs4fs._fs'"
    )
    subprocess.run([sys.executable, "-c", code], check=True)


def test_server_can_be_taken_from_url(tmp_path):
    fs, path = fsspec.core.url_to_fs(
        "nfs4://nfs.example/data/file.bin",
        backend="dummy",
        dummy_root=str(tmp_path / "url-root"),
    )
    with fs:
        assert fs.host == "nfs.example"
        assert path == "/data/file.bin"


def test_url_rejects_embedded_credentials_and_query_strings():
    with pytest.raises(ValueError, match="credentials"):
        fsspec.core.url_to_fs("nfs4://user:secret@nfs.example/file")
    with pytest.raises(ValueError, match="query strings"):
        fsspec.core.url_to_fs("nfs4://nfs.example/file?token=secret")


def test_vfsi_protocol_alias_uses_neutral_urls(tmp_path):
    with fsspec.filesystem(
        "vfsi", backend="dummy", dummy_root=str(tmp_path / "vfsi-root")
    ) as fs:
        fs.pipe_file("vfsi:///f.txt", b"data")
        assert fs.cat_file("vfsi:///f.txt") == b"data"
        assert fs.info("vfsi:///f.txt")["name"] == "vfsi:///f.txt"


def test_dummy_root_is_isolated(dummy_fs, tmp_path):
    # Writes stay inside the configured dummy root.
    dummy_fs.pipe_file("nfs4:///only-here.txt", b"x")
    assert (tmp_path / "root" / "only-here.txt").read_bytes() == b"x"
    assert not (tmp_path / "only-here.txt").exists()


def test_direct_read_open_pins_descriptor(dummy_fs):
    dummy_fs.pipe_file("nfs4:///f.txt", b"data")
    f = dummy_fs.open("nfs4:///f.txt", "rb")
    # Scalar open pins file identity, including for the whole-file fast path.
    assert f._fd is not None
    descriptor = f._fd
    assert f.read() == b"data"
    assert f._fd == descriptor
    assert f.seek(1) == 1
    assert f.read(2) == b"at"
    assert f._fd == descriptor
    f.close()


def test_write_open_truncates_eagerly(dummy_fs):
    dummy_fs.pipe_file("nfs4:///f.txt", b"long-content")
    f = dummy_fs.open("nfs4:///f.txt", "wb")
    assert f._fd is not None  # eager
    assert dummy_fs.size("nfs4:///f.txt") == 0  # truncated at open
    f.close()


def test_rm_file_removes_one_file_without_recursive_dispatch(dummy_fs, monkeypatch):
    dummy_fs.pipe_file("/rm-file", b"data")
    removals = []
    original = dummy_fs._client._remove_many_typed

    def recording(paths, directories):
        assert not directories
        removals.append(paths)
        return original(paths, directories)

    monkeypatch.setattr(dummy_fs._client, "_remove_many_typed", recording)
    dummy_fs.rm_file("/rm-file")

    assert not dummy_fs.exists("/rm-file")
    assert removals == [["/rm-file"]]


def test_error_mapping(dummy_fs):
    with pytest.raises(FileNotFoundError) as exc_info:
        dummy_fs.info("nfs4:///no/such/path")
    assert exc_info.value.filename == "/no/such/path"
    with pytest.raises(FileNotFoundError):
        dummy_fs.cat_file("nfs4:///no/such/path")
    with pytest.raises(FileNotFoundError):
        dummy_fs.cat("nfs4:///no/such/path")
    with pytest.raises(FileNotFoundError):
        dummy_fs.open("nfs4:///no/such/path", "rb").read()
    with pytest.raises(IsADirectoryError):
        dummy_fs.cat_file("nfs4:///")


def test_connectivity_errors_are_not_reported_as_missing(dummy_fs):
    class BrokenClient:
        def exists_many(self, paths):
            raise ConnectionError("connection lost")

        def stat_many(self, paths):
            raise ConnectionError("connection lost")

    client = dummy_fs._client
    dummy_fs._client = BrokenClient()
    try:
        with pytest.raises(ConnectionError, match="connection lost"):
            dummy_fs.exists("nfs4:///file")
        with pytest.raises(ConnectionError, match="connection lost"):
            dummy_fs.isfile("nfs4:///file")
        with pytest.raises(ConnectionError, match="connection lost"):
            dummy_fs.isdir("nfs4:///file")
    finally:
        dummy_fs._client = client


@pytest.mark.parametrize(
    "kwargs, message",
    [
        ({"backend": "invalid"}, "backend must be"),
        ({"backend": "nfs", "host": ""}, "host must not be empty"),
        ({"compound_size_limit": 0}, "positive integer"),
        ({"block_size": 0}, "positive integer"),
        ({"minor_version": 0}, "minor_version"),
        ({"cache_type": "invalid"}, "cache_type"),
        ({"root": "safe/../escape"}, "must not contain"),
    ],
)
def test_constructor_rejects_invalid_configuration(tmp_path, kwargs, message):
    options = {"backend": "dummy", "dummy_root": str(tmp_path / "invalid")}
    options.update(kwargs)
    with pytest.raises(ValueError, match=message):
        fsspec.filesystem("nfs4", skip_instance_cache=True, **options)


def test_constructor_rejects_non_mapping_cache_options(tmp_path):
    with pytest.raises(TypeError, match="cache_options"):
        fsspec.filesystem(
            "nfs4",
            backend="dummy",
            dummy_root=str(tmp_path / "invalid-cache-options"),
            cache_options=[],
            skip_instance_cache=True,
        )


def test_compound_stats_available(dummy_fs):
    # The counter exists and is reset-on-read even though the dummy backend
    # performs no compounds. Reset first: the counters are process-global, so
    # earlier NFS tests may have left a nonzero total.
    dummy_fs._client.compound_stats()
    stats = dummy_fs._client.compound_stats()
    assert len(stats) == 4
    assert stats == (0, 0, 0, 0)


def test_dummy_reports_no_network_capabilities(dummy_fs):
    assert dummy_fs._client.minor_version() is None
    assert dummy_fs._client.smb_dialect() is None
    assert not dummy_fs._client.server_copy_enabled()


def test_protocol_neutral_import_alias():
    from vfsi import Nfs4FileSystem, VfsiFileSystem

    assert issubclass(VfsiFileSystem, Nfs4FileSystem)


def test_nfs4fs_rejects_smb_backend():
    with pytest.raises(ValueError, match="backend must be one of"):
        fsspec.filesystem("nfs4", backend="smb", share="data")


def test_pipe_missing_parent_raises_by_default(dummy_fs):
    # Aligned with LocalFileSystem(auto_mkdir=False): writing into a missing
    # directory is an error, not an implicit mkdir.
    with pytest.raises(FileNotFoundError):
        dummy_fs.pipe({"nfs4:///no/such/dir/a.txt": b"x"})
    with pytest.raises(FileNotFoundError):
        dummy_fs.touch("nfs4:///no/such/dir/b.txt")


def test_pipe_auto_mkdir_creates_parents(tmp_path):
    with fsspec.filesystem(
        "nfs4", backend="dummy", dummy_root=str(tmp_path / "root"), auto_mkdir=True
    ) as fs:
        fs.pipe({"nfs4:///a/deep/dir/a.txt": b"x"})
        assert fs.cat_file("nfs4:///a/deep/dir/a.txt") == b"x"
        assert fs.isdir("nfs4:///a/deep/dir")


def test_pipe_existing_target_and_parent(dummy_fs):
    dummy_fs.mkdir("nfs4:///dir1", create_parents=True)
    dummy_fs.pipe({"nfs4:///dir1/a.txt": b"old-long-content"})
    # Existing parent: succeeds.
    dummy_fs.pipe({"nfs4:///dir1/b.txt": b"world"})
    assert dummy_fs.cat_file("nfs4:///dir1/b.txt") == b"world"
    # Existing target: overwritten and truncated (wb semantics).
    dummy_fs.pipe({"nfs4:///dir1/a.txt": b"hi"})
    assert dummy_fs.cat_file("nfs4:///dir1/a.txt") == b"hi"


@pytest.mark.parametrize("directory", [False, True])
def test_classified_remove_does_not_unlink_a_different_type(
    dummy_fs, tmp_path, monkeypatch, directory
):
    fs = dummy_fs
    path = tmp_path / "root" / "change"
    if directory:
        fs.mkdir("/change")
    else:
        fs.pipe_file("/change", b"file")
    original = fs._client._remove_many_typed

    def replace(paths, directories):
        assert directories is directory
        path.rename(path.with_name("retained"))
        if directory:
            path.write_bytes(b"replacement")
        else:
            path.mkdir()
        return original(paths, directories)

    monkeypatch.setattr(fs._client, "_remove_many_typed", replace)
    with pytest.raises(NotADirectoryError if directory else IsADirectoryError):
        (fs.rmdir if directory else fs.rm_file)("/change")
    assert path.is_dir() is not directory
    assert path.exists()
