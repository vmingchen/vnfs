"""Cross-cache coherence tests anchored to fsspec's local filesystem behavior."""

import errno
import gzip
import json
import multiprocessing
import threading
from pathlib import Path
from types import SimpleNamespace

import fsspec
import nfs4fs
import pytest
from fsspec.implementations.cache_metadata import CacheMetadata
from vfsi_fsspec import VfsiFileSystem, _blockcache, install_fsspec_blockcache_compat
from vfsi_fsspec._blockcache import _cache_lock


def _acquire_cache_in_child(storage, ready, acquired):
    cache = SimpleNamespace(storage=[storage])
    ready.set()
    with _cache_lock(cache):
        acquired.set()


def _read(fs, path):
    with fs.open(path, "rb", block_size=4) as file:
        return file.read()


def _persistent_fs(tmp_path):
    target = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "remote"),
        use_listings_cache=True,
        listings_expiry_time=3600,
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
    return target, cached


def test_cold_scalar_empty_cache_reopens_without_backend_metadata(
    tmp_path, monkeypatch
):
    from fsspec.core import OpenFile, OpenFiles

    target, cache = _persistent_fs(tmp_path)
    with target:
        target.pipe_file("/empty", b"")
        assert _read(cache, "/empty") == b""
        storage = tmp_path / "cache"
        with (storage / "cache").open(encoding="utf-8") as metadata:
            entry = json.load(metadata)["/empty"]
        assert entry["blocks"] is True
        assert (storage / entry["fn"]).stat().st_size == 0

        def fail_metadata(*args, **kwargs):
            pytest.fail("committed empty cache entry reopened through the backend")

        monkeypatch.setattr(target, "info", fail_metadata)
        monkeypatch.setattr(target, "_info_many", fail_metadata)
        reopened = fsspec.filesystem(
            "blockcache",
            fs=target,
            cache_storage=str(storage),
            check_files=False,
            cache_check=0,
            expiry_time=0,
            skip_instance_cache=True,
        )
        assert _read(reopened, "/empty") == b""
        entries = [OpenFile(reopened, "/empty", "rb")]
        with OpenFiles(entries, mode="rb", fs=reopened) as streams:
            assert streams[0].read() == b""
        assert not target._client._fds


@pytest.mark.parametrize("reverse_registration", [False, True])
def test_persistent_cache_registers_multiple_backend_types(
    tmp_path, reverse_registration
):
    """Both protocol adapters must retain invalidation after either import order."""
    backends = [
        type(
            name,
            (VfsiFileSystem,),
            {
                "protocol": name.lower(),
                "_native_module": nfs4fs._native,
                "_supported_backends": frozenset({"dummy"}),
            },
        )
        for name in ("FirstAdapter", "SecondAdapter")
    ]
    if reverse_registration:
        backends.reverse()
    for backend in backends:
        install_fsspec_blockcache_compat(backend)

    for index, backend in enumerate(backends):
        target = backend(
            backend="dummy",
            dummy_root=str(tmp_path / f"remote-{index}"),
            skip_instance_cache=True,
        )
        cached = fsspec.filesystem(
            "blockcache",
            fs=target,
            cache_storage=str(tmp_path / f"cache-{index}"),
            cache_check=0,
            check_files=False,
            expiry_time=0,
            skip_instance_cache=True,
        )
        try:
            target.pipe_file("/file", b"old!")
            assert _read(cached, "/file") == b"old!"
            target.pipe_file("/file", b"new!")
            assert _read(cached, "/file") == b"new!"
        finally:
            cached.clear_cache()
            target.close()


def test_blockcache_lock_is_shared_across_independent_targets(tmp_path):
    first_target, first = _persistent_fs(tmp_path)
    second_target, second = _persistent_fs(tmp_path)
    started = threading.Event()
    acquired = threading.Event()

    def contender():
        started.set()
        with _cache_lock(second):
            acquired.set()

    try:
        with _cache_lock(first):
            thread = threading.Thread(target=contender)
            thread.start()
            assert started.wait(2)
            assert not acquired.wait(0.2)
        thread.join(5)
        assert not thread.is_alive()
        assert acquired.is_set()
    finally:
        first_target.close()
        second_target.close()


def test_blockcache_lock_is_shared_across_processes(tmp_path):
    storage = str(tmp_path / "cache")
    cache = SimpleNamespace(storage=[storage])
    context = multiprocessing.get_context("spawn")
    ready = context.Event()
    acquired = context.Event()
    process = context.Process(
        target=_acquire_cache_in_child, args=(storage, ready, acquired)
    )
    try:
        with _cache_lock(cache):
            process.start()
            assert ready.wait(10)
            assert not acquired.wait(0.2)
        process.join(10)
    finally:
        if process.is_alive():
            process.terminate()
            process.join(5)
    assert process.exitcode == 0
    assert acquired.is_set()


def test_blockcache_shared_storage_reloads_independent_target_metadata(tmp_path):
    first_target, first = _persistent_fs(tmp_path)
    second_target, second = _persistent_fs(tmp_path)
    try:
        first_target.pipe_file("/file", b"old")
        assert _read(first, "/file") == b"old"
        assert _read(second, "/file") == b"old"

        first_target.pipe_file("/file", b"updated")

        assert _read(second, "/file") == b"updated"
    finally:
        first_target.close()
        second_target.close()


def test_stale_open_handle_cannot_commit_blocks_into_new_generation(tmp_path):
    first_target, first = _persistent_fs(tmp_path)
    second_target, second = _persistent_fs(tmp_path)
    try:
        first_target.pipe_file("/file", b"original")
        handle = first.open("/file", "rb", block_size=4)
        assert handle.read(4) == b"orig"

        second_target.pipe_file("/file", b"replacement")
        assert _read(second, "/file") == b"replacement"
        handle.close()

        assert _read(first, "/file") == b"replacement"
    finally:
        first_target.close()
        second_target.close()


def test_local_new_opens_observe_same_filesystem_mutations(tmp_path):
    """Document the LocalFileSystem behavior used as the parity oracle."""
    fs = fsspec.filesystem("file", skip_instance_cache=True)
    original = str(tmp_path / "local-original")
    moved = str(tmp_path / "local-moved")

    fs.pipe_file(original, b"old")
    assert _read(fs, original) == b"old"
    fs.pipe_file(original, b"new-value")
    assert _read(fs, original) == b"new-value"

    fs.mv(original, moved)
    with pytest.raises(FileNotFoundError):
        _read(fs, original)
    assert _read(fs, moved) == b"new-value"

    fs.rm(moved)
    with pytest.raises(FileNotFoundError):
        _read(fs, moved)


def test_blockcache_new_open_observes_same_target_overwrite_and_fresh_listing(
    tmp_path,
):
    target, cached = _persistent_fs(tmp_path)
    try:
        target.pipe_file("/file", b"old")
        assert _read(cached, "/file") == b"old"
        assert target.ls("/")[0]["size"] == 3

        cached.pipe_file("/file", b"new-value")

        assert target.ls("/")[0]["size"] == 9
        assert _read(cached, "/file") == b"new-value"
    finally:
        cached.clear_cache()
        target.close()


@pytest.mark.parametrize("route", ["scalar", "text", "grouped"])
def test_cold_persistent_cache_allows_reads_smaller_than_fixed_block(tmp_path, route):
    from fsspec.core import OpenFile, OpenFiles

    target, cache = _persistent_fs(tmp_path)
    with target:
        target.block_size = 8
        target.pipe({"/first": b"\naaaabbbbcccc", "/second": b"dddddddd"})
        target.read_all_max_total_bytes = 2
        if route == "text":
            with OpenFile(cache, "/first", "rt") as reader:
                assert next(reader) == "\n"
                assert reader.read(1) == "a"
                assert reader.buffer.cache.blocksize == 8
                assert not reader.buffer.cache.blocks
        elif route == "grouped":
            entries = [OpenFile(cache, path, "rb") for path in ["/first", "/second"]]
            with OpenFiles(entries, mode="rb", fs=cache) as files:
                for reader, expected in zip(files, [b"\na", b"dd"]):
                    assert reader.read(2) == expected
                    assert reader.cache.blocksize == 8
                    assert not reader.cache.blocks
        else:
            with cache.open("/first", "rb", block_size=8) as reader:
                with pytest.raises(OSError) as rejected:
                    reader.read(3)
                assert rejected.value.errno == errno.EFBIG
                assert reader.tell() == 0
                assert reader.read(2) == b"\na"
                assert reader.cache.blocksize == 8
                assert not reader.cache.blocks
        assert not target._client._fds


def test_bounded_persistent_read_keeps_warm_bytes_and_unfilled_blocks(tmp_path):
    target, cache = _persistent_fs(tmp_path)
    with target:
        target.pipe_file("/file", b"abcdefghijkl")
        with cache.open("/file", "rb", block_size=4) as reader:
            assert reader.read(4) == b"abcd"
            assert reader.cache.blocks == {0}
            (tmp_path / "remote" / "file").write_bytes(b"ABCDEFGHIJKL")
            target.read_all_max_total_bytes = 2
            reader.seek(3)
            assert reader.read(2) == b"dE"
            assert reader.cache.blocks == {0}
        cache.load_cache()
        assert cache._metadata.cached_files[-1]["/file"]["blocks"] == {0}


def test_blockcache_new_open_observes_wrapper_delete_and_fresh_listing(tmp_path):
    target, cached = _persistent_fs(tmp_path)
    try:
        target.pipe_file("/file", b"old")
        assert _read(cached, "/file") == b"old"
        target.ls("/")

        cached.rm("/file")

        assert target.ls("/") == []
        with pytest.raises(FileNotFoundError):
            _read(cached, "/file")
    finally:
        cached.clear_cache()
        target.close()


def test_blockcache_new_open_observes_wrapper_rename(tmp_path):
    target, cached = _persistent_fs(tmp_path)
    try:
        target.pipe_file("/source", b"contents")
        assert _read(cached, "/source") == b"contents"
        target.ls("/")

        cached.mv("/source", "/destination")

        assert target.ls("/", detail=False) == ["nfs4:///destination"]
        with pytest.raises(FileNotFoundError):
            _read(cached, "/source")
        assert _read(cached, "/destination") == b"contents"
    finally:
        cached.clear_cache()
        target.close()


@pytest.mark.parametrize("backend", ["dummy_fs", "nfs_fs"])
@pytest.mark.parametrize("mutation", ["unlink", "rename", "replace"])
def test_namespace_change_invalidates_cache_through_intermediate_symlink(
    request, tmp_path, backend, mutation
):
    target = request.getfixturevalue(backend)
    target.makedirs("/data/sub")
    target.makedirs("/next/sub")
    target.pipe_file("/data/sub/value", b"old")
    target.pipe_file("/next/sub/value", b"new value")
    target.pipe_file("/next/sub/extra", b"new entry")
    target.symlink("data", "/middle")
    target.symlink("middle", "/public")
    target.symlink("next", "/replacement")
    target.dircache.use_listings_cache = True

    options = dict(
        fs=target,
        cache_storage=str(tmp_path / "cache"),
        cache_check=0,
        check_files=False,
        expiry_time=0,
        skip_instance_cache=True,
    )
    cache = fsspec.filesystem("blockcache", **options)
    path = "/public/sub/value"
    assert _read(cache, "/data/sub/value") == b"old"
    assert _read(cache, path) == b"old"
    assert len(target.ls("/data/sub", detail=False)) == 1
    assert len(target.ls("/public/sub", detail=False)) == 1
    with cache.open(path, "rb", block_size=4) as held:
        if mutation == "unlink":
            target.rm_file("/middle")
        elif mutation == "rename":
            target.mv("/middle", "/moved")
        else:
            target.mv(["/replacement"], ["/middle"])

        assert "/data/sub" in target.dircache
        assert "/public/sub" not in target.dircache
        cache.load_cache()
        direct = cache._metadata.cached_files[-1]["/data/sub/value"]
        assert direct[_blockcache._CACHE_FORMAT_KEY] == _blockcache._CACHE_FORMAT
        reopened = fsspec.filesystem("blockcache", **options)
        if mutation == "replace":
            assert len(target.ls("/public/sub", detail=False)) == 2
            assert _read(cache, path) == b"new value"
            assert _read(reopened, path) == b"new value"
        else:
            with pytest.raises(FileNotFoundError):
                target.ls("/public/sub")
            for wrapper in (cache, reopened):
                with pytest.raises(FileNotFoundError):
                    _read(wrapper, path)
        assert held.read() == b"old"
    assert not target._client._fds


def test_regular_write_does_not_probe_unrelated_cached_leaves(tmp_path, monkeypatch):
    target, cache = _persistent_fs(tmp_path)
    with target:
        target.mkdir("/warm")
        warm_paths = {"/warm/first", "/warm/second"}
        target.pipe({path: b"cached" for path in warm_paths})
        for path in warm_paths:
            assert _read(cache, path) == b"cached"

        lstat_many = target._client.lstat_many
        probed = set()

        def record(paths):
            probed.update(paths)
            return lstat_many(paths)

        monkeypatch.setattr(target._client, "lstat_many", record)
        target.pipe_file("/updated", b"replacement")
        assert not probed.intersection(warm_paths)


def test_blockcache_recursive_delete_invalidates_cached_descendants(tmp_path):
    target, cached = _persistent_fs(tmp_path)
    try:
        target.makedirs("/tree/child", exist_ok=True)
        target.pipe({"/tree/top": b"top", "/tree/child/nested": b"nested"})
        assert _read(cached, "/tree/top") == b"top"
        assert _read(cached, "/tree/child/nested") == b"nested"

        cached.rm("/tree", recursive=True)

        with pytest.raises(FileNotFoundError):
            _read(cached, "/tree/top")
        with pytest.raises(FileNotFoundError):
            _read(cached, "/tree/child/nested")
    finally:
        cached.clear_cache()
        target.close()


def test_mutation_invalidates_every_registered_blockcache_wrapper(tmp_path):
    target, first = _persistent_fs(tmp_path)
    second = fsspec.filesystem(
        "blockcache",
        fs=target,
        cache_storage=str(tmp_path / "second-cache"),
        cache_check=0,
        check_files=False,
        expiry_time=0,
        skip_instance_cache=True,
    )
    try:
        target.pipe_file("/file", b"old")
        assert _read(first, "/file") == b"old"
        assert _read(second, "/file") == b"old"

        target.pipe_file("/file", b"new")

        assert _read(first, "/file") == b"new"
        assert _read(second, "/file") == b"new"
    finally:
        first.clear_cache()
        second.clear_cache()
        target.close()


def test_invalid_generation_is_persisted_for_a_reconstructed_wrapper(tmp_path):
    target, cached = _persistent_fs(tmp_path)
    storage = str(tmp_path / "cache")
    try:
        target.pipe_file("/file", b"old")
        assert _read(cached, "/file") == b"old"

        target.pipe_file("/file", b"new")
        reconstructed = fsspec.filesystem(
            "blockcache",
            fs=target,
            cache_storage=storage,
            cache_check=0,
            check_files=False,
            expiry_time=0,
            skip_instance_cache=True,
        )
        assert _read(reconstructed, "/file") == b"new"
    finally:
        cached.clear_cache()
        target.close()


def test_blockcache_new_open_observes_update_mode_write(tmp_path):
    target, cached = _persistent_fs(tmp_path)
    try:
        target.pipe_file("/file", b"abcdefgh")
        assert _read(cached, "/file") == b"abcdefgh"

        with target.open("/file", "r+b", cache_type="none") as file:
            file.write(b"WXYZ")

        assert _read(cached, "/file") == b"WXYZefgh"
    finally:
        cached.clear_cache()
        target.close()


def test_external_mutation_requires_persistent_cache_invalidation(tmp_path):
    target, cached = _persistent_fs(tmp_path)
    external = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "remote"),
        skip_instance_cache=True,
    )
    try:
        target.pipe_file("/file", b"old")
        assert _read(cached, "/file") == b"old"

        external.pipe_file("/file", b"external")

        # fsspec's invalidate_cache() concerns directory listings. Persistent
        # file data has its own explicit eviction API.
        assert "/file" in cached._metadata.cached_files[-1]
        cached.invalidate_cache("/file")
        assert "/file" in cached._metadata.cached_files[-1]
        cached.pop_from_cache("/file")
        assert _read(cached, "/file") == b"external"
    finally:
        cached.clear_cache()
        external.close()
        target.close()


def test_existing_per_open_cache_keeps_its_buffered_blocks(tmp_path):
    target, cached = _persistent_fs(tmp_path)
    try:
        target.pipe_file("/file", b"abcdefgh")
        with cached.open("/file", "rb", block_size=4) as existing:
            assert existing.read(2) == b"ab"
            target.pipe_file("/file", b"12345678")

            existing.seek(0)
            assert existing.read(4) == b"abcd"
            assert _read(cached, "/file") == b"12345678"
    finally:
        cached.clear_cache()
        target.close()


def test_plain_per_open_cache_does_not_poison_fresh_handles_or_dircache(tmp_path):
    target = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "plain-remote"),
        use_listings_cache=True,
        listings_expiry_time=3600,
        skip_instance_cache=True,
    )
    try:
        target.pipe_file("/file", b"abcdefgh")
        with target.open("/file", "rb", block_size=4, cache_type="blockcache") as old:
            assert old.read(2) == b"ab"
            assert target.ls("/")[0]["size"] == 8

            target.pipe_file("/file", b"new-value")

            old.seek(0)
            assert old.read(4) == b"abcd"
            assert target.ls("/")[0]["size"] == 9
            assert _read(target, "/file") == b"new-value"
    finally:
        target.close()


def test_cache_expiry_refreshes_shared_metadata_and_preserves_lock(tmp_path):
    first_target, first = _persistent_fs(tmp_path)
    second_target, second = _persistent_fs(tmp_path)
    storage = tmp_path / "cache"
    lock = storage / ".vfsi-cache.lock"
    try:
        first_target.pipe_file("/file", b"cached!")
        assert _read(first, "/file") == b"cached!"
        detail = first._metadata.cached_files[-1]["/file"]
        backing = storage / detail["fn"]
        lock_inode = lock.stat().st_ino

        assert "/file" not in second._metadata.cached_files[-1]
        second.clear_expired_cache(expiry_time=3600)
        assert backing.read_bytes() == b"cached!"
        assert lock.stat().st_ino == lock_inode

        second.clear_expired_cache(expiry_time=-1)
        assert not backing.exists()
        first.load_cache()
        assert "/file" not in first._metadata.cached_files[-1]
        assert lock.stat().st_ino == lock_inode
    finally:
        first_target.close()
        second_target.close()


@pytest.mark.parametrize("published", [False, True])
def test_interrupted_expiry_rotation_only_retires_replaced_backing(
    tmp_path, monkeypatch, published
):
    target, cached = _persistent_fs(tmp_path)
    try:
        target.pipe_file("/data", b"old-data")
        storage = Path(cached.storage[-1])
        metadata_path = storage / "cache"
        real_replace = _blockcache.os.replace
        interrupted = KeyboardInterrupt("expiry metadata publication cancelled")

        def interrupt_replace(source, destination):
            assert Path(destination) == metadata_path
            if published:
                real_replace(source, destination)
            raise interrupted

        with cached.open("/data", "rb", block_size=4) as first:
            assert first.read(4) == b"old-"
            metadata = json.loads(metadata_path.read_text(encoding="utf-8"))
            old_backing = storage / metadata["/data"]["fn"]
            metadata["/data"]["time"] -= 120
            metadata_path.write_text(json.dumps(metadata), encoding="utf-8")
            cached.expiry = 60
            names_before = set(storage.iterdir())
            replacement = tmp_path / "remote" / "replacement"
            replacement.write_bytes(b"new-data")
            real_replace(replacement, tmp_path / "remote" / "data")

            with monkeypatch.context() as patch:
                patch.setattr(_blockcache.os, "replace", interrupt_replace)
                with pytest.raises(KeyboardInterrupt) as caught:
                    cached.open("/data", "rb", block_size=4)
            assert caught.value is interrupted
            if published:
                recorded = json.loads(metadata_path.read_text(encoding="utf-8"))
                new_backing = storage / recorded["/data"]["fn"]
                assert new_backing != old_backing
                assert set(storage.iterdir()) == (names_before - {old_backing}) | {
                    new_backing
                }
            else:
                assert set(storage.iterdir()) == names_before
                assert old_backing.is_file()
            assert first.read() == b"data"
            first.seek(0)
            assert first.read() == b"old-data"
            assert _read(cached, "/data") == b"new-data"
        assert not old_backing.exists()
        assert not target._client._fds
    finally:
        target.close()


def test_clear_cache_keeps_shared_lock_and_open_reader(tmp_path):
    target, cached = _persistent_fs(tmp_path)
    storage = tmp_path / "cache"
    try:
        target.pipe_file("/file", b"abcdefgh")
        with cached.open("/file", "rb", block_size=4) as file:
            assert file.read(4) == b"abcd"
            lock = storage / ".vfsi-cache.lock"
            lock_inode = lock.stat().st_ino

            cached.clear_cache()
            assert list(storage.iterdir()) == [lock]
            assert lock.stat().st_ino == lock_inode
            assert file.read(4) == b"efgh"

        assert "/file" not in cached._metadata.cached_files[-1]
    finally:
        target.close()


def test_simplecache_clear_removes_same_name_entries(tmp_path):
    target, _ = _persistent_fs(tmp_path)
    storage = tmp_path / "simple"
    cached = fsspec.filesystem(
        "simplecache",
        fs=target,
        cache_storage=str(storage),
        same_names=True,
        skip_instance_cache=True,
    )
    name = ".vfsi-cache.lock"
    try:
        target.pipe_file("/" + name, b"ordinary data")
        assert _read(cached, "/" + name) == b"ordinary data"
        assert (storage / name).read_bytes() == b"ordinary data"

        cached.clear_cache()
        assert not (storage / name).exists()
    finally:
        target.close()


@pytest.mark.parametrize("target_by_protocol", [False, True])
def test_blockcache_uses_json_on_initial_load_and_reload(
    tmp_path, monkeypatch, target_by_protocol
):
    target, cached = _persistent_fs(tmp_path)
    storage = tmp_path / "cache"
    try:
        target.pipe_file("/file", b"abcdefgh")
        with cached.open("/file", "rb", block_size=4) as file:
            assert file.read(4) == b"abcd"

        def reject_upstream_loader(*args):
            pytest.fail("VFSI cache invoked fsspec's metadata loader")

        monkeypatch.setattr(CacheMetadata, "_load", reject_upstream_loader)
        target_args = (
            {
                "target_protocol": "nfs4",
                "target_options": {
                    "backend": "dummy",
                    "dummy_root": str(tmp_path / "remote"),
                    "skip_instance_cache": True,
                },
            }
            if target_by_protocol
            else {"fs": target}
        )
        reopened = fsspec.filesystem(
            "blockcache",
            cache_storage=str(storage),
            skip_instance_cache=True,
            **target_args,
        )
        try:
            assert reopened._metadata.cached_files[-1]["/file"]["blocks"] == {0}
            metadata = storage / "cache"
            for invalid in (
                "invalid JSON\n",
                "[]",
                '{"/file":null}',
                '{"/file":{"blocks":[[]]}}',
                '{"/file":{"blocks":[[]]},"/other":null}',
            ):
                metadata.write_text(invalid, encoding="utf-8")
                with pytest.raises(ValueError, match="Invalid JSON metadata") as error:
                    reopened.load_cache()
                assert str(metadata) in str(error.value)
        finally:
            if target_by_protocol:
                reopened.fs.close()
    finally:
        target.close()


def test_complete_scalar_cache_checks_source_identity_once(tmp_path, monkeypatch):
    target, cached = _persistent_fs(tmp_path)
    try:
        target.pipe_file("/file", b"cached!")
        assert _read(cached, "/file") == b"cached!"
        cached.check_files = True
        checks = []
        ukey = target.ukey

        def record(path):
            checks.append(path)
            return ukey(path)

        monkeypatch.setattr(target, "ukey", record)
        assert _read(cached, "/file") == b"cached!"
        assert checks == ["/file"]
    finally:
        target.close()


def test_warm_cached_reads_write_metadata_only_when_coverage_changes(
    tmp_path, monkeypatch
):
    from fsspec.core import OpenFile

    target, cached = _persistent_fs(tmp_path)
    try:
        target.pipe_file("/file", b"abcdefgh")
        with cached.open("/file", "rb", block_size=4) as file:
            assert file.read(4) == b"abcd"

        writes = []
        save = cached._metadata._save

        def record(*args, **kwargs):
            writes.append(True)
            return save(*args, **kwargs)

        loads = []
        load = cached._metadata.load

        def record_load():
            loads.append(True)
            return load()

        monkeypatch.setattr(cached._metadata, "_save", record)
        monkeypatch.setattr(cached._metadata, "load", record_load)
        with cached.open("/file", "rb", block_size=4) as file:
            assert file.read(4) == b"abcd"
            loads.clear()
        assert writes == []
        assert loads == []

        with cached.open("/file", "rb", block_size=4) as file:
            file.seek(4)
            assert file.read(4) == b"efgh"
        assert writes == [True]
        assert cached._metadata.cached_files[-1]["/file"]["blocks"] is True

        with cached.open_many([OpenFile(cached, "/file", mode="rb")])[0] as file:
            assert file.read() == b"abcdefgh"
        assert writes == [True]
    finally:
        target.close()


def test_group_close_publishes_current_generations_in_one_write(tmp_path, monkeypatch):
    from fsspec.core import OpenFile, OpenFiles

    target, cached = _persistent_fs(tmp_path)
    paths = ["/complete", "/partial", "/retired"]
    with target:
        target.block_size = 4
        target.pipe(dict.fromkeys(paths, b"abcdefgh"))
        entries = [OpenFile(cached, path, "rb") for path in paths]
        with OpenFiles(entries, mode="rb", fs=cached) as readers:
            assert readers[0].read() == b"abcdefgh"
            assert readers[1].read(4) == b"abcd"
            assert readers[2].read() == b"abcdefgh"

            cached.pop_from_cache("/retired")
            with cached.open("/retired", "rb", block_size=4):
                pass

            saves = []
            save = cached._metadata._save

            def record(records, filename):
                saves.append(filename)
                return save(records, filename)

            monkeypatch.setattr(cached._metadata, "_save", record)

        metadata = tmp_path / "cache" / "cache"
        assert saves == [str(metadata)]
        records = json.loads(metadata.read_text(encoding="utf-8"))
        assert records["/complete"]["blocks"] is True
        assert records["/partial"]["blocks"] == [0]
        assert records["/retired"]["blocks"] == []
        assert all(reader.closed for reader in readers)
        assert not target._client._fds


def test_cache_metadata_streams_entries_with_large_block_lists(tmp_path, monkeypatch):
    small = {"blocks": [0, 2]}
    large = {"blocks": list(range(_blockcache._MAX_FAST_JSON_BLOCKS + 1))}
    records = {"/small": small, "/large": large, "/complete": {"blocks": True}}
    encoded_whole = []

    class RecordingEncoder(json.JSONEncoder):
        def encode(self, value):
            encoded_whole.append(value)
            return super().encode(value)

    monkeypatch.setattr(_blockcache.json, "JSONEncoder", RecordingEncoder)
    filename = tmp_path / "cache"
    _blockcache._save_json_metadata(records, str(filename))

    assert json.loads(filename.read_text(encoding="utf-8")) == records
    assert any(value is small for value in encoded_whole)
    assert all(value is not large for value in encoded_whole)


def test_cache_metadata_replace_failure_cleans_up_temporary_file(tmp_path, monkeypatch):
    import errno

    filename = tmp_path / "cache"
    filename.write_text('{"old": {}}', encoding="utf-8")
    failure = OSError(errno.ENOSPC, "metadata rename failed")

    def fail_replace(source, destination):
        assert list(tmp_path.glob("cache-*")) == [Path(source)]
        assert Path(destination) == filename
        raise failure

    monkeypatch.setattr(_blockcache.os, "replace", fail_replace)
    for _ in range(2):
        with pytest.raises(OSError) as error:
            _blockcache._save_json_metadata({"new": {}}, str(filename))
        assert error.value is failure
        assert list(tmp_path.iterdir()) == [filename]
        assert json.loads(filename.read_text(encoding="utf-8")) == {"old": {}}


@pytest.mark.parametrize("published", [False, True])
def test_cold_scalar_cache_open_cleans_only_unpublished_backing(
    tmp_path, monkeypatch, published
):
    target, cache = _persistent_fs(tmp_path)
    try:
        target.pipe_file("/existing", b"existing data")
        target.pipe_file("/new", b"new data")
        assert _read(cache, "/existing") == b"existing data"
        storage = Path(cache.storage[-1])
        metadata_path = storage / "cache"
        metadata_before = json.loads(metadata_path.read_text(encoding="utf-8"))
        names_before = set(storage.iterdir())
        backing = storage / cache._mapper("/new")
        real_replace = _blockcache.os.replace
        failure = OSError(errno.ENOSPC, "cache metadata publication failed")

        def fail_replace(source, destination):
            assert Path(destination) == metadata_path
            assert backing.is_file()
            if published:
                real_replace(source, destination)
            raise failure

        with monkeypatch.context() as patch:
            patch.setattr(_blockcache.os, "replace", fail_replace)
            with pytest.raises(OSError) as error:
                cache.open("/new", "rb", block_size=4)
        assert error.value is failure
        assert not target._client._fds
        metadata = json.loads(metadata_path.read_text(encoding="utf-8"))
        assert metadata["/existing"] == metadata_before["/existing"]
        if published:
            assert metadata["/new"]["fn"] == backing.name
            assert set(storage.iterdir()) == names_before | {backing}
        else:
            assert metadata == metadata_before
            assert "/new" not in cache._metadata.cached_files[-1]
            assert set(storage.iterdir()) == names_before

        assert _read(cache, "/new") == b"new data"
        assert _read(cache, "/existing") == b"existing data"
        metadata = json.loads(metadata_path.read_text(encoding="utf-8"))
        recovered_backing = storage / metadata["/new"]["fn"]
        assert set(storage.iterdir()) == names_before | {recovered_backing}
    finally:
        target.close()


def test_failed_scalar_cache_setup_releases_mmap_after_close_cancellation(
    tmp_path, monkeypatch
):
    target, cache = _persistent_fs(tmp_path)
    try:
        target.pipe_file("/data", b"data" * 2048)
        storage = Path(cache.storage[-1])
        names_before = set(storage.iterdir())
        pool = target._client
        make_mmap = _blockcache.MMapCache._makefile
        maps = []
        failure = OSError(errno.ENOSPC, "cache metadata publication failed")
        interrupted = KeyboardInterrupt("native close cancelled")

        def capture_mmap(cache):
            mmap = make_mmap(cache)
            maps.append(mmap)
            return mmap

        def fail_replace(source, destination):
            assert Path(destination) == storage / "cache"
            raise failure

        def interrupt_close(owner, tokens, **kwargs):
            raise interrupted

        with monkeypatch.context() as patch:
            patch.setattr(_blockcache.MMapCache, "_makefile", capture_mmap)
            patch.setattr(_blockcache.os, "replace", fail_replace)
            patch.setattr(pool, "_close_live_tokens", interrupt_close)
            with pytest.raises(OSError) as caught:
                cache.open("/data", "rb", block_size=4)
            assert caught.value is failure
            assert caught.value.__cause__ is interrupted
            (mapped,) = maps
            assert mapped.closed
            assert set(storage.iterdir()) == names_before
            assert len(pool._fds) == 1 and set(pool._deferred_close) == set(pool._fds)
        assert target.exists("/data")
        assert not pool._fds and not pool._deferred_close
        assert _read(cache, "/data") == b"data" * 2048
    finally:
        target.close()


def test_explicit_blockcache_save_preserves_replacement_generation(tmp_path):
    first_target, first = _persistent_fs(tmp_path)
    second_target, second = _persistent_fs(tmp_path)
    try:
        first_target.pipe_file("/file", b"old1old2")
        assert _read(first, "/file") == b"old1old2"
        second_target.pipe_file("/file", b"new1new2")
        with second.open("/file", "rb", block_size=4) as file:
            assert file.read(1) == b"n"
        replacement = second._metadata.cached_files[-1]["/file"].copy()
        assert replacement["blocks"] == {0}

        first.save_cache()
        second.load_cache()
        assert second._metadata.cached_files[-1]["/file"] == replacement
        assert _read(second, "/file") == b"new1new2"
    finally:
        first_target.close()
        second_target.close()


def test_explicit_blockcache_save_publishes_current_open_read_progress(tmp_path):
    first_target, first = _persistent_fs(tmp_path)
    second_target, second = _persistent_fs(tmp_path)
    try:
        first_target.pipe_file("/file", b"one1two2")
        with first.open("/file", "rb", block_size=4) as file:
            assert file.read(1) == b"o"
            first.save_cache()
            second.load_cache()
            assert second._metadata.cached_files[-1]["/file"]["blocks"] == {0}
            assert file.read() == b"ne1two2"
            first.save_cache()
            second.load_cache()
            assert second._metadata.cached_files[-1]["/file"]["blocks"] == {0, 1}
    finally:
        first_target.close()
        second_target.close()


def test_persistent_reader_retries_cache_close_after_native_close(
    tmp_path, monkeypatch
):
    target, cached = _persistent_fs(tmp_path)
    try:
        target.pipe_file("/file", b"cache contents")
        file = cached.open("/file", "rb", block_size=4)
        assert file.read(1) == b"c"
        original_close = file.cache.close
        attempts = []

        def close_once():
            attempts.append(None)
            if len(attempts) == 1:
                raise OSError("injected mmap close error")
            original_close()

        monkeypatch.setattr(file.cache, "close", close_once)
        with pytest.raises(OSError, match="injected mmap close error"):
            file.close()
        assert file.closed
        assert not target._client._fds
        file.close()
        assert len(attempts) == 2
        assert file.cache is None
    finally:
        target.close()


@pytest.mark.parametrize("mode", ["rb+", "r+b"])
@pytest.mark.parametrize("grouped", [False, True])
def test_update_open_writes_remote_and_invalidates_complete_cache(
    tmp_path, mode, grouped
):
    from fsspec.core import OpenFile, OpenFiles

    target, cached = _persistent_fs(tmp_path)
    try:
        target.pipe_file("/file", b"original")
        assert _read(cached, "/file") == b"original"
        if grouped:
            entry = OpenFile(cached, "/file", mode=mode)
            with OpenFiles([entry], mode=mode, fs=cached) as files:
                assert files[0].write(b"changed!") == 8
        else:
            with cached.open("/file", mode) as file:
                assert file.write(b"changed!") == 8
        assert target.cat_file("/file") == b"changed!"
        assert _read(cached, "/file") == b"changed!"
        assert not target._client._fds
    finally:
        target.close()


@pytest.mark.parametrize("owner", ["target", "cache"])
@pytest.mark.parametrize("warm", [False, True])
@pytest.mark.parametrize("read_through_cache", [False, True])
def test_cached_mixed_transaction_group_preserves_staging_and_read_budget(
    tmp_path, owner, warm, read_through_cache
):
    from fsspec.core import OpenFile, OpenFiles

    target, cached = _persistent_fs(tmp_path)
    try:
        fs = target if owner == "target" else cached
        target.read_all_max_total_bytes = 64
        encoded = gzip.compress(b"z" * 4096)
        target.pipe_file("/read.gz", encoded)
        if warm:
            assert _read(cached, "/read.gz") == encoded
        with fs.transaction:
            reader_fs = cached if read_through_cache else target
            entries = [
                OpenFile(cached, "/staged", "wb"),
                OpenFile(reader_fs, "/read.gz", "rb", compression="gzip"),
            ]
            with OpenFiles(entries, mode="wb", fs=cached) as (writer, reader):
                assert writer.write(b"commit") == 6
                with pytest.raises(OSError) as caught:
                    reader.read()
                assert caught.value.errno == errno.EFBIG
                assert reader.read(4) == b"zzzz"
                assert not target.exists("/staged")
            assert not target.exists("/staged")
        assert target.cat_file("/staged") == b"commit"
        assert not target._client._fds
    finally:
        target.close()


@pytest.mark.parametrize("owner", ["target", "cache"])
def test_cached_transaction_group_failure_removes_only_its_writers(tmp_path, owner):
    from fsspec.core import OpenFile

    target, cached = _persistent_fs(tmp_path)
    try:
        fs = target if owner == "target" else cached
        with fs.transaction as transaction:
            with fs.open("/earlier", "wb") as file:
                file.write(b"keep")
            queue = transaction.files
            with pytest.raises(FileNotFoundError):
                cached.open_many(
                    [
                        OpenFile(cached, "/unopened", "wb"),
                        OpenFile(cached, "/missing", "rb"),
                    ]
                )
            assert transaction.files is queue
            assert [file.path for file in transaction.files] == ["/earlier"]
            assert not target.exists("/unopened")
            assert not target.exists("/earlier")
        assert target.cat_file("/earlier") == b"keep"
        assert not target.exists("/unopened")
        assert not target._client._fds
    finally:
        target.close()


@pytest.mark.parametrize("owner", ["target", "cache"])
def test_cached_transaction_group_cancellation_rolls_back_custom_entry(tmp_path, owner):
    from fsspec.core import OpenFile, OpenFiles

    target, cached = _persistent_fs(tmp_path)
    entered = []

    class CustomOpenFile(OpenFile):
        def __enter__(self):
            entered.append(self.path)
            return super().__enter__()

    cancel = KeyboardInterrupt("cancel staged writes")
    try:
        fs = target if owner == "target" else cached
        with pytest.raises(KeyboardInterrupt) as caught:
            with fs.transaction as transaction:
                with cached.open("/scalar", "wb") as file:
                    assert file.write(b"scalar") == 6
                entry = CustomOpenFile(cached, "/grouped", mode="wb")
                with OpenFiles([entry], mode="wb", fs=cached) as (file,):
                    assert file.write(b"grouped") == 7
                assert entered == ["/grouped"]
                assert [file.path for file in transaction.files] == [
                    "/scalar",
                    "/grouped",
                ]
                assert not target.exists("/scalar")
                assert not target.exists("/grouped")
                raise cancel
        assert caught.value is cancel
        assert not target.exists("/scalar")
        assert not target.exists("/grouped")
        assert not target._client._fds
    finally:
        target.close()


def test_cached_transaction_group_failure_clears_both_active_owners(tmp_path):
    from fsspec.core import OpenFile

    target, cached = _persistent_fs(tmp_path)
    try:
        with target.transaction as target_transaction:
            with target.open("/prior", "wb") as file:
                file.write(b"target")
            with cached.transaction as cache_transaction:
                with cached.open("/cache-prior", "wb") as file:
                    file.write(b"cache")
                with pytest.raises(FileNotFoundError):
                    cached.open_many(
                        [
                            OpenFile(target, "/prior", "ab"),
                            OpenFile(cached, "/cache-prior", "ab"),
                            OpenFile(cached, "/missing", "rb"),
                        ]
                    )
                assert [(f.path, f.mode) for f in target_transaction.files] == [
                    ("/prior", "wb")
                ]
                assert [(f.path, f.mode) for f in cache_transaction.files] == [
                    ("/cache-prior", "wb")
                ]
        assert target.cat_file("/prior") == b"target"
        assert target.cat_file("/cache-prior") == b"cache"
        assert not target._client._fds
    finally:
        target.close()


@pytest.mark.parametrize("explicit_start", [False, True])
def test_cache_transaction_publication_failure_releases_stages_and_owner(
    tmp_path, explicit_start
):
    from contextlib import ExitStack

    from fsspec.core import OpenFile, OpenFiles

    target, cached = _persistent_fs(tmp_path)
    try:
        target.mkdir("/directory")
        target.pipe_file("/sibling", b"original")
        assert _read(cached, "/sibling") == b"original"
        with pytest.raises(IsADirectoryError) as caught, ExitStack() as stack:
            if explicit_start:
                transaction = cached.start_transaction()
                stack.callback(cached.end_transaction)
            else:
                transaction = stack.enter_context(cached.transaction)
            entries = [
                OpenFile(cached, "/directory", "wb"),
                OpenFile(cached, "/sibling", "wb"),
                OpenFile(cached, "/unpublished", "xb"),
            ]
            with OpenFiles(entries, mode="wb", fs=cached) as files:
                for file in files:
                    file.write(b"staged")
            assert target.cat_file("/sibling") == b"original"
            assert not target.exists("/unpublished")
        assert caught.value.filename == "/directory"
        assert target.isdir("/directory")
        assert not target.exists("/unpublished")
        assert not list((tmp_path / "remote").glob(".nfs4fs-txn-*"))
        assert all(file._spool.closed for file in files)
        assert not transaction.files
        assert not cached._intrans
        assert not target._intrans
        assert not target._client._fds
        # The dummy rename batch can publish its healthy sibling even when
        # another rename fails. The cache must expose the published bytes.
        assert target.cat_file("/sibling") == b"staged"
        assert _read(cached, "/sibling") == b"staged"
        with cached.open("/later", "wb") as file:
            file.write(b"visible")
        assert target.cat_file("/later") == b"visible"
    finally:
        target.close()


def test_cache_transaction_rejects_aliasing_append_before_publication(tmp_path):
    target, cached = _persistent_fs(tmp_path)
    try:
        target.mkdir("/real")
        target.symlink("real", "/alias")
        target.pipe_file("/real/data", b"original")
        assert _read(cached, "/alias/data") == b"original"
        with pytest.raises(ValueError, match="transactional append requires"):
            with cached.transaction:
                with cached.open("/real/data", "wb") as file:
                    file.write(b"replacement")
                with cached.open("/alias/data", "ab") as file:
                    file.write(b"appended")
        assert _read(cached, "/alias/data") == b"original"
        assert target.cat_file("/real/data") == b"original"
        assert not list((tmp_path / "remote" / "real").glob(".nfs4fs-txn-*"))
    finally:
        target.close()


def test_cache_transaction_preserves_independent_cache_policies(tmp_path):
    from fsspec.implementations.cached import CachingFileSystem
    from fsspec.transaction import Transaction

    class CustomTransaction(Transaction):
        pass

    class CustomCache(CachingFileSystem):
        transaction_type = CustomTransaction

    class CustomOpenCache(CachingFileSystem):
        def open(self, *args, **kwargs):
            return super().open(*args, **kwargs)

    target, _ = _persistent_fs(tmp_path)
    try:
        custom = CustomCache(
            fs=target,
            cache_storage=str(tmp_path / "custom"),
            skip_instance_cache=True,
        )
        assert type(custom.transaction) is CustomTransaction
        assert type(custom.start_transaction()) is CustomTransaction
        custom.end_transaction()
        custom_open = CustomOpenCache(
            fs=target,
            cache_storage=str(tmp_path / "custom-open"),
            skip_instance_cache=True,
        )
        assert type(custom_open.transaction) is Transaction
        for protocol in ("filecache", "simplecache"):
            wrapper = fsspec.filesystem(
                protocol,
                fs=target,
                cache_storage=str(tmp_path / protocol),
                skip_instance_cache=True,
            )
            assert type(wrapper.transaction) is type(wrapper).transaction_type
        local = fsspec.filesystem(
            "blockcache",
            target_protocol="file",
            cache_storage=str(tmp_path / "local-cache"),
            skip_instance_cache=True,
        )
        assert type(local.transaction) is Transaction
    finally:
        target.close()


@pytest.mark.parametrize(
    ("mode", "codec"), [("rb", None), ("rt", None), ("rb", "gzip")]
)
@pytest.mark.parametrize("body_fails", [False, True])
def test_cached_open_files_exit_preserves_primary_and_defers_close(
    tmp_path, monkeypatch, mode, codec, body_fails
):
    from fsspec.core import OpenFile, OpenFiles

    target, cached = _persistent_fs(tmp_path)
    try:
        payload = b"payload"
        content = gzip.compress(payload) if codec else payload
        paths = ["/first", "/second"]
        target.pipe({path: content for path in paths})
        entries = [
            OpenFile(cached, path, mode=mode, compression=codec) for path in paths
        ]
        context = OpenFiles(entries, mode=mode, fs=cached)
        pool = target._client
        primary = RuntimeError("context body failed")
        cleanup = OSError(errno.EIO, "native close failed")

        def fail_close(owner, tokens, **kwargs):
            raise cleanup

        expected = RuntimeError if body_fails else OSError
        with monkeypatch.context() as patch:
            patch.setattr(pool, "_close_live_tokens", fail_close)
            with pytest.raises(expected) as caught:
                with context as readers:
                    value = payload if "b" in mode else payload.decode()
                    assert [reader.read() for reader in readers] == [value, value]
                    tokens = set(pool._fds)
                    assert len(tokens) == 2
                    if body_fails:
                        raise primary
            assert caught.value is (primary if body_fails else cleanup)
            if body_fails:
                assert caught.value.__cause__ is cleanup
            assert set(pool._deferred_close) == tokens
            assert all(not entry.fobjects for entry in entries)
        assert target.cat_file("/first") == content
        assert not pool._fds
        assert not pool._deferred_close
    finally:
        target.close()


@pytest.mark.parametrize("has_metadata_cause", [False, True])
def test_cached_open_files_keeps_metadata_failure_when_native_close_fails(
    tmp_path, monkeypatch, has_metadata_cause
):
    from fsspec.core import OpenFile, OpenFiles

    target, cached = _persistent_fs(tmp_path)
    metadata_error = OSError(errno.EIO, "cache metadata reload failed")
    close_error = OSError(errno.EIO, "native close failed")

    def fail_metadata():
        if has_metadata_cause:
            raise metadata_error from ValueError("invalid cache record")
        raise metadata_error

    def fail_close(*args, **kwargs):
        raise close_error

    with target:
        target.pipe_file("/file", b"payload")
        pool = target._client
        entries = [OpenFile(cached, "/file", "rb")]
        with monkeypatch.context() as patch:
            with pytest.raises(OSError) as caught:
                with OpenFiles(entries, mode="rb", fs=cached) as (reader,):
                    assert reader.read() == b"payload"
                    tokens = set(pool._fds)
                    assert tokens
                    patch.setattr(cached._metadata, "load", fail_metadata)
                    patch.setattr(pool, "_close_live_tokens", fail_close)
            assert caught.value is metadata_error
            assert caught.value.__cause__ is close_error
            assert reader.closed
            assert pool._deferred_close == tokens
            assert not entries[0].fobjects
        assert target.cat_file("/file") == b"payload"
        assert not pool._fds
        assert not pool._deferred_close


@pytest.mark.parametrize("manual_commit", [False, True])
def test_cached_open_files_reuses_entries_after_manual_release(tmp_path, manual_commit):
    from fsspec.core import OpenFile, OpenFiles

    target, cached = _persistent_fs(tmp_path)
    try:
        target.block_size = 4
        payload = b"abcdefghij"
        paths = ["/first", "/second"]
        target.pipe({path: payload for path in paths})
        entries = [OpenFile(cached, path, mode="rb") for path in paths]
        context = OpenFiles(entries, mode="rb", fs=cached)
        readers = cached.open_many(context)
        assert [reader.read(1) for reader in readers] == [b"a", b"a"]
        if manual_commit:
            cached.commit_many(readers)
            cached.commit_many(readers)
        else:
            for reader in readers:
                reader.close()
        cached.load_cache()
        assert [cached._metadata.cached_files[-1][p]["blocks"] for p in paths] == [
            {0},
            {0},
        ]
        assert not target._client._fds

        with context as reopened:
            # An old read group's cleanup cannot close a newly opened entry.
            cached.commit_many(readers)
            assert [reader.read() for reader in reopened] == [payload, payload]
        assert all(reader.closed for reader in reopened)
        assert all(not entry.fobjects for entry in entries)
        assert not target._client._fds
    finally:
        target.close()


def test_cached_open_files_respects_custom_entry_exit(tmp_path):
    from fsspec.core import OpenFile, OpenFiles

    target, cached = _persistent_fs(tmp_path)
    exits = []

    class CustomOpenFile(OpenFile):
        def __exit__(self, *exc):
            exits.append(exc)
            return super().__exit__(*exc)

    try:
        target.pipe_file("/custom", b"payload")
        entry = CustomOpenFile(cached, "/custom", mode="rb")
        with OpenFiles([entry], mode="rb", fs=cached) as (reader,):
            assert reader.read() == b"payload"
        assert exits == [(None, None, None)]
        assert reader.closed
        assert not target._client._fds
    finally:
        target.close()


def test_cached_open_files_local_close_failure_still_releases_sibling(tmp_path):
    from fsspec.core import OpenFile, OpenFiles

    target, cached = _persistent_fs(tmp_path)
    borrowed = None
    try:
        target.pipe({"/first": b"first", "/second": b"second"})
        entries = [OpenFile(cached, path, "rb") for path in ("/first", "/second")]
        context = OpenFiles(entries, mode="rb", fs=cached)
        primary = RuntimeError("context body failed")
        with pytest.raises(RuntimeError) as caught:
            with context as (first, second):
                assert (first.read(), second.read()) == (b"first", b"second")
                borrowed = memoryview(first.cache.cache)
                raise primary
        assert caught.value is primary
        assert isinstance(caught.value.__cause__, BufferError)
        assert second.closed
        assert not target._client._fds
        assert not target._client._deferred_close
        assert all(not entry.fobjects for entry in entries)
        borrowed.release()
        borrowed = None
        first.close()
        assert first.cache is None
    finally:
        if borrowed is not None:
            borrowed.release()
        target.close()


@pytest.mark.parametrize(
    ("mode", "codec"), [("rb", None), ("rt", None), ("rb", "gzip")]
)
def test_cached_open_files_closes_each_use_of_the_same_entry(tmp_path, mode, codec):
    from fsspec.core import OpenFile, OpenFiles

    target, cached = _persistent_fs(tmp_path)
    with target:
        data = b"payload"
        target.pipe_file("/source", gzip.compress(data) if codec else data)
        entry = OpenFile(cached, "/source", mode, compression=codec)
        with OpenFiles([entry, entry], mode=mode, fs=cached) as (first, second):
            expected = data if "b" in mode else data.decode()
            assert first is not second
            assert first.read() == second.read() == expected
        assert first.closed and second.closed
        assert not target._client._fds
        assert not entry.fobjects


@pytest.mark.parametrize("route", ["target", "cache"])
def test_mixed_transaction_closes_each_use_of_the_same_entry(tmp_path, route):
    from fsspec.core import OpenFile, OpenFiles

    target, cached = _persistent_fs(tmp_path)
    fs = cached if route == "cache" else target
    with target:
        target.pipe_file("/source", b"payload")
        reader = OpenFile(fs, "/source", "rt")
        writer = OpenFile(fs, "/destination", "wb")
        with fs.transaction:
            with OpenFiles([reader, reader, writer], mode="wb", fs=fs) as (
                first,
                second,
                output,
            ):
                assert first is not second
                assert first.read() == second.read() == "payload"
                output.write(b"staged")
            assert first.closed and second.closed
            assert not target._client._fds
        assert not reader.fobjects
        assert not writer.fobjects
        assert target.cat_file("/destination") == b"staged"


def test_cached_open_files_owns_each_overlapping_open(tmp_path):
    from fsspec.core import OpenFile, OpenFiles

    target, cached = _persistent_fs(tmp_path)
    try:
        target.pipe({"/first": b"first", "/second": b"second"})
        entries = [OpenFile(cached, path, "rb") for path in ("/first", "/second")]
        context = OpenFiles(entries, mode="rb", fs=cached)
        earlier = cached.open_many(context)
        earlier_tokens = set(target._client._fds)
        later = cached.open_many(context)
        later_tokens = set(target._client._fds) - earlier_tokens
        assert len(earlier_tokens) == len(later_tokens) == 2
        cached.commit_many(earlier)
        assert all(reader.closed for reader in earlier)
        assert set(target._client._fds) == later_tokens
        assert [entry.fobjects[0] for entry in entries] == later
        assert [reader.read() for reader in later] == [b"first", b"second"]
        cached.commit_many(later)
        assert all(reader.closed for reader in later)
        assert all(not entry.fobjects for entry in entries)
        assert not target._client._fds
    finally:
        target.close()


@pytest.mark.parametrize(("mode", "codec"), [("rt", None), ("rb", "gzip")])
def test_cached_open_files_failed_reopen_restores_prior_reader_ownership(
    tmp_path, mode, codec
):
    from fsspec.core import OpenFile, OpenFiles

    target, cached = _persistent_fs(tmp_path)
    try:
        target.block_size = 4
        paths = ["/first", "/second"]
        payloads = [b"first data", b"second data"]
        target.pipe(
            {
                path: gzip.compress(data) if codec else data
                for path, data in zip(paths, payloads)
            }
        )
        entries = [OpenFile(cached, path, mode, compression=codec) for path in paths]
        context = OpenFiles(entries, mode=mode, fs=cached)
        original = cached.open_many(context)
        original_objects = [entry.fobjects for entry in entries]
        original_tokens = set(target._client._fds)
        assert len(original_tokens) == 2
        target.rm_file("/second")

        with pytest.raises(FileNotFoundError):
            cached.open_many(context)

        assert set(target._client._fds) == original_tokens
        assert all(
            entry.fobjects is objects
            for entry, objects in zip(entries, original_objects)
        )
        expected = payloads if "b" in mode else [data.decode() for data in payloads]
        assert [reader.read() for reader in original] == expected
        cached.commit_many(original)
        assert not target._client._fds
        assert all(not entry.fobjects for entry in entries)
    finally:
        target.close()


@pytest.mark.parametrize("route", ["target", "cache", "target_through_cache"])
@pytest.mark.parametrize("body_fails", [False, True])
def test_mixed_transaction_group_close_retains_error_and_closes_siblings(
    tmp_path, monkeypatch, route, body_fails
):
    from fsspec.core import OpenFile, OpenFiles

    target, cached = _persistent_fs(tmp_path)
    owner = cached if route == "cache" else target
    fs = target if route == "target" else cached
    try:
        target.pipe({"/first": b"first", "/second": b"second"})
        entries = [
            OpenFile(fs, "/first", "rb"),
            OpenFile(fs, "/staged.gz", "wt", compression="gzip"),
            OpenFile(fs, "/second", "rt"),
        ]
        body = KeyboardInterrupt("transaction interrupted")
        failure = OSError(errno.EIO, "native CLOSE failed")
        pool = target._client
        close = pool._close_live_tokens
        failing_tokens = set()
        expected = KeyboardInterrupt if body_fails else OSError

        def fail_first_close(owner, tokens, **kwargs):
            if failing_tokens.intersection(tokens):
                raise failure
            return close(owner, tokens, **kwargs)

        with monkeypatch.context() as patch:
            patch.setattr(pool, "_close_live_tokens", fail_first_close)
            with pytest.raises(expected) as caught:
                with owner.transaction as transaction:
                    with OpenFiles(entries, mode="wb", fs=fs) as (
                        first,
                        writer,
                        second,
                    ):
                        assert (first.read(1), second.read(1)) == (b"f", "s")
                        writer.write("staged data")
                        failing_tokens.add(first._fd)
                        if body_fails:
                            raise body
            assert caught.value is (body if body_fails else failure)
            if body_fails:
                assert caught.value.__cause__ is failure
            assert writer.closed and second.closed
            assert set(pool._deferred_close) == set(pool._fds) == failing_tokens
            assert all(not entry.fobjects for entry in entries)
        assert not transaction.files and not owner._intrans
        assert not target.exists("/staged.gz")
        assert not pool._fds
        assert not pool._deferred_close
    finally:
        target.close()


@pytest.mark.parametrize("route", ["target", "cache", "target_through_cache"])
def test_mixed_transaction_group_reuse_keeps_openers_independent(tmp_path, route):
    from fsspec.core import OpenFile, OpenFiles

    target, cached = _persistent_fs(tmp_path)
    owner = cached if route == "cache" else target
    fs = target if route == "target" else cached
    try:
        target.pipe_file("/source", b"payload")
        reader = OpenFile(fs, "/source", "rb")
        writer = OpenFile(fs, "/earlier.gz", "wt", compression="gzip")
        context = OpenFiles([reader, writer], mode="wb", fs=fs)
        with owner.transaction:
            earlier = fs.open_many(context)
            earlier[1].write("earlier")
            writer.path = "/later.gz"
            later = fs.open_many(context)
            later[1].write("later")
            assert len(target._client._fds) == 2

            fs.commit_many(earlier)
            fs.commit_many(earlier)
            assert all(file.closed for file in earlier)
            assert [reader.fobjects[0], writer.fobjects[0]] == later
            assert later[0].read() == b"payload"
            fs.commit_many(later)
            assert all(file.closed for file in later)
            assert not reader.fobjects and not writer.fobjects
            assert not target._client._fds
            assert not target.exists("/earlier.gz")
            assert not target.exists("/later.gz")
        assert gzip.decompress(target.cat_file("/earlier.gz")) == b"earlier"
        assert gzip.decompress(target.cat_file("/later.gz")) == b"later"
    finally:
        target.close()


@pytest.mark.parametrize("wrapped", [False, True])
def test_older_vector_commit_keeps_mixed_transaction_entries(tmp_path, wrapped):
    from fsspec.core import OpenFile, OpenFiles

    target, _ = _persistent_fs(tmp_path)
    read_mode, write_mode = ("rt", "wt") if wrapped else ("rb", "wb")
    codec = "gzip" if wrapped else None
    try:
        target.pipe_file("/source", b"payload")
        reader = OpenFile(target, "/source", read_mode)
        writer = OpenFile(target, "/older.gz", write_mode, compression=codec)
        context = OpenFiles([reader, writer], mode=write_mode, fs=target)
        older = target.open_many(context)
        older[1].write("older" if wrapped else b"older")
        writer.path = "/staged.gz"

        with target.transaction:
            with context as current:
                target.commit_many(older)
                assert all(file.closed for file in older)
                assert [reader.fobjects[0], writer.fobjects[0]] == current
                assert current[0].read() == ("payload" if wrapped else b"payload")
                current[1].write("staged" if wrapped else b"staged")
            assert all(file.closed for file in current)
            assert not target.exists("/staged.gz")
        assert not target._client._fds
        assert not reader.fobjects and not writer.fobjects
        earlier_bytes = target.cat_file("/older.gz")
        staged_bytes = target.cat_file("/staged.gz")
        assert (
            gzip.decompress(earlier_bytes) if wrapped else earlier_bytes
        ) == b"older"
        assert (gzip.decompress(staged_bytes) if wrapped else staged_bytes) == b"staged"
    finally:
        target.close()


def test_mixed_transaction_exit_does_not_close_older_vector_group(
    tmp_path, monkeypatch
):
    from fsspec.core import OpenFile, OpenFiles

    target, _ = _persistent_fs(tmp_path)
    try:
        target.pipe({"/first": b"first", "/second": b"second"})
        entries = [
            OpenFile(target, "/first", "rb"),
            OpenFile(target, "/older", "wb"),
            OpenFile(target, "/second", "rb"),
        ]
        context = OpenFiles(entries, mode="wb", fs=target)
        older = target.open_many(context)
        pool = target._client
        older_tokens = set(pool._fds)
        assert len(older_tokens) == 3
        older[1].write(b"older data")
        entries[1].path = "/staged"
        original_body_error = RuntimeError("body failed")
        unused_failure = OSError(errno.EIO, "old group close must not run")
        old_close_attempts = []
        close = pool._close_live_tokens

        def fail_older_close(owner, tokens, **kwargs):
            if older_tokens.intersection(tokens):
                old_close_attempts.append(tokens)
                raise unused_failure
            return close(owner, tokens, **kwargs)

        with monkeypatch.context() as patch:
            patch.setattr(pool, "_close_live_tokens", fail_older_close)
            with pytest.raises(RuntimeError) as caught:
                with target.transaction:
                    with context as current:
                        current[1].write(b"discard this")
                        raise original_body_error
            assert caught.value is original_body_error
            assert caught.value.__cause__ is None
            assert not old_close_attempts
            assert not pool._deferred_close
            assert set(pool._fds) == older_tokens
            assert all(file.closed for file in current)
            assert all(not file.closed for file in older)
        assert not target.exists("/staged")
        assert older[2].read() == b"second"
        target.commit_many(older)
        assert not pool._fds
        assert not pool._deferred_close
        assert target.cat_file("/older") == b"older data"
    finally:
        target.close()


@pytest.mark.parametrize("wrapped", [False, True])
@pytest.mark.parametrize("close_older_first", [False, True])
def test_stock_vector_context_closes_its_returned_cohort(
    tmp_path, monkeypatch, wrapped, close_older_first
):
    from fsspec.core import OpenFile, OpenFiles

    target, _ = _persistent_fs(tmp_path)
    read_mode, write_mode = ("rt", "wt") if wrapped else ("rb", "wb")
    codec = "gzip" if wrapped else None
    try:
        target.pipe_file("/source", b"payload")
        reader = OpenFile(target, "/source", read_mode)
        writer = OpenFile(target, "/older.gz", write_mode, compression=codec)
        context = OpenFiles([reader, writer], mode=write_mode, fs=target)
        older = target.open_many(context)
        older[1].write("older" if wrapped else b"older")
        writer.path = "/newer.gz"
        pool = target._client
        close = pool._close_live_tokens
        older_tokens = set(pool._fds)
        old_close_attempts = []
        primary = RuntimeError("context body failed")

        def fail_old_close(owner, tokens, **kwargs):
            if older_tokens.intersection(tokens) and not close_older_first:
                old_close_attempts.append(tokens)
                raise OSError(errno.EIO, "unexpected close of older group")
            return close(owner, tokens, **kwargs)

        with monkeypatch.context() as patch:
            patch.setattr(pool, "_close_live_tokens", fail_old_close)
            with pytest.raises(RuntimeError) as caught:
                with context as newer:
                    newer_tokens = set(pool._fds) - older_tokens
                    assert len(newer_tokens) == len(older_tokens) == 2
                    if close_older_first:
                        target.commit_many(older)
                        assert all(file.closed for file in older)
                        assert set(pool._fds) == newer_tokens
                    assert reader.fobjects[-1] is newer[0]
                    if wrapped:
                        assert writer.fobjects[-1] is newer[1]
                    assert newer[0].read() == ("payload" if wrapped else b"payload")
                    newer[1].write("newer" if wrapped else b"newer")
                    raise primary
            assert caught.value is primary
            assert caught.value.__cause__ is None
            assert not old_close_attempts
            assert all(file.closed for file in newer)
            assert not reader.fobjects and not writer.fobjects
            assert set(pool._fds) == (set() if close_older_first else older_tokens)
            assert not pool._deferred_close

        target.commit_many(older)
        assert all(file.closed for file in older)
        assert not pool._fds
        for path, expected in [("/older.gz", b"older"), ("/newer.gz", b"newer")]:
            data = target.cat_file(path)
            assert (gzip.decompress(data) if wrapped else data) == expected
    finally:
        target.close()


@pytest.mark.parametrize("owner_kind", ["target", "cache"])
@pytest.mark.parametrize("grouped", [False, True])
@pytest.mark.parametrize("commit", [False, True])
def test_blockcache_writes_follow_transaction_owner(
    tmp_path, owner_kind, grouped, commit
):
    from contextlib import ExitStack

    from fsspec.core import OpenFile, OpenFiles

    class Rollback(Exception):
        pass

    target, cache = _persistent_fs(tmp_path)
    owner = target if owner_kind == "target" else cache
    paths = ["/existing", "/new"]
    with target:
        target.pipe_file(paths[0], b"original")
        assert _read(cache, paths[0]) == b"original"
        with ExitStack() as rollback:
            if not commit:
                rollback.enter_context(pytest.raises(Rollback))
            with owner.transaction as transaction:
                with ExitStack() as files:
                    if grouped:
                        entries = [OpenFile(cache, path, "wb") for path in paths]
                        streams = files.enter_context(
                            OpenFiles(entries, mode="wb", fs=cache)
                        )
                    else:
                        streams = [
                            files.enter_context(cache.open(path, "wb"))
                            for path in paths
                        ]
                    for stream in streams:
                        stream.write(b"staged")
                assert len(transaction.files) == len(paths)
                assert target.cat_file(paths[0]) == b"original"
                assert not target.exists(paths[1])
                if not commit:
                    raise Rollback
        assert target.cat_file(paths[0]) == (b"staged" if commit else b"original")
        assert target.exists(paths[1]) == commit
        assert _read(cache, paths[0]) == (b"staged" if commit else b"original")
        assert not target._client._fds


@pytest.mark.parametrize("route", ["direct", "lazy", "group"])
@pytest.mark.parametrize("configured", ["gzip", "infer"])
@pytest.mark.parametrize("outer", [False, True])
def test_blockcache_codecs_wrap_encoded_generations(tmp_path, route, configured, outer):
    import bz2
    import gzip
    from contextlib import ExitStack

    from fsspec.core import OpenFile, OpenFiles

    payload = b"decoded bytes"
    encoded = gzip.compress(
        bz2.compress(payload) if outer and route != "direct" else payload
    )
    if outer and route == "direct":
        encoded = bz2.compress(payload)
    target, _ = _persistent_fs(tmp_path)
    with target:
        paths = ["/one.gz", "/two.gz"]
        target.pipe(dict.fromkeys(paths, encoded))
        cache = fsspec.filesystem(
            "blockcache",
            fs=target,
            cache_storage=str(tmp_path / "encoded"),
            compression=configured,
            skip_instance_cache=True,
        )
        codec = "bz2" if outer else None
        for _ in range(2):
            with ExitStack() as stack:
                if route == "direct":
                    readers = [
                        stack.enter_context(cache.open(paths[0], compression=codec))
                    ]
                else:
                    entries = [
                        OpenFile(cache, path, "rb", compression=codec) for path in paths
                    ]
                    if route == "lazy":
                        readers = [stack.enter_context(entries[0])]
                    else:
                        readers = stack.enter_context(
                            OpenFiles(entries, mode="rb", fs=cache)
                        )
                assert all(file.read() == payload for file in readers)
        metadata = json.loads((tmp_path / "encoded" / "cache").read_text())
        assert set(metadata) == set(paths if route == "group" else paths[:1])
        for detail in metadata.values():
            assert (tmp_path / "encoded" / detail["fn"]).read_bytes() == encoded
        assert not target._client._fds


@pytest.mark.parametrize("owner_kind", ["target", "cache"])
def test_blockcache_update_can_explicitly_autocommit_in_transaction(
    tmp_path, owner_kind
):
    target, cache = _persistent_fs(tmp_path)
    owner = target if owner_kind == "target" else cache
    with target, owner.transaction as transaction:
        with cache.open("/file", "w+b", autocommit=True) as file:
            file.write(b"published")
            file.seek(0)
            assert file.read() == b"published"
        assert not transaction.files
        assert target.cat_file("/file") == b"published"


def test_blockcache_infer_keeps_plain_group_vectorized(tmp_path, monkeypatch):
    from fsspec.core import OpenFile, OpenFiles

    target, _ = _persistent_fs(tmp_path)
    paths = ["/one.bin", "/two.bin", "/three.bin"]
    with target:
        target.pipe(dict.fromkeys(paths, b"plain"))
        cache = fsspec.filesystem(
            "blockcache",
            fs=target,
            cache_storage=str(tmp_path / "infer"),
            compression="infer",
            skip_instance_cache=True,
        )
        open_many = target._client.open_many
        calls = []

        def record(paths, modes):
            calls.append(list(paths))
            return open_many(paths, modes)

        monkeypatch.setattr(target._client, "open_many", record)
        entries = [OpenFile(cache, path, "rb") for path in paths]
        with OpenFiles(entries, mode="rb", fs=cache) as files:
            assert [file.read() for file in files] == [b"plain"] * len(paths)
        assert calls == [paths]
        assert not target._client._fds


@pytest.mark.parametrize("record_size", [False, True])
def test_damaged_readonly_seed_does_not_shadow_writes(tmp_path, record_size):
    target, _ = _persistent_fs(tmp_path)
    with target:
        payload = b"complete source contents"
        target.pipe_file("/data", payload)
        seed_storage = tmp_path / "seed"
        seed = fsspec.filesystem(
            "filecache",
            fs=target,
            cache_storage=str(seed_storage),
            skip_instance_cache=True,
        )
        assert _read(seed, "/data") == payload
        cache_file = seed_storage / "cache"
        records = json.loads(cache_file.read_text())
        detail = records["/data"]
        if record_size:
            detail["size"] = len(payload)
        else:
            detail.pop("size", None)
        cache_file.write_text(json.dumps(records))
        backing = seed_storage / detail["fn"]
        backing.write_bytes(b"truncated")
        cached = fsspec.filesystem(
            "blockcache",
            fs=target,
            cache_storage=[str(seed_storage), str(tmp_path / "writable")],
            check_files=True,
            skip_instance_cache=True,
        )
        assert _read(cached, "/data") == payload
        assert backing.read_bytes() == b"truncated"
        assert json.loads(cache_file.read_text()) == records

        reopened = fsspec.filesystem(
            "blockcache",
            fs=target,
            cache_storage=cached.storage,
            check_files=True,
            skip_instance_cache=True,
        )
        # An unusable seed cannot shadow eviction of the verified copy.
        reopened.pop_from_cache("/data")
        reopened.load_cache()
        assert "/data" not in reopened._metadata.cached_files[-1]
        assert backing.read_bytes() == b"truncated"


@pytest.mark.parametrize("grouped", [False, True])
def test_explicit_cache_save_checkpoint_includes_all_live_readers(tmp_path, grouped):
    from fsspec.core import OpenFile, OpenFiles

    target, cache = _persistent_fs(tmp_path)
    observer_target, observer = _persistent_fs(tmp_path)
    with target, observer_target:
        target.pipe_file("/data", b"one1two2")
        with cache.open("/data", "rb", block_size=4) as first:
            assert first.read(1) == b"o"
            files = OpenFiles([OpenFile(cache, "/data", "rb")], mode="rb", fs=cache)
            with (
                files if grouped else cache.open("/data", "rb", block_size=4)
            ) as opened:
                second = opened[0] if grouped else opened
                second.seek(4)
                assert second.read(1) == b"t"
                # Even a public reload must not disconnect the checkpoint from
                # the live mmaps for the currently published generation.
                cache.load_cache()
                cache.save_cache()
                observer.load_cache()
                assert observer._metadata.cached_files[-1]["/data"]["blocks"] == {0, 1}


def test_pop_cache_respects_readonly_seed_precedence(tmp_path):
    target, writable = _persistent_fs(tmp_path)
    with target:
        payload = b"cached in two layers"
        target.pipe_file("/data", payload)
        seed_storage = tmp_path / "seed"
        seed = fsspec.filesystem(
            "blockcache",
            fs=target,
            cache_storage=str(seed_storage),
            skip_instance_cache=True,
        )
        assert _read(seed, "/data") == payload
        assert _read(writable, "/data") == payload
        writable_storage = tmp_path / "cache"
        backing = writable_storage / writable._metadata.cached_files[-1]["/data"]["fn"]
        layered = fsspec.filesystem(
            "blockcache",
            fs=target,
            cache_storage=[str(seed_storage), str(writable_storage)],
            skip_instance_cache=True,
        )
        with pytest.raises(PermissionError, match="writable cache location"):
            layered.pop_from_cache("/data")
        assert backing.read_bytes() == payload
        writable.load_cache()
        assert "/data" in writable._metadata.cached_files[-1]
        assert _read(layered, "/data") == payload


@pytest.mark.parametrize("access", ["rb", "br", "grouped"])
@pytest.mark.parametrize("recreate", [False, True])
def test_evicted_readonly_seed_falls_back_to_source(
    tmp_path, monkeypatch, access, recreate
):
    from fsspec.core import OpenFile, OpenFiles
    from vfsi_fsspec import _blockcache

    target, _ = _persistent_fs(tmp_path)
    with target:
        payload = b"seed can disappear during open"
        target.pipe_file("/data", payload)
        seed_storage = tmp_path / "seed"
        seed = fsspec.filesystem(
            "blockcache",
            fs=target,
            cache_storage=str(seed_storage),
            skip_instance_cache=True,
        )
        assert _read(seed, "/data") == payload
        layered = fsspec.filesystem(
            "blockcache",
            fs=target,
            cache_storage=[str(seed_storage), str(tmp_path / "writable")],
            skip_instance_cache=True,
        )
        open_generation = _blockcache._open_complete_generation
        evicted = False

        def evict_before_open(cache_fs, path, detail, filename):
            nonlocal evicted
            if not evicted:
                evicted = True
                seed.pop_from_cache(path)
                if recreate:
                    with seed.open(path, "rb"):
                        assert (seed_storage / detail["fn"]).exists()
            return open_generation(cache_fs, path, detail, filename)

        monkeypatch.setattr(_blockcache, "_open_complete_generation", evict_before_open)
        if access == "grouped":
            files = [OpenFile(layered, "/data", "rb") for _ in range(2)]
            with OpenFiles(files, mode="rb", fs=layered) as opened:
                assert [file.read() for file in opened] == [payload, payload]
        else:
            with layered.open("/data", access) as file:
                assert file.read() == payload
        assert evicted


def test_grouped_complete_seed_reads_reuse_loaded_metadata(tmp_path, monkeypatch):
    from fsspec.core import OpenFile, OpenFiles

    target, _ = _persistent_fs(tmp_path)
    with target:
        contents = {"/first": b"one", "/later": b"two", "/third": b"three"}
        target.pipe(contents)
        seed_storage = tmp_path / "seed"
        seed = fsspec.filesystem(
            "blockcache",
            fs=target,
            cache_storage=str(seed_storage),
            skip_instance_cache=True,
        )
        for path, payload in contents.items():
            assert _read(seed, path) == payload

        load_metadata = _blockcache._load_json_metadata
        redundant_loads = []

        def check_load(filename, *, seed_versions=None):
            if Path(filename) == seed_storage / "cache" and seed_versions is None:
                redundant_loads.append(filename)
            return load_metadata(filename, seed_versions=seed_versions)

        monkeypatch.setattr(_blockcache, "_load_json_metadata", check_load)
        layered = fsspec.filesystem(
            "blockcache",
            fs=target,
            cache_storage=[str(seed_storage), str(tmp_path / "writable")],
            cache_check=0,
            skip_instance_cache=True,
        )
        files = [OpenFile(layered, path, "rb") for path in contents]
        with OpenFiles(files, mode="rb", fs=layered) as opened:
            assert [file.read() for file in opened] == list(contents.values())
        assert redundant_loads == []


def test_missing_readonly_seed_source_rebases_group_error(tmp_path, monkeypatch):
    from fsspec.core import OpenFile, OpenFiles
    from vfsi_fsspec import _blockcache

    target, _ = _persistent_fs(tmp_path)
    with target:
        target.pipe({"/first": b"one", "/later": b"two"})
        seed_storage = tmp_path / "seed"
        seed = fsspec.filesystem(
            "blockcache",
            fs=target,
            cache_storage=str(seed_storage),
            skip_instance_cache=True,
        )
        for path in ("/first", "/later"):
            _read(seed, path)
        layered = fsspec.filesystem(
            "blockcache",
            fs=target,
            cache_storage=[str(seed_storage), str(tmp_path / "writable")],
            skip_instance_cache=True,
        )
        open_generation = _blockcache._open_complete_generation

        def remove_before_open(cache_fs, path, detail, filename):
            if path == "/later":
                seed.pop_from_cache(path)
                (tmp_path / "remote" / "later").unlink()
            return open_generation(cache_fs, path, detail, filename)

        monkeypatch.setattr(
            _blockcache, "_open_complete_generation", remove_before_open
        )
        files = [OpenFile(layered, path, "rb") for path in ("/first", "/later")]
        with (
            pytest.raises(FileNotFoundError) as error,
            OpenFiles(files, mode="rb", fs=layered),
        ):
            pytest.fail("missing source unexpectedly opened")
        assert error.value.index == 1
        assert error.value.filename == "/later"


@pytest.mark.parametrize("late_cache", [False, True])
@pytest.mark.parametrize("alias_type", ["symlink", "casefold"])
@pytest.mark.parametrize("operation", ["replace", "replace_after_race", "remove"])
def test_namespace_mutation_invalidates_cache_refilled_through_alias(
    dummy_fs, tmp_path, monkeypatch, late_cache, alias_type, operation
):
    fs = dummy_fs
    fs.pipe({"/target": b"old!", "/unrelated": b"keep"})
    if operation == "replace_after_race":
        fs.pipe_file("/intermediate", b"mid!")
    alias = "/alias" if alias_type == "symlink" else "/TARGET"
    if alias_type == "symlink":
        fs.symlink("target", alias)
    else:
        # Emulate a case-insensitive export at the native lookup boundary.
        def folded(method, many=False):
            def call(paths, *args, **kwargs):
                if many:
                    paths = ["/target" if path == alias else path for path in paths]
                elif paths == alias:
                    paths = "/target"
                return method(paths, *args, **kwargs)

            return call

        for name in ("stat", "lstat", "open"):
            monkeypatch.setattr(fs._client, name, folded(getattr(fs._client, name)))
        for name in ("exists_many", "stat_many", "lstat_many", "read_all_many"):
            monkeypatch.setattr(
                fs._client, name, folded(getattr(fs._client, name), many=True)
            )

    def make_cache():
        return fsspec.filesystem(
            "blockcache",
            fs=fs,
            cache_storage=str(tmp_path / "cache"),
            cache_check=0,
            expiry_time=0,
            check_files=False,
            skip_instance_cache=True,
        )

    cache = None if late_cache else make_cache()
    if operation != "remove":
        method = "rename_many"
    else:
        method = "_remove_many_typed" if fs._native_has_typed_remove else "remove_many"
    mutate = getattr(fs._client, method)
    unrelated_backings = []

    def refill_before_mutation(*args, **kwargs):
        nonlocal cache
        if operation == "replace_after_race":
            # A concurrent rename makes the refill belong to neither the
            # preflight inode nor the final publication.
            mutate([(fs._native_path("/intermediate"), fs._native_path("/target"))])
        if cache is None:
            cache = make_cache()
        with cache.open(alias, "rb") as reader:
            assert reader.read() == (
                b"mid!" if operation == "replace_after_race" else b"old!"
            )
        with cache.open("/unrelated", "rb") as reader:
            assert reader.read() == b"keep"
        unrelated_backings.append(cache._metadata.cached_files[-1]["/unrelated"]["fn"])
        return mutate(*args, **kwargs)

    if cache is not None:
        with cache.open(alias, "rb") as reader:
            assert reader.read() == b"old!"
    monkeypatch.setattr(fs._client, method, refill_before_mutation)
    try:
        if operation != "remove":
            with fs.transaction:
                fs.pipe_file("/target", b"new!")
            assert fs.cat_file(alias) == b"new!"
            with cache.open(alias, "rb") as reader:
                assert reader.read() == b"new!"
        else:
            fs.rm_file("/target")
            with pytest.raises(FileNotFoundError):
                fs.cat_file(alias)
            with pytest.raises(FileNotFoundError):
                with cache.open(alias, "rb"):
                    pytest.fail("removed path reopened from cache")
        assert len(unrelated_backings) == 1
        with cache.open("/unrelated", "rb") as reader:
            assert reader.read() == b"keep"
        assert (
            cache._metadata.cached_files[-1]["/unrelated"]["fn"]
            == unrelated_backings[0]
        )
        assert not fs._client._fds
    finally:
        if cache is not None:
            cache.clear_cache()


@pytest.mark.parametrize("replace_before_publication", [False, True])
def test_publication_retires_stable_alias_staled_by_an_external_change(
    dummy_fs, tmp_path, replace_before_publication
):
    fs = dummy_fs
    fs.pipe({"/target": b"old!", "/other": b"middle"})
    fs.symlink("target", "/alias")
    cache = fsspec.filesystem(
        "blockcache",
        fs=fs,
        cache_storage=str(tmp_path / "cache"),
        cache_check=0,
        expiry_time=0,
        check_files=False,
        skip_instance_cache=True,
    )

    try:
        with cache.open("/alias", "rb") as reader:
            assert reader.read() == b"old!"
        root = tmp_path / "root"
        if replace_before_publication:
            (root / "other").replace(root / "target")
            # Even a current cache entry under the destination spelling
            # cannot certify other cached aliases of the destination.
            with cache.open("/target", "rb") as reader:
                assert reader.read() == b"middle"
        else:
            (root / "target").unlink()

        with fs.transaction:
            fs.pipe_file("/target", b"new!")
        assert fs.cat_file("/alias") == b"new!"
        with cache.open("/alias", "rb") as reader:
            assert reader.read() == b"new!"
    finally:
        cache.clear_cache()
