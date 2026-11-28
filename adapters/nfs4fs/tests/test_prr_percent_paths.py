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
    assert fs.unstrip_protocol(path) == file_url
    assert fs.unstrip_protocol(file_url) == file_url
    assert fs.ls(directory_url, detail=False) == [file_url]
    assert fs.find(directory_url) == [path]
    assert fs.glob(directory_url + "/*") == [path]
    assert fs.expand_path(directory_url, recursive=True) == sorted([directory, path])
    with fs.open(path, "rb") as file:
        assert file.full_name == file_url
        assert fs.cat_file(file.full_name) == b"literal percent data"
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
