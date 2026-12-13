"""Persistent cache fills must use the object pinned by OPEN."""

import errno
import hashlib
import json
import os
import pickle
import subprocess
import sys
from pathlib import Path

import fsspec
import pytest
from fsspec.core import OpenFile, OpenFiles


def _cached_fs(tmp_path, check_files=True, cache_storage=None, **cache_options):
    target = fsspec.filesystem(
        "nfs4",
        backend="dummy",
        dummy_root=str(tmp_path / "remote"),
        block_size=4,
        skip_instance_cache=True,
    )
    cached = fsspec.filesystem(
        "blockcache",
        fs=target,
        cache_storage=cache_storage or str(tmp_path / "cache"),
        cache_check=0,
        check_files=check_files,
        expiry_time=0,
        skip_instance_cache=True,
        **cache_options,
    )
    return target, cached


@pytest.mark.parametrize("complete", [False, True])
def test_closing_readers_preserves_same_generation_block_coverage(tmp_path, complete):
    target, cached = _cached_fs(tmp_path)
    try:
        target.pipe_file("/data", b"abcdefghijkl")
        with cached.open("/data", "rb", block_size=4) as later:
            with cached.open("/data", "rb", block_size=4) as earlier:
                if complete:
                    assert earlier.read() == b"abcdefghijkl"
                else:
                    earlier.seek(4)
                    assert earlier.read(4) == b"efgh"
            assert later.read(4) == b"abcd"
        cached.load_cache()
        blocks = cached._metadata.cached_files[-1]["/data"]["blocks"]
        if complete:
            assert blocks is True
        else:
            assert blocks == {0, 1}
        with cached.open("/data", "rb", block_size=4) as reopened:
            assert reopened.read(8) == b"abcdefgh"
            if not complete:
                assert reopened.cache.miss_count == 0
    finally:
        cached.clear_cache()
        target.close()


@pytest.mark.parametrize("grouped", [False, True])
@pytest.mark.parametrize("check_files", [False, True])
def test_cached_generation_rejects_replacement_during_open(
    tmp_path, monkeypatch, grouped, check_files
):
    target, cached = _cached_fs(tmp_path, check_files=check_files)
    try:
        target.pipe_file("/data", b"AAAABBBB")
        with cached.open("/data", "rb", block_size=4) as file:
            assert file.read(4) == b"AAAA"
        old_identity = cached._metadata.cached_files[-1]["/data"]["identity"]
        replacement = tmp_path / "replacement"
        replacement.write_bytes(b"xxxxYYYY")
        method = "open_many" if grouped else "open"
        original = getattr(target._client, method)

        def replace_then_open(*args, **kwargs):
            os.replace(replacement, tmp_path / "remote" / "data")
            return original(*args, **kwargs)

        monkeypatch.setattr(target._client, method, replace_then_open)
        with pytest.raises(OSError) as error:
            if grouped:
                entries = OpenFiles(
                    [OpenFile(cached, "/data", mode="rb")], mode="rb", fs=cached
                )
                with entries as files:
                    files[0].read()
            else:
                with cached.open("/data", "rb", block_size=4) as file:
                    file.read()
        assert error.value.errno == errno.ESTALE
        if grouped:
            assert error.value.index == 0
        assert cached._metadata.cached_files[-1]["/data"]["identity"] == old_identity
        assert not target._client._fds
        assert not target._client._deferred_close

        monkeypatch.setattr(target._client, method, original)
        if grouped:
            entries = OpenFiles(
                [OpenFile(cached, "/data", mode="rb")], mode="rb", fs=cached
            )
            with entries as files:
                assert files[0].read() == b"xxxxYYYY"
        else:
            with cached.open("/data", "rb", block_size=4) as file:
                assert file.read() == b"xxxxYYYY"
        cached.load_cache()
        assert cached._metadata.cached_files[-1]["/data"]["identity"] != old_identity
        assert not target._client._fds
    finally:
        cached.clear_cache()
        target.close()


@pytest.mark.parametrize("replacement", ["replace", "unlink"])
@pytest.mark.parametrize("batch_size", [2, 128])
def test_sparse_scalar_cache_fills_use_pinned_descriptor(
    tmp_path, monkeypatch, replacement, batch_size
):
    target, cached = _cached_fs(tmp_path)
    original_data = b"AAAABBBBCCCCDDDDEEEE"
    target.batch_size = batch_size
    try:
        target.pipe_file("/data", original_data)
        with cached.open("/data", "rb", block_size=4) as file:
            for position in (4, 12):
                file.seek(position)
                assert file.read(1) == original_data[position : position + 1]
            path = tmp_path / "remote" / "data"
            if replacement == "replace":
                other = tmp_path / "replacement"
                other.write_bytes(b"xxxxYYYYzzzzWWWWkkkk")
                os.replace(other, path)
            else:
                path.unlink()
            vector_calls = []
            path_calls = []
            original_vector = target._client.preadv
            original_paths = target._client.read_many

            def preadv(fds, offsets, lengths):
                vector_calls.append((list(fds), list(offsets), list(lengths)))
                return original_vector(fds, offsets, lengths)

            def read_many(*args, **kwargs):
                path_calls.append(args)
                return original_paths(*args, **kwargs)

            monkeypatch.setattr(target._client, "preadv", preadv)
            monkeypatch.setattr(target._client, "read_many", read_many)
            file.seek(0)
            assert file.read() == original_data
            assert not path_calls
            assert len(vector_calls) == (2 if batch_size == 2 else 1)
            assert all(len(fds) <= batch_size for fds, _, _ in vector_calls)
            assert len({fd for fds, _, _ in vector_calls for fd in fds}) == 1
            assert [offset for _, offsets, _ in vector_calls for offset in offsets] == [
                0,
                8,
                16,
            ]
            assert [length for _, _, lengths in vector_calls for length in lengths] == [
                4,
                4,
                4,
            ]
        assert not target._client._fds
    finally:
        cached.clear_cache()
        target.close()


@pytest.mark.parametrize(
    "fault", ["short", "timeout", "semantic", "invalid_reply", "no_recovery"]
)
@pytest.mark.parametrize("error_channel", ["raised", "per_item"])
def test_sparse_cache_vector_faults_preserve_scalar_read_contracts(
    tmp_path, monkeypatch, fault, error_channel
):
    target, cached = _cached_fs(tmp_path)
    data = b"AAAABBBBCCCCDDDDEEEE"
    try:
        target.pipe_file("/data", data)
        with cached.open("/data", "rb", block_size=4) as file:
            for offset in (4, 12):
                file.seek(offset)
                assert file.read(1) == data[offset : offset + 1]
            monkeypatch.setattr(target._client, "_native_has_vector_outcomes", False)
            original = target._client.pread_many
            if fault == "semantic":
                failure = PermissionError(errno.EACCES, "read denied")
            else:
                failure = TimeoutError("read reply lost")
                failure.transport_kind = (
                    "invalid_reply" if fault == "invalid_reply" else "timeout"
                )
            if fault == "no_recovery":
                target.auto_reconnect = False
            calls = []

            def read_many(fds, offsets, lengths):
                calls.append((offsets, lengths))
                if fault != "short" and error_channel == "raised":
                    raise failure
                values, errors = original(fds, offsets, lengths)
                if fault == "short":
                    values[0] = values[0][:2]
                else:
                    values[1] = None
                    errors[1] = failure
                return values, errors

            monkeypatch.setattr(target._client, "pread_many", read_many)
            file.seek(0)
            if fault in ("short", "timeout"):
                assert file.read() == data
            else:
                with pytest.raises(OSError) as raised:
                    file.read()
                assert raised.value is failure
            assert len(calls) == 1
        assert not target._client._fds
    finally:
        cached.clear_cache()
        target.close()


def test_sparse_native_read_recovers_only_unconfirmed_suffixes(tmp_path, monkeypatch):
    target, cached = _cached_fs(tmp_path)
    try:
        target.pipe_file("/data", b"abcdefghijkl")
        with cached.open("/data", "rb", block_size=4) as file:
            calls = []
            reconnects = []
            client = target._client
            original_read = client.pread
            original_reconnect = client.reconnect_descriptor

            def preadv(fds, offsets, lengths):
                assert offsets == [0, 4, 8]
                assert lengths == [4, 4, 4]
                outcomes = [b"ABCD"]
                for offset, prefix in [(4, b"EF"), (8, b"IJ")]:
                    error = TimeoutError("reply lost after confirmed bytes")
                    error.read_prefix = prefix
                    error.read_offset = offset
                    outcomes.append(error)
                return outcomes

            def pread(fd, length, offset):
                calls.append((offset, length))
                return original_read(fd, length, offset)

            def reconnect(fd):
                reconnects.append(fd)
                return original_reconnect(fd)

            monkeypatch.setattr(client, "preadv", preadv)
            monkeypatch.setattr(client, "pread", pread)
            monkeypatch.setattr(client, "reconnect_descriptor", reconnect)
            assert list(file._fetch_ranges([(0, 4), (4, 8), (8, 12)])) == [
                b"ABCD",
                b"EFgh",
                b"IJkl",
            ]
            assert calls == [(6, 2), (10, 2)]
            assert len(reconnects) == 1
            assert len(client._fds) == 1
        assert not target._client._fds
    finally:
        cached.clear_cache()
        target.close()


@pytest.mark.parametrize("sparse", [False, True])
@pytest.mark.parametrize(
    "failure_type", [PermissionError, NotImplementedError, ValueError]
)
def test_sparse_and_scalar_short_reads_keep_prefix_on_suffix_error(
    tmp_path, monkeypatch, sparse, failure_type
):
    target, cached = _cached_fs(tmp_path)
    try:
        target.pipe_file("/data", b"abcdef")
        with cached.open("/data", "rb", block_size=4) as file:
            denied = failure_type("read unavailable")
            denied.failure_state = "not_attempted"

            def pread(fd, length, offset):
                if offset == 0:
                    return b"ab"
                assert offset == 2
                raise denied

            monkeypatch.setattr(target._client, "pread", pread)
            monkeypatch.setattr(target._client, "preadv", lambda *_: [b"ab"])
            with pytest.raises(failure_type) as error:
                if sparse:
                    list(file._fetch_ranges([(0, 4)]))
                else:
                    file._fetch_range(0, 4)
            assert error.value is denied
            assert denied.read_prefix == b"ab"
            assert denied.read_offset == 0
            assert denied.failure_state == "failed"
    finally:
        cached.clear_cache()
        target.close()


@pytest.mark.parametrize("grouped", [False, True])
@pytest.mark.parametrize(
    "origin", ["matching", "foreign", "unmarked", "unknown_target"]
)
@pytest.mark.parametrize("check_files", [False, True])
@pytest.mark.parametrize("layered", [False, True])
def test_cache_keys_include_negotiated_nfs_server_identity(
    tmp_path, monkeypatch, grouped, origin, check_files, layered
):
    target, cached = _cached_fs(tmp_path, check_files=check_files)
    try:
        if origin != "unmarked":
            target._client._server_identity = (b"scope", b"first")
        target.pipe_file("/data", b"old!")
        metadata = target.info("/data")
        checksum = target.checksum("/data")
        with cached.open("/data", "rb", block_size=4) as file:
            assert file.read() == b"old!"

        # The replacement advertises the same numeric IDs and version.
        (tmp_path / "remote" / "data").write_bytes(b"new!")
        storage = (
            [str(tmp_path / "cache"), str(tmp_path / "writable")] if layered else None
        )
        replacement, reopened = _cached_fs(
            tmp_path, check_files=check_files, cache_storage=storage
        )
        try:
            if origin != "unknown_target":
                replacement._client._server_identity = (
                    b"scope",
                    b"second" if origin == "foreign" else b"first",
                )
            monkeypatch.setattr(replacement, "info", lambda _: metadata.copy())
            monkeypatch.setattr(
                replacement,
                "_info_many",
                lambda paths: [metadata.copy() for _ in paths],
            )
            assert (replacement.checksum("/data") != checksum) == (origin != "matching")
            expected = b"old!" if origin == "matching" else b"new!"
            if grouped:
                entries = OpenFiles(
                    [OpenFile(reopened, "/data", mode="rb")], mode="rb", fs=reopened
                )
                with entries as files:
                    assert files[0].read() == expected
            else:
                with reopened.open("/data", "rb", block_size=4) as file:
                    assert file.read() == expected
            if layered and origin == "foreign":
                reopened.pop_from_cache("/data")
                reopened.load_cache()
                assert "/data" not in reopened._metadata.cached_files[-1]
                seed = json.loads((tmp_path / "cache" / "cache").read_text())
                assert (
                    tmp_path / "cache" / seed["/data"]["fn"]
                ).read_bytes() == b"old!"
        finally:
            reopened.clear_cache()
            replacement.close()
    finally:
        cached.clear_cache()
        target.close()


@pytest.mark.parametrize("path_bytes", [b"/plain", "/café".encode(), b"/file-\xff"])
def test_ukey_accepts_all_supported_unix_filenames(tmp_path, path_bytes):
    target, cached = _cached_fs(tmp_path)
    path = os.fsdecode(path_bytes)
    try:
        target.pipe_file(path, b"old")
        assert target.cat_file(path) == b"old"
        key = target.ukey(path)
        assert len(key) == 64
        int(key, 16)
        if path_bytes != b"/file-\xff":
            info = target.info(path)
            expected = hashlib.sha256(
                f"{info['name']}:{target._version_token(info)}".encode()
            ).hexdigest()
            assert key == expected
        target.pipe_file(path, b"changed")
        assert target.ukey(path) != key
    finally:
        cached.clear_cache()
        target.close()


@pytest.mark.parametrize("check_files", [False, True])
def test_same_name_cache_entries_keep_independent_backing(tmp_path, check_files):
    target, cached = _cached_fs(tmp_path, check_files=check_files, same_names=True)
    try:
        target.makedirs("/a")
        target.makedirs("/b")
        target.pipe_file("/a/report", b"aaaabbbb")
        target.pipe_file("/b/report", b"xxxxzzzz")

        with cached.open("/a/report", "rb") as first:
            assert first.read(4) == b"aaaa"
            with cached.open("/b/report", "rb") as second:
                assert second.read() == b"xxxxzzzz"
            first.seek(0)
            assert first.read() == b"aaaabbbb"
        with cached.open("/a/report", "rb") as first:
            assert first.read() == b"aaaabbbb"

        records = cached._metadata.cached_files[-1]
        assert records["/a/report"]["fn"] != records["/b/report"]["fn"]
    finally:
        cached.clear_cache()
        target.close()


@pytest.mark.parametrize("published", [False, True])
def test_scalar_mapper_collision_keeps_published_backing_on_cancellation(
    tmp_path, monkeypatch, published
):
    target, cached = _cached_fs(tmp_path, same_names=True)
    try:
        left, right = "/left/report", "/right/report"
        target.makedirs("/left")
        target.makedirs("/right")
        target.pipe({left: b"old data", right: b"new data"})
        storage = Path(cached.storage[-1])
        metadata_path = storage / "cache"
        real_replace = os.replace
        interrupted = KeyboardInterrupt("cache metadata publication cancelled")

        def interrupt_replace(source, destination):
            assert Path(destination) == metadata_path
            if published:
                real_replace(source, destination)
            raise interrupted

        with cached.open(left, "rb", block_size=4) as first:
            assert first.read(4) == b"old "
            metadata_before = json.loads(metadata_path.read_text(encoding="utf-8"))
            names_before = set(storage.iterdir())
            with monkeypatch.context() as patch:
                patch.setattr(os, "replace", interrupt_replace)
                with pytest.raises(KeyboardInterrupt) as caught:
                    cached.open(right, "rb", block_size=4)
            assert caught.value is interrupted
            metadata = json.loads(metadata_path.read_text(encoding="utf-8"))
            if published:
                assert metadata[left] == metadata_before[left]
                backing = storage / metadata[right]["fn"]
                assert set(storage.iterdir()) == names_before | {backing}
                assert backing.stat().st_size == len(b"new data")
            else:
                assert metadata == metadata_before
                assert set(storage.iterdir()) == names_before

            with cached.open(right, "rb", block_size=4) as second:
                assert second.read() == b"new data"
            assert first.read() == b"data"
        assert not target._client._fds
    finally:
        cached.clear_cache()
        target.close()


def test_scalar_open_uses_selected_generation_without_second_lookup(
    tmp_path, monkeypatch
):
    target, cached = _cached_fs(tmp_path, same_names=True)
    try:
        target.makedirs("/a")
        target.makedirs("/b")
        target.pipe_file("/a/report", b"first")
        target.pipe_file("/b/report", b"other")
        with cached.open("/a/report", "rb") as first:
            assert first.read() == b"first"

        original = cached._metadata.check_file

        def check(path, fs=None):
            if path == "/b/report" and fs is cached:
                pytest.fail("delegated open rechecked the freshly selected generation")
            return original(path, fs)

        monkeypatch.setattr(cached._metadata, "check_file", check)
        with cached.open("/b/report", "rb") as second:
            assert second.read() == b"other"
        with cached.open("/a/report", "rb") as first:
            assert first.read() == b"first"
        assert not target._client._fds
    finally:
        cached.clear_cache()
        target.close()


@pytest.mark.parametrize("name", ["cache", ".vfsi-cache.lock"])
def test_same_name_cache_does_not_open_control_files_as_data(tmp_path, name):
    target, cached = _cached_fs(tmp_path, same_names=True)
    try:
        path = "/" + name
        target.pipe_file(path, b"external payload")
        with cached.open(path, "rb") as output:
            assert output.read() == b"external payload"
        cached.load_cache()
        assert cached._metadata.cached_files[-1][path]["fn"] != name
        assert (tmp_path / "cache" / ".vfsi-cache.lock").stat().st_size == 0
    finally:
        cached.clear_cache()
        target.close()


def test_legacy_shared_cache_backing_is_refetched(tmp_path):
    target, cached = _cached_fs(tmp_path, check_files=False, same_names=True)
    try:
        target.pipe({"/first": b"first", "/other": b"other"})
        with cached.open("/first", "rb") as first:
            assert first.read() == b"first"
        metadata = tmp_path / "cache" / "cache"
        records = json.loads(metadata.read_text())
        records["/other"] = {**records["/first"], "original": "/other"}
        metadata.write_text(json.dumps(records))

        with cached.open("/other", "rb") as second:
            assert second.read() == b"other"
        with cached.open("/first", "rb") as first:
            assert first.read() == b"first"
    finally:
        cached.clear_cache()
        target.close()


@pytest.mark.parametrize("grouped", [False, True])
@pytest.mark.parametrize("mapper_kind", ["default", "basename", "custom"])
@pytest.mark.parametrize("path_bytes", [b"/plain", "/café".encode(), b"/file-\xff"])
def test_persistent_cache_accepts_all_supported_unix_filenames(
    tmp_path, grouped, mapper_kind, path_bytes
):
    from fsspec.implementations.cache_mapper import HashCacheMapper

    class CustomMapper(HashCacheMapper):
        def __call__(self, path):
            return "custom-" + hashlib.sha256(os.fsencode(path)).hexdigest()

    custom = CustomMapper()
    options = (
        {"same_names": True}
        if mapper_kind == "basename"
        else ({"cache_mapper": custom} if mapper_kind == "custom" else {})
    )
    target, cached = _cached_fs(tmp_path, **options)
    path = os.fsdecode(path_bytes)
    initial_hash = hash(cached)
    try:
        target.pipe_file(path, b"abcdefgh")
        for _ in range(2):
            if grouped:
                entries = OpenFiles(
                    [OpenFile(cached, path, mode="rb")], mode="rb", fs=cached
                )
                with entries as files:
                    assert files[0].read() == b"abcdefgh"
            else:
                with cached.open(path, "rb", block_size=4) as file:
                    assert file.read() == b"abcdefgh"
        if mapper_kind == "custom":
            assert cached._mapper is custom
        if mapper_kind == "default":
            assert hash(cached._mapper) == hash(HashCacheMapper())
            assert cached._mapper == HashCacheMapper()
            assert HashCacheMapper() == cached._mapper
            assert pickle.loads(pickle.dumps(cached._mapper)) == cached._mapper
            if path_bytes != b"/file-\xff":
                assert cached._mapper(path) == hashlib.sha256(path.encode()).hexdigest()
        assert hash(cached) == initial_hash
        assert not target._client._fds
    finally:
        cached.clear_cache()
        target.close()


@pytest.mark.parametrize("failed_position", [0, 1])
def test_published_cache_retires_all_old_files_after_unlink_error(
    tmp_path, monkeypatch, failed_position
):
    target, cached = _cached_fs(tmp_path)
    paths = ["/a", "/b"]
    try:
        target.pipe({path: b"oldbytes" for path in paths})
        entries = OpenFiles(
            [OpenFile(cached, path, mode="rb") for path in paths], mode="rb", fs=cached
        )
        with entries as files:
            assert [file.read(1) for file in files] == [b"o", b"o"]
        old = [
            tmp_path / "cache" / cached._metadata.cached_files[-1][path]["fn"]
            for path in paths
        ]
        for path in paths:
            local = tmp_path / "remote" / path.lstrip("/")
            local.write_bytes(b"newbytes")
            os.utime(local, ns=(1_000_000_000, 2_000_000_000))
        failure = PermissionError(errno.EACCES, "old generation cannot be unlinked")
        removed = []
        original_remove = os.remove

        def remove(path):
            if os.fspath(path) in {os.fspath(filename) for filename in old}:
                removed.append(os.fspath(path))
                if os.fspath(path) == os.fspath(old[failed_position]):
                    raise failure
            return original_remove(path)

        with monkeypatch.context() as patch:
            patch.setattr(os, "remove", remove)
            with pytest.raises(PermissionError) as raised:
                entries = OpenFiles(
                    [OpenFile(cached, path, mode="rb") for path in paths],
                    mode="rb",
                    fs=cached,
                )
                entries.__enter__()
            assert raised.value is failure
        assert removed == [os.fspath(filename) for filename in old]
        assert old[failed_position].exists()
        assert not old[1 - failed_position].exists()
        for path, old_filename in zip(paths, old):
            replacement = (
                tmp_path / "cache" / cached._metadata.cached_files[-1][path]["fn"]
            )
            assert replacement != old_filename
            assert replacement.exists()
        with OpenFiles(
            [OpenFile(cached, path, mode="rb") for path in paths], mode="rb", fs=cached
        ) as files:
            assert [file.read() for file in files] == [b"newbytes", b"newbytes"]
        assert not target._client._fds
    finally:
        cached.clear_cache()
        target.close()


@pytest.mark.parametrize("legacy_shared", [False, True])
def test_scalar_cache_keeps_same_basename_contents_separate(tmp_path, legacy_shared):
    import json
    from pathlib import Path

    target, cache = _cached_fs(tmp_path, check_files=False, same_names=True)
    try:
        left, right = "/left/report", "/right/report"
        target.makedirs("/left")
        target.makedirs("/right")
        target.pipe_file(left, b"LEFT")
        target.pipe_file(right, b"RITE")
        with cache.open(left, "rb", block_size=4) as file:
            assert file.read() == b"LEFT"
        storage = Path(cache.storage[-1])
        filename = storage / "cache"
        if legacy_shared:
            records = json.loads(filename.read_text())
            records[right] = {**records[left], "original": right}
            filename.write_text(json.dumps(records))
            (storage / records[left]["fn"]).write_bytes(b"RITE")
            with cache.open(left, "rb", block_size=4) as file:
                assert file.read() == b"LEFT"
            # Repairing the first record must leave the still-referenced
            # original backing alone until the second record is replaced.
            assert (storage / records[left]["fn"]).exists()
        with cache.open(right, "rb", block_size=4) as file:
            assert file.read() == b"RITE"
        with cache.open(left, "rb", block_size=4) as file:
            assert file.read() == b"LEFT"
        records = json.loads(filename.read_text())
        assert records[left]["fn"] != records[right]["fn"]
    finally:
        target.close()


def test_scalar_cache_uses_one_mapping_for_each_cold_open(tmp_path):
    from fsspec.implementations.cache_mapper import AbstractCacheMapper

    class AlternatingMapper(AbstractCacheMapper):
        def __init__(self):
            self.calls = []

        def __call__(self, path):
            self.calls.append(path)
            return f"slot-{len(self.calls) % 2}"

    mapper = AlternatingMapper()
    target, cache = _cached_fs(tmp_path, check_files=False, cache_mapper=mapper)
    try:
        target.pipe_file("/a", b"AAAA")
        target.pipe_file("/b", b"BBBB")
        with cache.open("/a", "rb", block_size=4) as first:
            assert first.read() == b"AAAA"
            with cache.open("/b", "rb", block_size=4) as second:
                assert second.read() == b"BBBB"
                first.seek(0)
                assert first.read() == b"AAAA"
        assert mapper.calls == ["/a", "/b"]
        assert cache._mapper is mapper
    finally:
        target.close()


def test_first_lazy_blockcache_validates_authority_and_registers_invalidation(tmp_path):
    root = tmp_path / "remote"
    root.mkdir()
    (root / "data").write_bytes(b"old")
    code = """
import sys

import fsspec

phase, root, cache = sys.argv[1:]
assert "nfs4fs" not in sys.modules
if phase == "seed":
    import nfs4fs
cached = fsspec.filesystem(
    "blockcache",
    target_protocol="nfs4",
    target_options={"host": "server-a", "backend": "dummy", "dummy_root": root},
    cache_storage=cache,
    check_files=False,
)
assert "nfs4fs" in sys.modules
try:
    if phase == "seed":
        with cached.open("/data") as file:
            assert file.read() == b"old"
    else:
        if phase == "invalidation":
            cached.fs.pipe_file("/data", b"new")
            with cached.open("/data") as file:
                assert file.read() == b"new"
        else:
            try:
                with cached.open("nfs4://server-b/data"):
                    raise AssertionError("foreign authority was admitted")
            except ValueError as error:
                assert "URL authority" in str(error)
finally:
    cached.fs.close()
"""
    cache = tmp_path / "cache"
    for phase in ("seed", "authority", "invalidation"):
        subprocess.run(
            [sys.executable, "-c", code, phase, str(root), str(cache)],
            check=True,
            timeout=10,
        )


@pytest.mark.parametrize(
    "layers",
    [
        ("filecache",),
        ("simplecache",),
        ("filecache", "simplecache"),
        ("simplecache", "filecache"),
    ],
)
def test_direct_whole_file_caches_reject_foreign_authority(tmp_path, dummy_fs, layers):
    dummy_fs.pipe_file("/data", b"source")
    cached = dummy_fs
    for index, layer in enumerate(layers):
        cached = fsspec.filesystem(
            layer,
            fs=cached,
            cache_storage=str(tmp_path / f"layer-{index}"),
            skip_instance_cache=True,
        )
    with cached.open(f"nfs4://{dummy_fs.host}/data", "rb") as file:
        assert file.read() == b"source"
    for mode in ("rb", "wb"):
        with pytest.raises(ValueError, match="URL authority"):
            with cached.open("nfs4://foreign.invalid/data", mode):
                pytest.fail("foreign authority was admitted")
    assert dummy_fs.cat_file("/data") == b"source"


def test_metadata_snapshot_is_private_and_checks_contents(tmp_path, monkeypatch):
    target, cached = _cached_fs(tmp_path, check_files=False)
    with target:
        target.pipe_file("/data", b"abcdefghijkl")
        with cached.open("/data", "rb", block_size=4) as reader:
            assert reader.read(4) == b"abcd"
        filename = tmp_path / "cache" / "cache"
        original = filename.read_text()
        stamp = filename.stat()
        loads = json.loads
        calls = []

        def record(text, **kwargs):
            calls.append(text)
            return loads(text, **kwargs)

        monkeypatch.setattr(json, "loads", record)
        cached.load_cache()
        cached.load_cache()
        record_a = cached._metadata.cached_files[-1]["/data"]
        record_a["blocks"].add(2)
        record_a["identity"].clear()
        record_a["size"] = 99
        calls.clear()
        cached.load_cache()
        record_b = cached._metadata.cached_files[-1]["/data"]
        assert not calls
        assert record_b["blocks"] == {0}
        assert record_b["identity"]
        assert record_b["size"] == 12

        # Same inode, length and timestamps, different block coverage.
        updated = original.replace('"blocks":[0]', '"blocks":[1]')
        assert updated != original
        filename.write_text(updated)
        os.utime(filename, ns=(stamp.st_atime_ns, stamp.st_mtime_ns))
        cached.load_cache()
        assert calls == [updated]
        assert cached._metadata.cached_files[-1]["/data"]["blocks"] == {1}


def test_cache_reload_does_not_share_nested_metadata_extensions(tmp_path):
    target, cache = _cached_fs(tmp_path, check_files=False)
    with target:
        filename = tmp_path / "cache" / "cache"
        entry = {"fn": "data", "blocks": True, "extra": {"labels": ["a"]}}
        filename.write_text(json.dumps({"/data": entry}))
        for _ in range(4):
            cache.load_cache()
            detail = cache._metadata.cached_files[-1]["/data"]
            assert detail == entry
            detail["extra"]["labels"].append("b")


@pytest.mark.parametrize("replacement", ["clear", "oversized", "many-records"])
def test_unused_metadata_snapshot_releases_block_sets(
    tmp_path, monkeypatch, replacement
):
    import weakref

    from vfsi_fsspec import _blockcache

    target, cache = _cached_fs(tmp_path, check_files=False)
    with target:
        filename = tmp_path / "cache" / "cache"
        filename.write_text(json.dumps({"/data": {"fn": "data", "blocks": [0]}}))
        copy_records = _blockcache._copy_cache_records
        templates = []

        def observe(records):
            templates.append(weakref.ref(records["/data"]["blocks"]))
            return copy_records(records)

        monkeypatch.setattr(_blockcache, "_copy_cache_records", observe)
        cache.load_cache()
        cache.load_cache()
        assert templates[-1]() == {0}

        if replacement == "clear":
            cache.clear_cache()
        else:
            if replacement == "oversized":
                records = {"/big": {"fn": "big", "extra": "x" * (256 * 1024)}}
            else:
                records = {str(i): {"fn": str(i)} for i in range(1025)}
            filename.write_text(json.dumps(records))
            cache.load_cache()
        assert templates[-1]() is None
