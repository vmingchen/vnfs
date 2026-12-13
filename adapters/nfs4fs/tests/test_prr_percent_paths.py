"""Metadata and traversal paths round-trip percent escapes and Unix names."""

import os

import fsspec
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


@pytest.mark.parametrize(
    ("char", "escape"), [("\t", "%09"), ("\n", "%0A"), ("\r", "%0D")]
)
def test_url_whitespace_does_not_alias_another_file(fs, char, escape):
    fs.pipe_file("/ab", b"keep")
    path = f"/a{char}b"
    fs.pipe_file(f"nfs4://{fs.host}{path}", b"distinct")
    assert fs.cat_file("/ab") == b"keep"
    assert fs.cat_file(f"nfs4:/a{escape}b") == b"distinct"
    assert fs.cat_file(f"nfs4:{path}") == b"distinct"
    assert fs.cat_file(fs.info(path)["name"]) == b"distinct"
    with pytest.raises(ValueError, match="authority"):
        fs.rm_file(f"nfs4://{char}{fs.host}/ab")
    assert fs.cat_file("/ab") == b"keep"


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


@pytest.mark.parametrize("name", ["nfs4:literal", "NFS4::literal", "nfs4::literal"])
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


@pytest.mark.parametrize("chain", ["", "blockcache", "simplecache::blockcache"])
@pytest.mark.parametrize("expand", [False, True])
def test_fsspec_first_lazy_load_preserves_batch_authority(tmp_path, chain, expand):
    import subprocess
    import sys

    program = """
import sys
import fsspec

assert "nfs4fs" not in sys.modules
root, chain, expand = sys.argv[1:]
target_options = {"backend": "dummy", "dummy_root": root}
prefix = f"{chain}::" if chain else ""
options = (
    {
        "nfs4": target_options,
        **{
            protocol: {"cache_storage": f"{root}/cache-{protocol}"}
            for protocol in chain.split("::")
        },
    }
    if chain
    else target_options
)
urls = [
    f"{prefix}nfs4://server-a/new/first",
    f"{prefix}nfs4://server-b/new/second",
    f"{prefix}nfs4:///other/third",
]
try:
    fsspec.open_files(urls, "wb", expand=expand == "True", auto_mkdir=True, **options)
except ValueError as error:
    assert "URL authority" in str(error)
else:
    raise AssertionError("foreign authority passed admission")
assert "nfs4fs" in sys.modules
"""
    subprocess.run(
        [sys.executable, "-c", program, str(tmp_path), chain, str(expand)],
        check=True,
        timeout=8,
    )
    assert not (tmp_path / "new").exists()
    assert not (tmp_path / "other").exists()


@pytest.mark.parametrize("cached", [False, True])
@pytest.mark.parametrize("host", ["SERVER-A", "server-b"])
def test_fsspec_first_lazy_load_checks_explicit_host(tmp_path, cached, host):
    import subprocess
    import sys

    (tmp_path / "first").write_bytes(b"first")
    program = """
import sys
import fsspec

assert "nfs4fs" not in sys.modules
root, cached, host = sys.argv[1:]
target_options = {"backend": "dummy", "dummy_root": root, "host": host}
url = "nfs4://server-a/first"
if cached == "True":
    url = "blockcache::" + url
    options = {"nfs4": target_options, "blockcache": {"cache_storage": root + "/cache"}}
else:
    options = target_options

if host == "SERVER-A":
    with fsspec.open(url, "rb", **options) as file:
        assert file.read() == b"first"
else:
    try:
        fsspec.open(url, "rb", **options)
    except ValueError as error:
        assert "URL authority" in str(error)
    else:
        raise AssertionError("conflicting explicit host passed admission")
"""
    subprocess.run(
        [sys.executable, "-c", program, str(tmp_path), str(cached), host],
        check=True,
        timeout=8,
    )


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


@pytest.mark.parametrize("options", [{}, {"block_size": 4}])
@pytest.mark.parametrize("first_directory", [False, True])
def test_paired_upload_checks_all_authorities_before_mutation(
    dummy_fs, tmp_path, options, first_directory
):
    dummy_fs.batch_size = 1
    source = tmp_path / "source"
    source.write_bytes(b"unpublished")
    directory = tmp_path / "directory"
    directory.mkdir()
    first = directory if first_directory else source
    with pytest.raises(ValueError, match="URL authority"):
        dummy_fs.put(
            [first, source],
            ["/first", "nfs4://wrong-server/later"],
            **options,
        )
    assert not dummy_fs.exists("/first")


@pytest.mark.parametrize(
    "target,stored",
    [
        ("/file/", "/file/"),
        ("/file/.", "/file/."),
        ("nfs4:///file%2F", "/file/"),
    ],
)
def test_absolute_link_keeps_lookup_requirements(dummy_fs, target, stored):
    dummy_fs.pipe_file("/file", b"keep")
    dummy_fs.symlink(target, "/link")
    assert dummy_fs.readlink("/link") == stored
    with pytest.raises((NotADirectoryError, FileNotFoundError)):
        dummy_fs.cat_file("/link")
    assert dummy_fs.cat_file("/file") == b"keep"


def test_rooted_symlink_preserves_directory_suffix_and_rejects_parents(tmp_path):
    from nfs4fs import Nfs4FileSystem

    (tmp_path / "root").mkdir()
    with Nfs4FileSystem(
        backend="dummy", dummy_root=str(tmp_path), root="root", skip_instance_cache=True
    ) as fs:
        fs.symlink("nfs4:///file%2F", "/link")
        assert fs.readlink("/link") == "/root/file/"
        with pytest.raises(ValueError, match="absolute symlink target"):
            fs.symlink("nfs4:///%2E%2E/file", "/bad")
        assert not (tmp_path / "root" / "bad").is_symlink()


def test_ambiguous_absolute_link_cannot_retarget_file(dummy_fs):
    dummy_fs.pipe_file("/file", b"keep")
    with pytest.raises(ValueError, match="absolute symlink target"):
        dummy_fs.symlink("/missing/../file", "/link")
    assert not dummy_fs.exists("/link")
    assert dummy_fs.cat_file("/file") == b"keep"


@pytest.mark.parametrize("marker", ["?", "#"])
def test_url_delimiters_do_not_truncate_mutation_paths(dummy_fs, marker):
    fs = dummy_fs
    fs.pipe_file("/ab", b"keep")
    with pytest.raises(ValueError, match="query strings and fragments"):
        fs.rm_file(f"nfs4://{fs.host}/ab{marker}")
    fs.pipe_file(f"nfs4:/ab{marker}", b"literal")
    assert fs.cat_file(f"/ab{marker}") == b"literal"
    assert fs.cat_file("/ab") == b"keep"


def test_embedded_scheme_separator_stays_in_the_path(dummy_fs):
    assert dummy_fs._strip_protocol("nfs4:/ab://z") == "/ab:/z"


def test_decoded_protocol_like_name_does_not_redirect_removal(fs):
    fs.pipe_file("/keep", b"untouched")
    fs.pipe_file("/nfs4::keep", b"remove")
    url = "nfs4:nfs4%3A%3Akeep"
    assert fs.cat_file(url) == b"remove"
    fs.rm_file(url)
    assert fs.cat_file("/keep") == b"untouched"
    assert not fs.exists("/nfs4::keep")


def test_copy_to_url_directory_preserves_source_basename(fs):
    fs.mkdir("/dst")
    fs.pipe_file("/dst/a", b"untouched")
    fs.pipe_file("/%61", b"literal")
    fs.copy("/%61", "nfs4:///dst")
    assert fs.cat_file("/dst/a") == b"untouched"
    assert fs.cat_file("/dst/%61") == b"literal"


def test_transfer_globs_exclude_ipv6_authority(tmp_path):
    import nfs4fs

    with nfs4fs.Nfs4FileSystem(
        host="::1",
        backend="dummy",
        dummy_root=str(tmp_path / "root"),
        skip_instance_cache=True,
    ) as fs:
        fs.pipe_file("/source", b"data")
        url = "nfs4://[::1]/source"
        fs.copy(url, "/copy")
        assert fs.cat_file("/copy") == b"data"
        fs.get(url, tmp_path / "result")
        assert (tmp_path / "result").read_bytes() == b"data"


def test_literal_transfer_preserves_single_destination(fs, tmp_path):
    local = tmp_path / "a[1]"
    local.write_bytes(b"data")
    (tmp_path / "a1").write_bytes(b"wrong match")
    fs.put(local, "/a[1]", assume_literal=True)
    fs.copy("/a[1]", "/copy", assume_literal=True)
    assert fs.cat_file("/copy") == b"data"
    fs.get("/a[1]", tmp_path / "out", assume_literal=True)
    assert (tmp_path / "out").read_bytes() == b"data"


def test_encoded_trailing_slash_selects_directory_contents(fs, tmp_path):
    fs.mkdir("/src")
    fs.mkdir("/dst")
    fs.pipe_file("/src/item", b"contents")
    fs.pipe_file("/file", b"regular")
    assert fs.glob("nfs4:///*%2F") == fs.glob("nfs4:///*/")
    assert fs.expand_path("nfs4:///*%2F") == ["/dst", "/src"]
    assert fs.cat(["nfs4:///*%2F"], recursive=True) == {"/src/item": b"contents"}
    fs.copy("nfs4:///src%2f", "/dst", recursive=True)
    assert fs.find("/dst") == ["/dst/item"]
    fs.get("nfs4:///src%2F", tmp_path, recursive=True)
    assert (tmp_path / "item").read_bytes() == b"contents"


def test_encoded_destination_slash_is_url_only(fs, tmp_path):
    fs.auto_mkdir = True
    fs.pipe_file("/file", b"data")
    fs.copy("/file", "nfs4:///new%2F")
    assert fs.cat_file("/new/file") == b"data"
    local = tmp_path / "item"
    local.write_bytes(b"upload")
    fs.put(local, "nfs4:///upload%2f")
    assert fs.cat_file("/upload/item") == b"upload"
    fs.copy("/file", "/literal%2F")
    assert fs.cat_file("/literal%2F") == b"data"
    fs.copy("/file", "nfs4:///quoted%252F")
    assert fs.cat_file("/quoted%2F") == b"data"


@pytest.mark.parametrize("suffix", ["::b", ":::b", "::%3A"])
def test_generated_urls_preserve_literal_chain_separators(tmp_path, suffix):
    options = dict(backend="dummy", dummy_root=str(tmp_path), skip_instance_cache=True)
    with fsspec.filesystem("nfs4", **options) as fs:
        path = "/prefix" + suffix
        fs.pipe_file("/prefix", b"other")
        fs.pipe_file(path, b"target")
        url = fs.unstrip_protocol(path)
        assert fs.info(path)["name"] == url
        assert fs._strip_protocol(url) == path
        with fsspec.open(url, "rb", **options) as stream:
            assert stream.read() == b"target"
