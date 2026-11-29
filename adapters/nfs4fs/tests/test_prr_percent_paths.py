"""Metadata and traversal paths round-trip percent escapes and Unix names."""

import os

import pytest


@pytest.fixture(params=["dummy_fs", "nfs_fs"])
def fs(request):
    return request.getfixturevalue(request.param)


@pytest.mark.parametrize("name", ["report%20.txt", "part%2Fname", "percent%25.bin"])
def test_percent_paths_roundtrip_through_metadata_and_traversal(fs, name):
    directory = "/dir%2Fdata"
    path = f"{directory}/{name}"
    fs.mkdir(directory)
    fs.pipe_file(path, b"literal percent data")

    directory_url = fs.info(directory)["name"]
    file_url = fs.info(path)["name"]
    assert fs._strip_protocol(directory_url) == directory
    assert fs._strip_protocol(file_url) == path
    assert fs.cat_file(file_url) == b"literal percent data"
    assert fs.ls(directory_url, detail=False) == [file_url]
    assert fs.find(directory_url) == [path]
    assert fs.glob(directory_url + "/*") == [path]
    assert fs.expand_path(directory_url, recursive=True) == sorted([directory, path])
    with fs.open(file_url, "rb") as file:
        assert file.read() == b"literal percent data"
    assert list(fs.walk("/")) == [
        ("/", ["dir%2Fdata"], []),
        (directory, [], [name]),
    ]
    assert list(fs.walk("/", topdown=False)) == [
        (directory, [], [name]),
        ("/", ["dir%2Fdata"], []),
    ]
    assert fs.cat_file("nfs4://" + path.replace("%", "%25")) == b"literal percent data"


def test_percent_encoded_non_utf8_name_does_not_select_replacement_character(dummy_fs):
    raw = os.fsdecode(b"/raw\xff")
    replacement = "/raw\ufffd"
    dummy_fs.pipe_file(raw, b"raw bytes")
    dummy_fs.pipe_file(replacement, b"replacement character")

    for url in (
        f"nfs4://{dummy_fs.host}/raw%FF",
        "nfs4:///raw%FF",
        "nfs4:/raw%FF",
    ):
        assert dummy_fs.cat_file(url) == b"raw bytes"
    assert dummy_fs.cat_file(replacement) == b"replacement character"


@pytest.mark.parametrize(
    "url",
    ["NFS4:///file%2520.txt", "nfs4:/file%2520.txt", "NfS4://{host}/file%2520.txt"],
)
def test_symlink_target_uses_registered_url_parsing(fs, url):
    path = "/file%20.txt"
    fs.pipe_file(path, b"literal percent")
    fs.symlink(url.format(host=fs.host), "/link")
    assert fs.readlink("/link") == fs._native_path(path)
    assert fs.cat_file("/link") == b"literal percent"


@pytest.mark.parametrize("name", ["nfs4:literal", "NFS4::literal"])
def test_relative_symlink_target_keeps_a_literal_colon(fs, name):
    fs.pipe_file("/" + name, b"relative")
    fs.symlink(name, "/link")
    assert fs.readlink("/link") == name
    assert fs.cat_file("/link") == b"relative"


def test_symlink_rejects_foreign_authority_before_mutation(fs):
    fs.dircache.use_listings_cache = True
    original = fs.ls("/", detail=False)
    with pytest.raises(ValueError, match="URL authority"):
        fs.symlink("NFS4://other.example/file", "/link")
    assert "/" in fs.dircache
    assert fs.ls("/", detail=False) == original
    assert not fs.exists("/link")


@pytest.mark.parametrize("protocol", ["nfs4", "vfsi"])
@pytest.mark.parametrize("cached", [False, True])
@pytest.mark.parametrize("expand", [False, True])
@pytest.mark.parametrize("mode", ["rb", "wb"])
def test_fsspec_url_lists_reject_foreign_authority(
    tmp_path, protocol, cached, expand, mode
):
    import fsspec

    root = tmp_path / "root"
    root.mkdir()
    (root / "first").write_bytes(b"first")
    (root / "second").write_bytes(b"second")
    options = {"backend": "dummy", "dummy_root": str(root), "skip_instance_cache": True}
    prefix = ""
    if cached:
        prefix = "blockcache::"
        options = {
            protocol: options,
            "blockcache": {"cache_storage": str(tmp_path / "cache")},
        }

    def urls(other):
        return [
            f"{prefix}{protocol}://server-a/first",
            f"{prefix}{protocol}://{other}/second",
        ]

    with pytest.raises(ValueError, match="URL authority"):
        with fsspec.open_files(
            urls("server-b"), mode, expand=expand, **options
        ) as files:
            # A write OPEN would already have truncated the inputs.
            assert not files

    assert (root / "first").read_bytes() == b"first"
    assert (root / "second").read_bytes() == b"second"
    with fsspec.open_files(urls("SERVER-A"), "rb", expand=expand, **options) as files:
        assert [file.read() for file in files] == [b"first", b"second"]


@pytest.mark.parametrize("expand", [False, True])
def test_fsspec_first_lazy_load_preserves_batch_authority(tmp_path, expand):
    import subprocess
    import sys

    for name in ("first", "second"):
        (tmp_path / name).write_text(name, encoding="utf-8")
    program = """
import sys
import fsspec

assert "nfs4fs" not in sys.modules
root, expand = sys.argv[1:]
urls = ["nfs4://server-a/first", "nfs4://server-b/second"]
try:
    with fsspec.open_files(
        urls, "wb", backend="dummy", dummy_root=root, expand=expand == "True"
    ):
        raise AssertionError("foreign authority passed admission")
except ValueError as error:
    assert "URL authority" in str(error)
assert "nfs4fs" in sys.modules
"""
    subprocess.run(
        [sys.executable, "-c", program, str(tmp_path), str(expand)],
        check=True,
        timeout=8,
    )
    assert (tmp_path / "first").read_text(encoding="utf-8") == "first"
    assert (tmp_path / "second").read_text(encoding="utf-8") == "second"


def test_fsspec_batch_honors_an_explicit_host_override(tmp_path):
    import fsspec

    (tmp_path / "first").write_bytes(b"first")
    (tmp_path / "second").write_bytes(b"second")
    urls = ["vfsi://override/first", "vfsi:///second"]
    with fsspec.open_files(
        urls, "rb", backend="dummy", dummy_root=str(tmp_path), host="override"
    ) as files:
        assert files[0].fs.host == "override"
        assert [file.read() for file in files] == [b"first", b"second"]


@pytest.mark.parametrize(
    "chain",
    [
        "blockcache",
        "filecache",
        "simplecache",
        "blockcache::filecache",
        "simplecache::blockcache",
    ],
)
@pytest.mark.parametrize("expand", [False, True])
def test_warm_fsspec_caches_check_batch_authority(tmp_path, chain, expand):
    import fsspec

    root = tmp_path / "root"
    root.mkdir()
    (root / "first").write_bytes(b"first")
    (root / "second").write_bytes(b"second")
    options = {
        "nfs4": {"backend": "dummy", "dummy_root": str(root)},
        **{
            protocol: {"cache_storage": str(tmp_path / protocol)}
            for protocol in chain.split("::")
        },
    }

    def urls(other):
        return [
            f"{chain}::nfs4://server-a/first",
            f"{chain}::nfs4://{other}/second",
        ]

    with fsspec.open_files(urls("server-a"), "rb", expand=expand, **options) as files:
        assert [file.read() for file in files] == [b"first", b"second"]
    with pytest.raises(ValueError, match="URL authority"):
        with fsspec.open_files(urls("server-b"), "rb", expand=expand, **options):
            pytest.fail("warm cache bypassed authority checks")


@pytest.mark.parametrize("expand", [False, True])
def test_explicit_cache_paths_carry_nested_nfs_authorities(tmp_path, expand):
    import fsspec

    root = tmp_path / "root"
    root.mkdir()
    (root / "first").write_bytes(b"first")
    (root / "second").write_bytes(b"second")
    options = {
        "nfs4": {"backend": "dummy", "dummy_root": str(root)},
        "blockcache": {"cache_storage": str(tmp_path / "cache")},
    }
    urls = [
        "blockcache:///first::nfs4://server-a/backend-one",
        "blockcache:///second::nfs4://server-b/backend-two",
    ]
    with pytest.raises(ValueError, match="URL authority"):
        with fsspec.open_files(urls, "rb", expand=expand, **options):
            pytest.fail("explicit cache path bypassed authority checks")
