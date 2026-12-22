"""Integration tests against the configured NFSv4.1/v4.2 server, including
round-trip (compound-count) assertions."""

import errno
import os
import random
import subprocess
import sys
import textwrap
import time

import fsspec
import pytest

from ._servers import read_waves_for
from .common import run_correctness_suite


def test_correctness_suite_on_nfs(nfs_fs):
    run_correctness_suite(nfs_fs)


def test_bulk_cat_preserves_shuffled_unaligned_file_contents(nfs_fs):
    rng = random.Random(1729)
    payloads = {
        f"/{index:08d}.bin": rng.randbytes(rng.randint(16 * 1024, 64 * 1024))
        for index in range(9)
    }
    paths = list(payloads)
    random.Random(1729).shuffle(paths)
    for path, data in payloads.items():
        with nfs_fs.open(path, "wb") as stream:
            stream.write(data)

    # The first compound can return each expected length even when later
    # READ payloads are corrupt. Compare the contents by path.
    paths = paths[:4]
    batch = nfs_fs.cat(paths)
    for path in paths:
        assert batch[path] == payloads[path], path
    assert nfs_fs.cat_ranges(paths, 3, 15_006, on_error="raise") == [
        payloads[path][3:15_006] for path in paths
    ]


def test_compound_reader_open_reuses_metadata_and_preserves_live_eof(nfs_fs):
    from fsspec.core import OpenFile

    fs = nfs_fs
    assert (
        fs._use_compound_open_attrs()
    ), "live regression requires the new native adapter"
    for path, data in (("/open-attrs-a", b"abc"), ("/open-attrs-b", b"12345")):
        with fs.open(path, "wb") as stream:
            stream.write(data)

    fs._client.rpc_stats()
    with fs.open("/open-attrs-a", "rb", cache_type="none") as stream:
        assert fs._client.rpc_stats()[0] == 1
        assert stream.read(3) == b"abc"
        with fs.open("/open-attrs-a", "ab") as writer:
            writer.write(b"de")
        assert stream.seek(0, os.SEEK_END) == 5

    entries = [
        OpenFile(fs, path, mode="rb") for path in ("/open-attrs-b", "/open-attrs-a")
    ]
    fs._client.rpc_stats()
    files = fs.open_many(entries, cache_type="none")
    try:
        assert fs._client.rpc_stats()[0] == 1
        assert [stream._buffer_size for stream in files] == [5, 5]
        assert [stream.read(5) for stream in files] == [b"12345", b"abcde"]
    finally:
        fs.commit_many(files)

    fs.symlink("/open-attrs-b", "/open-attrs-link")
    with fs.open("/open-attrs-link", "rb") as stream:
        assert stream.read() == b"12345"

    before = set(fs._client._fds)
    entries.insert(1, OpenFile(fs, "/missing-open-attrs", mode="rb"))
    with pytest.raises(FileNotFoundError) as error:
        fs.open_many(entries, cache_type="none")
    assert error.value.index == 1
    assert set(fs._client._fds) == before


def test_nfs_identity_and_required_server_copy(nfs_fs):
    expected_minor = os.environ.get("VFSI_NFS_MINOR")
    if expected_minor:
        assert nfs_fs._client.minor_version() == int(expected_minor)

    if os.environ.get("VFSI_NFS_REQUIRE_SERVER_COPY") == "1":
        payload = b"s" * (16 * 1024 * 1024) + b"copy-tail"
        nfs_fs.pipe_file("nfs4:///server-copy-source", payload)
        nfs_fs.cp("nfs4:///server-copy-source", "nfs4:///server-copy-destination")
        assert nfs_fs.size("nfs4:///server-copy-destination") == len(payload)
        assert (
            nfs_fs.cat_file("nfs4:///server-copy-destination", len(payload) - 9)
            == b"copy-tail"
        )
        assert nfs_fs._client.server_copy_enabled(), "server COPY was disabled"


def test_pipelined_stream_reads_live_nfs_in_order(nfs_fs):
    payload = bytes(range(256)) * 16
    nfs_fs.pipe_file("nfs4:///pipelined-read", payload)
    chunks = []
    total = nfs_fs.read_stream_pipelined(
        "nfs4:///pipelined-read",
        lambda offset, data: chunks.append((offset, data)),
        workers=1,
        chunk_size=700,
    )
    assert total == len(payload)
    assert b"".join(data for _, data in chunks) == payload
    assert [offset for offset, _ in chunks] == list(range(0, len(payload), 700))


def test_python_reader_recovers_across_server_restart(nfs_fs):
    control = os.environ.get("NFS4FS_RECOVERY_CONTROL_DIR")
    if not control:
        import pytest

        pytest.skip("requires an externally coordinated NFS server restart")
    nfs_fs.pipe(
        {
            "/stable": b"recovered-through-python",
            "/replaced": b"original",
            "/new": b"swapped!",
        }
    )
    with (
        nfs_fs.open("/stable", "rb", cache_type="none") as reader,
        nfs_fs.open("/replaced", "rb", cache_type="none") as replaced,
    ):
        assert reader.read(1) == b"r"
        assert replaced.read(1) == b"o"
        nfs_fs.mv("/replaced", "/saved")
        nfs_fs.mv("/new", "/replaced")
        open(os.path.join(control, "ready"), "wb").close()
        deadline = time.monotonic() + 60
        while not os.path.exists(os.path.join(control, "continue")):
            if time.monotonic() >= deadline:
                raise TimeoutError("timed out waiting for the NFS restart coordinator")
            time.sleep(0.1)
        assert reader.read() == b"ecovered-through-python"
        # A recovered descriptor may retain the original identity or be stale.
        # It must never silently read the tail of the replacement.
        try:
            tail = replaced.read()
        except OSError as error:
            assert error.errno == errno.ESTALE
        else:
            assert tail == b"riginal"
        assert nfs_fs.cat_file("/replaced") == b"swapped!"
    with fsspec.filesystem(
        "nfs4",
        host=nfs_fs.host,
        root=nfs_fs._root,
        auth="auth_sys",
        minor_version=nfs_fs._client.minor_version(),
        skip_instance_cache=True,
    ) as fresh:
        expected = {
            "/stable": b"recovered-through-python",
            "/saved": b"original",
            "/replaced": b"swapped!",
        }
        assert fresh.cat(list(expected)) == expected


def _measured(fs, fn):
    """Run fn after resetting the compound counters; return (result, count)."""
    fs._client.compound_stats()
    result = fn()
    return result, fs._client.compound_stats()[0]


def _unique(nfs_fs, name):
    return f"nfs4:///{name}"


@pytest.mark.parametrize("max_depth, expected", [(0, [""]), (1, ["", "/child"])])
def test_native_walk_does_not_visit_directories_beyond_depth(
    nfs_fs, max_depth, expected
):
    nfs_fs.mkdir("/bounded/child/grandchild", create_parents=True)
    nfs_fs.pipe_file("/bounded/child/grandchild/hidden", b"not visited")
    root = nfs_fs._native_path("/bounded")
    tree = nfs_fs._client.walk(root, max_depth=max_depth)
    assert [directory for directory, _ in tree] == [
        root + suffix for suffix in expected
    ]
    # Entries at the boundary are still returned; only descent is prohibited.
    assert len(tree[-1][1]) == 1


def test_round_trip_bounds(nfs_fs):
    """Bulk operations must use a bounded number of compounds regardless of
    how many files they touch (one-dir batches are constant)."""
    fs = nfs_fs
    n = 20
    read_waves = read_waves_for(fs, n)
    for d in ("rt", "mv", "mv2", "cp", "tree"):
        fs.mkdir(f"nfs4:///{d}", create_parents=True)
    for i in range(5):
        fs.mkdir(f"nfs4:///tree/sub{i}", create_parents=True)
    paths = [_unique(nfs_fs, f"rt/{i}.txt") for i in range(n)]

    # OPEN-adjacent GETFH retains cleanup identity even if WRITE/CLOSE fails.
    # Twenty files need >100 wire operations (five per file plus path/SEQUENCE),
    # so the managed server cannot execute them in one wave. Its adaptive
    # backoff may use three successful waves plus a pre-mutation limit rejection.
    payloads = {path: f"data-{i}".encode() for i, path in enumerate(paths)}
    _, pipe_count = _measured(fs, lambda: fs.pipe(payloads))
    assert pipe_count <= 4, pipe_count
    # A warmed adaptive window still batches independently of file count.
    _, warm_pipe_count = _measured(fs, lambda: fs.pipe(payloads))
    assert warm_pipe_count <= 3, warm_pipe_count

    # cat: one size-discovery compound, followed by batched OPEN, READ,
    # and CLOSE. Linux nfsd permits one READ per compound to avoid corrupting
    # multi-file payloads; other servers batch all reads into one wave.
    out, cat_count = _measured(fs, lambda: fs.cat(paths))
    assert out == {fs._strip_protocol(path): data for path, data in payloads.items()}
    assert cat_count <= read_waves + 3, (cat_count, read_waves)

    # cat_ranges: the merged READ waves, without a stat.
    _, ranges_count = _measured(fs, lambda: fs.cat_ranges(paths, [0] * n, [6] * n))
    assert ranges_count <= read_waves + 1, (ranges_count, read_waves)

    # OpenFiles: one merged openv compound on enter, one closev on exit.
    open_files = fsspec.open_files(
        "nfs4:///rt/of_*.txt",
        mode="wb",
        num=n,
        auth=fs.auth,
        host=fs.host,
        root=fs._root,
        minor_version=fs.minor_version,
    )
    fs._client.compound_stats()
    with open_files as files:
        open_count = fs._client.compound_stats()[0]
        assert open_count == 1, open_count
        for f in files:
            f.write(b"x" * 16)
        fs._client.compound_stats()
    commit_count = fs._client.compound_stats()[0]
    assert commit_count == 1, commit_count

    # non-recursive rm: one merged removev compound.
    _, rm_count = _measured(fs, lambda: fs.rm(paths))
    assert rm_count <= 2, rm_count

    # mv: one merged renamev compound.
    srcs = [_unique(nfs_fs, f"mv/{i}.txt") for i in range(n)]
    dsts = [_unique(nfs_fs, f"mv2/{i}.txt") for i in range(n)]
    fs.pipe({p: b"x" for p in srcs})
    _, mv_count = _measured(fs, lambda: fs.mv(srcs, dsts))
    assert mv_count == 1, mv_count

    # cp: one batched source-type safety probe plus native read/write and
    # bounded destination-parent listing. Retained GETFH identity adds one
    # read wave and up to three cold write/discovery RPCs over the old seven-
    # RPC path; none of these phases may fall back to a per-file RPC loop.
    _, cp_count = _measured(
        fs,
        lambda: fs.cp(dsts, [_unique(nfs_fs, f"cp/{i}.txt") for i in range(n)]),
    )
    assert cp_count <= read_waves + 10, (cp_count, read_waves)

    # Walk batches the 30-node tree: root resolution/type and READDIR/EOF (4),
    # then parent resolution/type, sibling LOOKUPs, and sibling READDIR (4).
    for i in range(5):
        for j in range(5):
            fs.pipe_file(_unique(nfs_fs, f"tree/sub{i}/f{j}.txt"), b"x")
    _, walk_count = _measured(fs, lambda: list(fs.walk("nfs4:///tree")))
    assert walk_count <= 8, walk_count


def test_recursive_tree_ops_are_batched(nfs_fs):
    """Recursive rm/copy must walk once and batch per level instead of paying
    per-file compounds."""
    fs = nfs_fs
    for i in range(4):
        fs.mkdir(f"nfs4:///rtree/d{i}", create_parents=True)
    fs.pipe({f"nfs4:///rtree/d{i}/f{j}.txt": b"x" for i in range(4) for j in range(4)})

    _, copy_count = _measured(
        fs, lambda: fs.copy("nfs4:///rtree", "nfs4:///rtree-copy", recursive=True)
    )
    assert copy_count < 60, copy_count
    assert len(fs.find("nfs4:///rtree-copy")) == 16

    _, rm_count = _measured(fs, lambda: fs.rm("nfs4:///rtree-copy", recursive=True))
    assert rm_count < 20, rm_count


def test_round_trips_do_not_scale_with_file_count(nfs_fs):
    """Doubling the batch size must not double the compound count."""
    fs = nfs_fs
    fs.mkdir("nfs4:///scale", create_parents=True)

    def counts(n):
        paths = [_unique(nfs_fs, f"scale/{i}.txt") for i in range(n)]
        _, pipe_c = _measured(fs, lambda: fs.pipe({p: b"x" for p in paths}))
        _, cat_c = _measured(fs, lambda: fs.cat(paths))
        _, rm_c = _measured(fs, lambda: fs.rm(paths))
        return pipe_c, cat_c, rm_c

    small = counts(5)
    cold_large = counts(20)
    large = counts(20)
    # Separate bounded, pre-mutation limit discovery from steady-state work.
    # GETFH crosses the server's op ceiling for 20 writes. Conservative
    # adaptive growth can need three write waves; five writes still need one.
    for cold_c, large_c in zip(cold_large, large):
        assert cold_c <= large_c + 2, (cold_large, large)
    assert small[0] == 1, small
    assert large[0] <= small[0] + 2, (small, large)
    # READ waves follow the server's safe reads-per-compound limit. The other
    # batched phases must still stay independent of the number of files.
    assert small[1] <= read_waves_for(fs, 5) + 3, small
    assert large[1] <= read_waves_for(fs, 20) + 3, large
    for small_c, large_c in zip(small[2:], large[2:]):
        assert large_c <= small_c + 1, (small, large)


def test_small_identity_retaining_write_batch_still_uses_one_compound(nfs_fs):
    """Cleanup identity must not turn a fitting cohort into singleton writes."""
    fs = nfs_fs
    fs.mkdir("/one-wave", create_parents=True)
    payloads = {
        f"/one-wave/{index}.txt": f"value-{index}".encode() for index in range(16)
    }
    _, count = _measured(fs, lambda: fs.pipe(payloads))
    assert count == 1, count
    assert fs.cat(list(payloads)) == payloads


def test_large_write_batch_shrinks_after_resource_rejection(nfs_fs):
    """A server's lower real compound limit must not break bulk pipe."""
    fs = nfs_fs
    fs.mkdir("nfs4:///resource-batch", create_parents=True)
    payloads = {
        f"/resource-batch/file-{index:04d}": bytes([index]) * 4096
        for index in range(64)
    }
    _, compounds = _measured(fs, lambda: fs.pipe(payloads))
    assert fs.cat(list(payloads)) == payloads
    assert compounds < 20, compounds


def test_deep_path_resolution_uses_compound_budget(nfs_fs):
    """A deep path must not exceed the negotiated or learned op budget."""
    path = "nfs4:///" + "/".join(f"d{index}" for index in range(40))
    nfs_fs.mkdir(path, create_parents=True)
    assert nfs_fs.isdir(path)


def test_open_files_reads_are_batched(nfs_fs):
    fs = nfs_fs
    fs.mkdir("nfs4:///ofr", create_parents=True)
    paths = [_unique(nfs_fs, f"ofr/{i}.txt") for i in range(10)]
    fs.pipe({p: b"hello" for p in paths})
    open_files = fsspec.open_files(
        "nfs4:///ofr/*.txt",
        mode="rb",
        host=fs.host,
        auth=fs.auth,
        root=fs._root,
        minor_version=fs.minor_version,
    )
    fs._client.compound_stats()
    with open_files as files:
        enter_count = fs._client.compound_stats()[0]
        assert enter_count < 8, enter_count
        contents = [f.read() for f in files]
    assert contents == [b"hello"] * 10


def test_compound_size_limit_is_configurable(nfs_fs):
    """fsspec.filesystem('nfs4', compound_size_limit=...) controls the
    per-compound payload cap: a small cap splits one pipe into several
    compounds, and the data still round-trips."""
    with fsspec.filesystem(
        "nfs4",
        host=nfs_fs.host,
        root=nfs_fs._root + "_limit",
        minor_version=nfs_fs.minor_version,
        auth=nfs_fs.auth,
        compound_size_limit=64 * 1024,
    ) as fs:
        fs.mkdir("nfs4:///", create_parents=True)
        try:
            paths = [f"nfs4:///f{i}.txt" for i in range(4)]
            data = b"x" * 64 * 1024
            fs._client.compound_stats()
            fs.pipe({p: data for p in paths})
            count = fs._client.compound_stats()[0]
            # The 64 KiB cap includes RPC/auth and COMPOUND framing, so a
            # 64 KiB payload needs two bounded write compounds per file.
            # Truncate is fused into the first write compound.
            assert 8 <= count <= 10, count
            for p in paths:
                assert fs.cat_file(p) == data
        finally:
            fs.rm("nfs4:///", recursive=True)


@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires os.fork")
def test_discarding_inherited_native_client_keeps_parent_session(nfs_fs):
    payload = b"parent session survives"
    nfs_fs.pipe_file("/fork-owner", payload)
    script = textwrap.dedent("""
        import gc
        import os
        import signal
        import sys

        from nfs4fs import _native

        host, minor, path = sys.argv[1:]
        client = _native.NfsClient(
            host, auth="auth_sys", minor_version=int(minor),
            auto_reconnect=False,
        )
        fd = client.open(path, "rb")
        pid = os.fork()
        if pid == 0:
            signal.alarm(5)
            for operation in (lambda: client.pread(fd, 1024, 0), client.shutdown):
                try:
                    operation()
                except ConnectionError as error:
                    assert "parent process" in str(error)
                else:
                    raise AssertionError("child used an inherited native client")
            del operation, client
            gc.collect()
            os._exit(0)
        try:
            assert os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]) == 0
            assert client.pread(fd, 1024, 0) == b"parent session survives"
            client.close(fd)
        finally:
            client.shutdown()
        """)
    result = subprocess.run(
        [
            sys.executable,
            "-c",
            script,
            nfs_fs.host,
            str(nfs_fs._client.minor_version()),
            nfs_fs._native_path("/fork-owner"),
        ],
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert result.returncode == 0, result.stdout + result.stderr


def test_empty_copy_parent_probe_uses_one_compound(nfs_fs):
    fs = nfs_fs
    fs.mkdir("/out")
    native = fs._native_path("/out")
    empty, count = _measured(fs, lambda: fs._client._directory_is_empty(native))
    assert empty
    assert count == 1

    sources = ["/one", "/two", "/three"]
    fs.pipe(dict.fromkeys(sources, b"payload"))
    fs.symlink("out", "/alias")
    destinations = [f"/alias{path}" for path in sources]
    fs.copy(sources, destinations)
    assert fs.cat(destinations) == dict.fromkeys(destinations, b"payload")
    assert not fs._client._directory_is_empty(native)


def test_native_constructor_scopes_paths_to_root(nfs_fs):
    from nfs4fs import _native

    payload = b"rooted native client"
    nfs_fs.pipe_file("/rooted", payload)
    client = _native.NfsClient(
        nfs_fs.host,
        root=nfs_fs._native_path("/"),
        auth="auth_sys",
        minor_version=nfs_fs._client.minor_version(),
    )
    try:
        fd = client.open("/rooted", "rb")
        try:
            assert client.read(fd, len(payload)) == payload
        finally:
            client.close(fd)
    finally:
        client.shutdown()


def test_dummy_root_option_does_not_change_nfs_facade_root(nfs_fs):
    payload = b"facade root remains authoritative"
    nfs_fs.pipe_file("/rooted", payload)
    with fsspec.filesystem(
        "nfs4",
        host=nfs_fs.host,
        root=nfs_fs._root,
        dummy_root="/this-is-only-a-local-path",
        auth="auth_sys",
        minor_version=nfs_fs._client.minor_version(),
        skip_instance_cache=True,
    ) as fs:
        assert fs.cat_file("/rooted") == payload
