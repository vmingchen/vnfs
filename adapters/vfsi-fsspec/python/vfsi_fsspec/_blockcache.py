"""Compatibility fixes for fsspec's persistent block-cache wrapper.

The fixes are deliberately scoped to ``CachingFileSystem`` instances backed
by registered VFSI adapters. They can be removed after the supported fsspec
floor contains equivalent generation and mmap-boundary fixes.
"""

import errno
import fcntl
import hashlib
import inspect
import json
import os
import shutil
import tempfile
import threading
import time
import uuid
import weakref
from contextlib import ExitStack, contextmanager, suppress
from contextvars import ContextVar
from functools import partial
from glob import has_magic

from fsspec import core as fsspec_core
from fsspec import registry
from fsspec.caching import BaseCache, MMapCache
from fsspec.core import OpenFile, OpenFiles, get_compression
from fsspec.exceptions import BlocksizeMismatchError
from fsspec.implementations.cache_mapper import HashCacheMapper
from fsspec.implementations.cached import (
    CachingFileSystem,
    SimpleCacheFileSystem,
    WholeFileCacheFileSystem,
)
from fsspec.transaction import Transaction

from ._caching import _Nfs4MMapCache
from ._fs import (
    _SCALAR_CACHE_SETUP,
    VfsiFileSystem,
    _AuthorityPath,
    _close_open_file_chain,
    _close_reader_on_exit,
    _enter_individually,
    _handle_identity,
    _is_buffer_group_exit,
    _normalize_mode,
    _open_file_entry,
    _open_with_wrappers,
    _OpenFileChains,
    _oserror,
    _OwnedStream,
    _prefer_group_error,
    _rebase_error,
    _require_size,
    _stale_handle_error,
    _stock_open_files,
    _VectorOpenFiles,
    _VfsiTransaction,
)

_CACHE_FORMAT_KEY = "nfs4fs_blockcache_format"
_CACHE_SERVER_KEY = "vfsi_server_identity"
_CACHE_FORMAT = 1
_MAX_FAST_JSON_BLOCKS = 4096
_MAX_FAST_JSON_RECORDS = 128
_MAX_SNAPSHOT_CHARS = 256 * 1024
_MAX_SNAPSHOT_RECORDS = 1024
_MAX_BLOCKS_PER_SMALL_RECORD = _MAX_FAST_JSON_BLOCKS // _MAX_FAST_JSON_RECORDS
_CACHE_LOCK_NAME = ".vfsi-cache.lock"
_SEED_INVALIDATIONS_NAME = ".vfsi-invalidated-seeds.json"
_PATCH_MARKER = "_nfs4fs_blockcache_compat"
_INSTALL_LOCK = threading.RLock()
_TARGET_TYPES = ()
_INVALID_CACHE_FORMAT = -1
_LOCKS_GUARD = threading.RLock()
_STORAGE_LOCKS = weakref.WeakValueDictionary()
_ACTIVE_LOCK_FDS = set()
_HELD_STORAGE = threading.local()
_CACHE_METADATA_OPEN = ContextVar("vfsi_cache_metadata_open", default=None)
_CACHE_GENERATION_OPEN = ContextVar("vfsi_cache_generation_open", default=None)
_CACHE_GROUP_CLOSE = ContextVar("vfsi_cache_group_close", default=None)


class _VfsiHashCacheMapper(HashCacheMapper):
    """Hash Unix filenames losslessly, preserving the default mapper identity."""

    def __call__(self, path):
        return hashlib.sha256(path.encode("utf-8", "surrogateescape")).hexdigest()

    def __eq__(self, other):
        return type(other) in (HashCacheMapper, type(self))

    def __hash__(self):
        return hash(HashCacheMapper)


def _before_fork():
    _LOCKS_GUARD.acquire()


def _after_fork_parent():
    _LOCKS_GUARD.release()


def _after_fork_child():
    global _LOCKS_GUARD, _STORAGE_LOCKS, _ACTIVE_LOCK_FDS, _HELD_STORAGE
    for fd in _ACTIVE_LOCK_FDS:
        os.close(fd)
    _LOCKS_GUARD = threading.RLock()
    _STORAGE_LOCKS = weakref.WeakValueDictionary()
    _ACTIVE_LOCK_FDS = set()
    _HELD_STORAGE = threading.local()


if hasattr(os, "register_at_fork"):
    os.register_at_fork(
        before=_before_fork,
        after_in_parent=_after_fork_parent,
        after_in_child=_after_fork_child,
    )


def _cache_path(cache_fs, path):
    path = cache_fs._strip_protocol(path)
    return cache_fs.fs._checked_strip_protocol(path)


def _metadata_version(attrs):
    return attrs.st_dev, attrs.st_ino, attrs.st_size, attrs.st_mtime_ns


def _copy_cache_records(records):
    # fsspec mutates records and block sets, including on reader close.
    result = {}
    for path, record in records.items():
        detail = record.copy()
        if isinstance(detail.get("blocks"), set):
            detail["blocks"] = detail["blocks"].copy()
        if isinstance(detail.get("identity"), list):
            detail["identity"] = detail["identity"].copy()
        result[path] = detail
    return result


def _native_store(cache_fs):
    if type(cache_fs) is CachingFileSystem:
        fields = object.__getattribute__(cache_fs, "__dict__")
        return getattr(
            fields.get("fs", fields.get("_vfsi_initial_target")), "_memory_cache", None
        )
    return None


def _load_json_metadata(filename, *, seed_versions=None, snapshot=None, store=None):
    # Always use JSON, including on versions of fsspec that accept pickle.
    try:
        seed = seed_versions is not None and filename in seed_versions
        if store is not None:
            data, version = store.read_index(filename)
            text = data.decode("utf-8")
            del data
        else:
            with open(filename, encoding="utf-8") as file:
                text = file.read()
                if seed:
                    version = _metadata_version(os.fstat(file.fileno()))
        if snapshot is not None:
            if len(text) > _MAX_SNAPSHOT_CHARS:
                snapshot.clear()
                snapshot = None
            elif snapshot.get("text") != text:
                snapshot.clear()
            elif (cached := snapshot.get("records")) is not None:
                return _copy_cache_records(cached)
        records = json.loads(text)
        if snapshot is None:
            del text
        if seed:
            seed_versions[filename] = version
        if not isinstance(records, dict):
            raise ValueError("Cache metadata must map paths to records")
        names = set()
        collisions = set()
        for detail in records.values():
            if not isinstance(detail, dict):
                raise ValueError("Cache metadata must map paths to records")
            name = detail.get("fn")
            if isinstance(name, str):
                if "/" in name or not name:
                    name = os.path.normpath(name)
                if name in names:
                    collisions.add(name)
                names.add(name)
            blocks = detail.get("blocks")
            if isinstance(blocks, list):
                try:
                    detail["blocks"] = set(blocks)
                except TypeError as error:
                    raise ValueError("Cache block entries must be hashable") from error
    except ValueError as error:
        raise ValueError(
            f"Invalid JSON metadata in persistent cache {filename!r}"
        ) from error
    if collisions:
        # Cache versions that used the mapper directly could publish several
        # objects into one backing file. None of those records can be trusted.
        records = {
            path: detail
            for path, detail in records.items()
            if not isinstance(detail.get("fn"), str)
            or os.path.normpath(detail["fn"]) not in collisions
        }
    # Keep one small snapshot per single-layer wrapper. Compare actual
    # contents, since another writer may reuse timestamps and filenames.
    if snapshot is not None and len(records) <= _MAX_SNAPSHOT_RECORDS:
        # Defer building a template until a second load sees the same data.
        # Cold fills and active writers typically replace the index each time.
        if not snapshot:
            snapshot["text"] = text
        elif all(
            not isinstance(value, (list, dict))
            or (
                key == "identity"
                and isinstance(value, list)
                and all(type(v) is int for v in value)
            )
            for detail in records.values()
            for key, value in detail.items()
        ):
            snapshot["records"] = records
            return _copy_cache_records(records)
    return records


def _index_chunks(records):
    """Preserve fsspec JSON and bound the encoder for large sparse indexes."""
    encoder = json.JSONEncoder(separators=(",", ":"))
    if len(records) <= _MAX_FAST_JSON_RECORDS and all(
        (blocks := detail.get("blocks")) is True
        or (type(blocks) is list and len(blocks) <= _MAX_BLOCKS_PER_SMALL_RECORD)
        for detail in records.values()
    ):
        yield encoder.encode(records)
        return
    yield "{"
    for index, (path, detail) in enumerate(records.items()):
        if index:
            yield ","
        yield encoder.encode(path)
        yield ":"
        blocks = detail.get("blocks")
        if isinstance(blocks, list) and len(blocks) > _MAX_FAST_JSON_BLOCKS:
            # Keep writes to the extension bounded without a call per integer.
            pieces = []
            for piece in encoder.iterencode(detail):
                pieces.append(piece)
                if len(pieces) == 1024:
                    yield "".join(pieces)
                    pieces.clear()
            if pieces:
                yield "".join(pieces)
        else:
            yield encoder.encode(detail)
    yield "}"


def _save_json_metadata(records, filename, *, store=None):
    chunks = _index_chunks(records)
    if store is not None:
        store.save_index(filename, (piece.encode("utf-8") for piece in chunks))
        return
    file = tempfile.NamedTemporaryFile(
        mode="w",
        encoding="utf-8",
        dir=os.path.dirname(filename) or ".",
        prefix=os.path.basename(filename) + "-",
        delete=False,
    )
    try:
        with ExitStack() as stack:
            stack.push(partial(_close_reader_on_exit, file))
            file.writelines(chunks)
        os.replace(file.name, filename)
    except BaseException as primary:
        try:
            os.unlink(file.name)
        except FileNotFoundError:
            pass
        except BaseException as cleanup:
            raise primary from cleanup
        raise


def _save_writable_metadata(cache_fs):
    """Replace, rather than merge, the writable cache metadata generation."""
    metadata = cache_fs._metadata
    serializable = {}
    for path, detail in metadata.cached_files[-1].items():
        stored = detail.copy()
        if isinstance(stored.get("blocks"), set):
            stored["blocks"] = list(stored["blocks"])
        serializable[path] = stored
    metadata._save(serializable, os.path.join(cache_fs.storage[-1], "cache"))
    cache_fs.last_cache = time.time()
    cache_fs._cache_size = None


def _backing_path(cache_fs, detail, storage=None):
    storage = os.path.realpath(cache_fs.storage[-1] if storage is None else storage)
    name = detail["fn"]
    candidate = os.path.join(storage, name)
    # A single ordinary leaf under the resolved directory needs only the
    # final symlink check. Keep full resolution for custom mapper paths.
    if (
        name
        and "/" not in name
        and "\x00" not in name
        and name not in (".", "..", "cache", _CACHE_LOCK_NAME, _SEED_INVALIDATIONS_NAME)
        and not os.path.islink(candidate)
    ):
        return candidate
    resolved = os.path.realpath(candidate)
    if (
        os.path.islink(candidate)
        or os.path.commonpath([storage, resolved]) != storage
        or resolved
        in (
            storage,
            os.path.join(storage, "cache"),
            os.path.join(storage, _CACHE_LOCK_NAME),
            os.path.join(storage, _SEED_INVALIDATIONS_NAME),
        )
    ):
        raise ValueError("unsafe path in fsspec block-cache metadata")
    return candidate


def _record_backing_path(cache_fs, path, detail, filename):
    """Validate the selected filename and identify its storage layer."""
    for index, (storage, records) in enumerate(
        zip(cache_fs.storage, cache_fs._metadata.cached_files)
    ):
        selected = records.get(path)
        if (
            selected is not None
            and selected.get("fn") == detail["fn"]
            and os.path.join(storage, detail["fn"]) == filename
        ):
            return index, _backing_path(cache_fs, detail, storage=storage)
    raise ValueError("unsafe path in fsspec block-cache metadata")


def _persisted_backing_paths(cache_fs):
    """Read durable references without filtering records that share a backing."""
    storage = cache_fs.storage[-1]
    try:
        records = _read_document(cache_fs, os.path.join(storage, "cache"))
        if not isinstance(records, dict) or any(
            not isinstance(record, dict) or not isinstance(record.get("fn"), str)
            for record in records.values()
        ):
            return None
        return {
            os.path.realpath(os.path.join(storage, record["fn"]))
            for record in records.values()
        }
    except FileNotFoundError:
        return set()
    except (OSError, ValueError):
        return None


def _generation(detail):
    return detail.get("fn"), detail.get("time"), detail.get("uid")


def _seed_invalidations_path(cache_fs):
    return os.path.join(cache_fs.storage[-1], _SEED_INVALIDATIONS_NAME)


def _read_document(cache_fs, filename):
    store = _native_store(cache_fs)
    if store is not None:
        data, _ = store.read_index(filename)
        return json.loads(data.decode("utf-8"))
    with open(filename, encoding="utf-8") as file:
        return json.load(file)


def _load_seed_invalidations(cache_fs):
    filename = _seed_invalidations_path(cache_fs)
    try:
        records = _read_document(cache_fs, filename)
    except FileNotFoundError:
        return {}
    try:
        for paths in records.values():
            for path, generation in paths.items():
                if not isinstance(generation, list) or len(generation) != 3:
                    raise ValueError("invalid seed generation")
                paths[path] = tuple(generation)
    except (AttributeError, ValueError) as error:
        raise ValueError(f"Invalid seed invalidations in {filename!r}") from error
    return records


def _filter_readonly_generations(cache_fs, *, include_partial_seeds=False):
    """Skip seed records that we cannot use without updating the seed cache."""
    fields = object.__getattribute__(cache_fs, "__dict__")
    invalidated = fields.get("_vfsi_readonly_invalidated", {})
    persisted = fields.get("_vfsi_seed_invalidations", {})
    for storage, records in zip(
        cache_fs.storage[:-1], cache_fs._metadata.cached_files[:-1]
    ):
        storage = os.path.realpath(storage)
        rejected = invalidated.get(storage, {})
        committed = persisted.get(storage, {})
        stale = [
            path
            for path, detail in records.items()
            if (
                not include_partial_seeds
                and (detail.get("blocks") is not True or detail.get("size") is None)
            )
            or detail.get(_CACHE_FORMAT_KEY) == _INVALID_CACHE_FORMAT
            or rejected.get(path) == _generation(detail)
            or committed.get(path) == _generation(detail)
        ]
        for path in stale:
            del records[path]


def _invalidate_readonly_generation(cache_fs, layer, path, *, persisted=None):
    storage = os.path.realpath(cache_fs.storage[layer])
    detail = cache_fs._metadata.cached_files[layer].pop(path)
    fields = object.__getattribute__(cache_fs, "__dict__")
    invalidated = fields.setdefault("_vfsi_readonly_invalidated", {})
    generation = _generation(detail)
    invalidated.setdefault(storage, {})[path] = generation
    if persisted is not None:
        persisted.setdefault(storage, {})[path] = generation


def _publish_generations(cache_fs, records, previous):
    """Allocate private backing files before publishing replacement metadata."""
    created = []
    writing_metadata = False
    try:
        store = _native_store(cache_fs)
        for record in records:
            if store is not None:
                store.create_backing(record["filename"], record["detail"]["size"])
                created.append(record["filename"])
                continue
            with open(record["filename"], "xb") as file:
                created.append(record["filename"])
                file.truncate(record["detail"]["size"])
        writing_metadata = True
        _save_writable_metadata(cache_fs)
    except BaseException as primary:
        try:
            persisted = (
                _persisted_backing_paths(cache_fs) if writing_metadata else set()
            )
            unpublished = (
                [name for name in created if os.path.realpath(name) not in persisted]
                if persisted is not None
                else []
            )
            retired = []
            if persisted:
                for record in records:
                    old = record.get("old_filename")
                    if (
                        old is not None
                        and os.path.realpath(record["filename"]) in persisted
                        and os.path.realpath(old) not in persisted
                    ):
                        retired.append(old)
        except BaseException as cleanup:
            if primary.__cause__ is None:
                raise primary from cleanup
            raise primary
        if persisted is not None and len(unpublished) == len(created):
            writable = cache_fs._metadata.cached_files[-1]
            writable.clear()
            writable.update(previous)
        cleanup = None
        for filename in (*unpublished, *retired):
            try:
                os.remove(filename)
            except FileNotFoundError:
                pass
            except BaseException as error:
                cleanup = cleanup or error
        if cleanup is not None and primary.__cause__ is None:
            raise primary from cleanup
        raise
    # Retiring published generations only unlinks their names. Existing mmap
    # readers retain their own inode, which must never be truncated in place.
    retirement_error = None
    for record in records:
        filename = record.get("old_filename")
        if filename is not None and filename != record["filename"]:
            try:
                os.remove(filename)
            except FileNotFoundError:
                pass
            except BaseException as error:
                if retirement_error is None:
                    retirement_error = error
    if retirement_error is not None:
        raise retirement_error


def _seed_size_matches(detail, filename):
    size = detail.get("size")
    try:
        return size is not None and os.path.getsize(filename) == size
    except OSError:
        return False


def _reset_stale_generation(cache_fs, path):
    # Scalar setup just reloaded the index under the storage lock. Reuse
    # the grouped validator for ordinary hits without a source UID probe.
    if (
        type(cache_fs) is CachingFileSystem
        and len(cache_fs.storage) == 1
        and not cache_fs.check_files
    ):
        detail, filename = _cached_generation(cache_fs, path, time.time())
        if detail is not None:
            return detail, filename
    server = cache_fs.fs._cache_server_identity()
    selected_writable = None
    raw = cache_fs._metadata.check_file(path, None)
    if raw:
        valid = cache_fs._check_file(path)
        if not valid or valid[1] != raw[1]:
            _record_backing_path(cache_fs, path, *raw)
        while valid:
            layer, selected = _record_backing_path(cache_fs, path, *valid)
            detail = valid[0]
            same_server = detail.get(_CACHE_SERVER_KEY) == server
            if layer == len(cache_fs.storage) - 1:
                if same_server:
                    selected_writable = selected
                break

            if same_server and _seed_size_matches(detail, selected):
                return detail, selected
            # Ignore unsuitable seeds without writing their storage.
            _invalidate_readonly_generation(cache_fs, layer, path)
            valid = cache_fs._check_file(path)

    writable_detail = cache_fs._metadata.cached_files[-1].get(path)
    if writable_detail is None:
        return None, None
    backing_file = selected_writable or _backing_path(cache_fs, writable_detail)
    if selected_writable is not None and (
        writable_detail.get(_CACHE_FORMAT_KEY) == _CACHE_FORMAT
    ):
        try:
            if os.path.getsize(backing_file) == writable_detail.get("size"):
                return writable_detail, backing_file
        except FileNotFoundError:
            pass

    # Rotate existing metadata even if its backing is gone. Reusing fsspec's
    # default filename can merge completed blocks from an older generation.
    info = cache_fs.fs.info(path)
    replacement = writable_detail.copy()
    replacement.update(
        {
            "fn": f"vfsi-{uuid.uuid4().hex}",
            "blocks": set(),
            "size": _require_size(info, path),
            "time": time.time(),
            "uid": cache_fs.fs._ukey_from_info(info),
            "identity": _handle_identity(info),
            _CACHE_FORMAT_KEY: _CACHE_FORMAT,
            _CACHE_SERVER_KEY: server,
        }
    )
    replacement.pop("blocksize", None)
    previous = cache_fs._metadata.cached_files[-1].copy()
    cache_fs._metadata.cached_files[-1][path] = replacement
    filename = _backing_path(cache_fs, replacement)
    _publish_generations(
        cache_fs,
        [
            {
                "filename": filename,
                "detail": replacement,
                "old_filename": backing_file,
            }
        ],
        previous,
    )
    return replacement, filename


def _check_cache_identity(cache_fs, detail, file, path, *, index=None):
    raw = getattr(file, "_raw", None)
    expected = detail.get("identity")
    if raw is not None and expected is not None and tuple(expected) != raw._identity:
        error = _oserror(_stale_handle_error(path), path, index=index)
        _reject_stale_generation(cache_fs, path, detail, error)


def _reject_stale_generation(cache_fs, path, detail, error):
    if cache_fs._metadata.cached_files[-1].get(path) is detail:
        # Keep the backing for open readers. The next lookup will
        # rotate this exact generation even with check_files disabled.
        detail[_CACHE_FORMAT_KEY] = _INVALID_CACHE_FORMAT
        try:
            _save_writable_metadata(cache_fs)
        except OSError as cleanup:
            raise error from cleanup
    raise error


def _mmap_blocks(cache_fs, path, detail, blocks=None):
    # Keep one live set per writable generation even when metadata is
    # reloaded. The open mmaps and current metadata own its lifetime.
    fields = object.__getattribute__(cache_fs, "__dict__")
    active = fields.get("_vfsi_open_mmap_blocks")
    if active is None:
        if blocks is None:
            return None
        active = fields["_vfsi_open_mmap_blocks"] = weakref.WeakValueDictionary()
    key = path, _generation(detail), detail.get("blocksize")
    live = active.get(key)
    if blocks is None:
        return live
    if live is None:
        active[key] = blocks
        return blocks
    live.update(blocks)
    return live


class _NativeSparseCache(_Nfs4MMapCache):
    """Keep the fsspec block map while Rust pins the sparse inode."""

    def __init__(self, cache_fs, path, file, filename, detail, *, index=None):
        # OPEN already supplied descriptor attributes. Calling file.size
        # before attaching a cache would issue a fresh GETATTR per reader.
        size = file._buffer_size
        if size != detail["size"]:
            error = OSError(
                errno.ESTALE, "source size changed during cache open", file.path
            )
            if index is not None:
                error = _oserror(error, path, index=index)
            _reject_stale_generation(cache_fs, path, detail, error)
        BaseCache.__init__(self, file.blocksize, file._fetch_range, size)
        self.blocks = detail["blocks"]
        self.location = filename
        self.multi_fetcher = file._fetch_ranges
        self.cache = _native_store(cache_fs).open_backing(filename, size)


def _open_native_partial(
    cache_fs,
    path,
    detail,
    filename,
    mode="rb",
    block_size=None,
    autocommit=True,
    cache_options=None,
    **kwargs,
):
    kwargs.pop("size", None)
    kwargs.pop("cache_type", None)
    file = cache_fs.fs._open(
        path,
        mode=mode,
        block_size=block_size,
        autocommit=autocommit,
        cache_type="none",
        cache_options=cache_options,
        **kwargs,
    )
    close = file.close
    try:
        file.cache = _NativeSparseCache(cache_fs, path, file, filename, detail)
        file.cache_type = "mmap"
        _mark_compatible_cache(cache_fs, path, file)
        file.close = lambda: cache_fs.close_and_update(file, close)
        return file
    except BaseException as error:
        _close_failed_cache_reader(file, close, type(error), error, error.__traceback__)
        raise


def _mark_compatible_cache(cache_fs, path, file):
    cache = getattr(file, "cache", None)
    if isinstance(cache, MMapCache):
        # LocalFileSystem establishes its descriptor during open(), so an
        # already-open cache handle remains usable after rename or unlink.
        # Ensure an already-open cache handle retains its native descriptor
        # across rename or unlink, including wrapper-created file objects.
        raw = getattr(file, "_raw", None)
        if raw is not None:
            raw._ensure_open()
            # fsspec's path-based multi_fetcher can switch objects after OPEN.
            cache.multi_fetcher = file._fetch_ranges
    detail = cache_fs._metadata.cached_files[-1].get(path)
    if detail is not None:
        _check_cache_identity(cache_fs, detail, file, path)
    if isinstance(cache, MMapCache) and not isinstance(cache, _Nfs4MMapCache):
        cache.__class__ = _Nfs4MMapCache
        block_count = (cache.size + cache.blocksize - 1) // cache.blocksize
        cache.blocks.intersection_update(range(block_count))
    if isinstance(cache, _Nfs4MMapCache):
        file._vfsi_cache_initial_blocks = len(cache.blocks)

    if detail is not None:
        changed = False
        identity = getattr(getattr(file, "_raw", None), "_identity", None)
        if identity is not None and tuple(detail.get("identity") or ()) != identity:
            detail["identity"] = identity
            changed = True
        if detail.get(_CACHE_FORMAT_KEY) != _CACHE_FORMAT:
            detail[_CACHE_FORMAT_KEY] = _CACHE_FORMAT
            changed = True
        server = cache_fs.fs._cache_server_identity()
        if server is not None and detail.get(_CACHE_SERVER_KEY) != server:
            detail[_CACHE_SERVER_KEY] = server
            changed = True
        # fsspec 2024.12 does not add size to scalar blockcache metadata.
        # Persist it so compatibility checks do not discard a valid partial
        # generation, its block size, or its populated block set on reopen.
        file_size = getattr(file, "size", None)
        if file_size is not None and detail.get("size") != file_size:
            detail["size"] = file_size
            changed = True
        if isinstance(cache, MMapCache) and detail.get("blocksize") != file.blocksize:
            detail["blocksize"] = file.blocksize
            changed = True
        if changed:
            _save_writable_metadata(cache_fs)
        file._vfsi_cache_generation = _generation(detail)
        if isinstance(cache, _Nfs4MMapCache) and isinstance(detail["blocks"], set):
            cache.blocks = detail["blocks"] = _mmap_blocks(
                cache_fs, path, detail, cache.blocks
            )


def _abandon_cache_reader(file, primary):
    # Any deferred native CLOSE is pool-owned. Release the local mapping
    # without retrying metadata writes or waiting on a native CLOSE retry.
    file.closed = True
    try:
        file._close_read_cache()
    except BaseException as cleanup:
        if primary is not cleanup and primary.__cause__ is None:
            primary.__cause__ = cleanup


def _close_failed_cache_reader(file, close, exc_type, error, traceback):
    # fsspec can attach an mmap and replace close before metadata saving fails.
    cache = getattr(file, "cache", None)
    if type(cache) is MMapCache:
        cache.__class__ = _Nfs4MMapCache
    try:
        _close_reader_on_exit(file, exc_type, error, traceback, close=close)
    except BaseException as primary:
        _abandon_cache_reader(file, primary)
        raise


def _block_update(cache_fs, file, cache):
    # The regular close may release the cache before a group publishes.
    return (
        cache_fs._strip_protocol(file.path),
        getattr(file, "_vfsi_cache_generation", None),
        getattr(cache, "blocks", None),
        (file.size + file.blocksize - 1) // file.blocksize,
    )


def _update_complete_blocks(cache_fs, updates):
    """Merge completed ranges into the current writable generation."""
    cache_fs.load_cache()
    records = cache_fs._metadata.cached_files[-1]
    changed = False
    for path, generation, blocks, block_count in updates:
        detail = records.get(path)
        if (
            detail is None
            or generation != _generation(detail)
            or detail.get(_CACHE_FORMAT_KEY) == _INVALID_CACHE_FORMAT
        ):
            # A different wrapper/process may have replaced this generation
            # after the reader opened. Its block set belongs to the old file.
            continue
        persisted = detail["blocks"]
        if persisted is True:
            continue
        if blocks is True:
            detail["blocks"] = True
            changed = True
            continue
        if blocks is not None and not persisted.issuperset(blocks):
            persisted.update(blocks)
            changed = True
        if len(persisted) >= block_count and all(
            block in persisted for block in range(block_count)
        ):
            detail["blocks"] = True
            changed = True
    if changed:
        try:
            _save_writable_metadata(cache_fs)
        except (NameError, OSError):
            # Persistence is best-effort during close.
            pass


def _reuse_generation_blocksize(detail, args, kwargs):
    """Keep a partial generation's block size across scalar reopens.

    LocalFileSystem ignores a later ``block_size`` request because its opener
    retains the same native block size. Mirror that public behavior while
    preserving fsspec's requirement that a partial persistent-cache
    generation has exactly one block size.
    """
    if detail is None or detail["blocks"] is True:
        return args, kwargs
    blocksize = detail.get("blocksize")
    if blocksize is None:
        return args, kwargs
    args = list(args)
    kwargs = dict(kwargs)
    if len(args) >= 2:
        args[1] = blocksize
    else:
        kwargs["block_size"] = blocksize
    return tuple(args), kwargs


@contextmanager
def _cache_lock(cache_fs):
    """Serialize one writable cache generation across wrappers and processes."""
    storage = os.path.realpath(cache_fs.storage[-1])
    with _LOCKS_GUARD:
        lock = _STORAGE_LOCKS.get(storage)
        if lock is None:
            lock = threading.RLock()
            _STORAGE_LOCKS[storage] = lock
    with lock:
        held = getattr(_HELD_STORAGE, "depth", None)
        if held is None:
            held = {}
            _HELD_STORAGE.depth = held
        if storage in held:
            held[storage] += 1
            try:
                yield
            finally:
                held[storage] -= 1
            return
        os.makedirs(storage, exist_ok=True)
        with _LOCKS_GUARD:
            fd = os.open(
                os.path.join(storage, _CACHE_LOCK_NAME), os.O_CREAT | os.O_RDWR, 0o600
            )
            _ACTIVE_LOCK_FDS.add(fd)
        acquired = False
        try:
            fcntl.flock(fd, fcntl.LOCK_EX)
            acquired = True
            held[storage] = 1
            try:
                yield
            finally:
                held.pop(storage, None)
        finally:
            try:
                if acquired:
                    fcntl.flock(fd, fcntl.LOCK_UN)
            finally:
                # close also releases the kernel lock if explicit unlock fails.
                with _LOCKS_GUARD:
                    _ACTIVE_LOCK_FDS.discard(fd)
                    os.close(fd)


def _invalidate_registered_paths(
    cache_fs,
    paths,
    subtrees=False,
    identities=(),
    uncertain=False,
    *,
    resolve_final_links=False,
):
    """Invalidate future opens without disrupting already-open mmap handles."""
    with _cache_lock(cache_fs), ExitStack() as cleanup:
        # Multiple CachingFileSystem wrappers may share one writable storage
        # directory. cache_check=0 intentionally disables fsspec's automatic
        # reload, so refresh here before replacing shared generation metadata.
        # A different wrapper may later complete a seed that is partial now.
        fields = object.__getattribute__(cache_fs, "__dict__")
        marker = "_vfsi_include_partial_seeds"
        previous = fields.get(marker, False)
        fields[marker] = True
        cleanup.callback(_filter_readonly_generations, cache_fs)
        try:
            cache_fs.load_cache()
        finally:
            fields[marker] = previous
        locations = cache_fs._metadata.cached_files
        canonical = {}
        dependencies = {}
        leaf_identities = {}
        candidates = {path for records in locations for path in records}
        if subtrees and candidates and "/" not in paths and not uncertain:
            canonical, unknown = cache_fs.fs._canonical_namespace_paths(
                candidates,
                follow_final=resolve_final_links,
                dependencies=dependencies,
                leaf_identities=leaf_identities if resolve_final_links else None,
            )
            uncertain = uncertain or unknown

        def affected(candidate, detail):
            identity = detail.get("identity")
            if uncertain or (
                identities and (identity is None or tuple(identity) in identities)
            ):
                return True
            if candidate in leaf_identities:
                current = leaf_identities[candidate]
                if current is None or (
                    identity is not None and tuple(identity) != current
                ):
                    # An alternate spelling can resolve to a replacement inode.
                    return True
            entries = dependencies.get(candidate, {})
            if any(identity in identities for identity in entries.values()):
                return True
            names = {candidate, canonical.get(candidate, candidate), *entries}
            for path in paths:
                for name in names:
                    if name == path:
                        return True
                    if subtrees and (
                        path == "/" or name.startswith(path.rstrip("/") + "/")
                    ):
                        return True
            return False

        changed = False
        seed_changed = False
        persisted = fields.setdefault("_vfsi_seed_invalidations", {})
        for index, records in enumerate(locations):
            for path, detail in list(records.items()):
                if not affected(path, detail):
                    continue
                if index < len(locations) - 1:
                    # Earlier locations are read-only. Their records precede
                    # writable replacements during lookup, so hide this exact
                    # generation in the shared writable layer as well.
                    _invalidate_readonly_generation(
                        cache_fs, index, path, persisted=persisted
                    )
                    seed_changed = True
                elif detail.get(_CACHE_FORMAT_KEY) != _INVALID_CACHE_FORMAT:
                    detail[_CACHE_FORMAT_KEY] = _INVALID_CACHE_FORMAT
                    changed = True
        if seed_changed:
            _save_json_metadata(
                persisted,
                _seed_invalidations_path(cache_fs),
                store=_native_store(cache_fs),
            )
        if changed:
            _save_writable_metadata(cache_fs)


def _pop_writable_cache_file(cache_fs, path):
    """Remove one writable generation without fsspec's merge-on-save."""
    normalized = _cache_path(cache_fs, path)
    server = cache_fs.fs._cache_server_identity()
    with _cache_lock(cache_fs):
        cache_fs.load_cache()
        selected = cache_fs._metadata.check_file(normalized, None)
        while selected:
            layer, filename = _record_backing_path(cache_fs, normalized, *selected)
            if layer == len(cache_fs.storage) - 1:
                break
            if selected[0].get(_CACHE_SERVER_KEY) == server and _seed_size_matches(
                selected[0], filename
            ):
                raise PermissionError(
                    "Can only delete cached file in last, writable cache location"
                )
            _invalidate_readonly_generation(cache_fs, layer, normalized)
            selected = cache_fs._metadata.check_file(normalized, None)
        writable = cache_fs._metadata.cached_files[-1]
        detail = writable.get(normalized)
        if detail is None or detail.get(_CACHE_SERVER_KEY) != server:
            return
        filename = _backing_path(cache_fs, detail)
        del writable[normalized]
        # CacheMetadata.save() merges entries from the previous on-disk file,
        # which resurrects a deletion. Replace the writable generation first.
        _save_writable_metadata(cache_fs)
        with suppress(FileNotFoundError):
            os.remove(filename)
        cache_fs._cache_size = None


def _clear_writable_cache(cache_fs):
    with _cache_lock(cache_fs):
        with os.scandir(cache_fs.storage[-1]) as entries:
            for entry in entries:
                if entry.name in (_CACHE_LOCK_NAME, _SEED_INVALIDATIONS_NAME):
                    continue
                if entry.is_dir(follow_symlinks=False):
                    shutil.rmtree(entry.path)
                else:
                    os.unlink(entry.path)
        cache_fs.load_cache()
        cache_fs._cache_size = None


def _clear_expired_writable_cache(cache_fs, expiry_time):
    if not expiry_time:
        expiry_time = cache_fs.expiry
    if not expiry_time:
        return
    with _cache_lock(cache_fs):
        cache_fs.load_cache()
        writable = cache_fs._metadata.cached_files[-1]
        cutoff = time.time() - expiry_time
        expired = {
            path: _backing_path(cache_fs, detail)
            for path, detail in writable.items()
            if detail["time"] < cutoff
        }
        if not expired:
            return
        # If two records share backing storage, keep it for surviving records.
        retained = {
            os.path.realpath(_backing_path(cache_fs, detail))
            for path, detail in writable.items()
            if path not in expired
        }
        for path in expired:
            del writable[path]
        _save_writable_metadata(cache_fs)
        for filename in set(expired.values()):
            if os.path.realpath(filename) not in retained:
                with suppress(FileNotFoundError):
                    os.remove(filename)


def _register_cache(cache_fs):
    if type(cache_fs._mapper) is HashCacheMapper:
        # Custom/same-name mappers retain their own path and naming policy.
        cache_fs._mapper = _VfsiHashCacheMapper()
    cache_fs.fs._register_persistent_cache(cache_fs, _invalidate_registered_paths)


def _delegate_open_many(cache_fs, open_files):
    fs = cache_fs.fs
    while True:
        open_many = getattr(fs, "open_many", None)
        if callable(open_many):
            if (
                type(cache_fs) is CachingFileSystem
                and _stock_open_files(open_files, cache_fs)
                and getattr(open_many, "__func__", None) is VfsiFileSystem.open_many
            ):
                # The native cohort owns the returned streams even though
                # the outer context and its entries refer to the cache.
                open_files = OpenFiles(open_files, mode=open_files.mode, fs=fs)
            return open_many(open_files)
        nested = getattr(fs, "fs", None)
        if nested is None:
            return _enter_individually(open_files)
        fs = nested


def _delegate_commit_many(cache_fs, files):
    if isinstance(files, _OpenFileChains):
        return files.finish()
    fs = cache_fs.fs
    while True:
        commit_many = getattr(fs, "commit_many", None)
        if callable(commit_many):
            return commit_many(files)
        nested = getattr(fs, "fs", None)
        if nested is None:
            return None
        fs = nested


def _is_plain_read(open_file):
    mode = open_file.mode.replace("t", "").replace("b", "")
    return mode == "r" and "b" in open_file.mode and open_file.compression is None


def _cached_generation(cache_fs, path, now, uid=None):
    server = cache_fs.fs._cache_server_identity()
    for storage, layer in zip(cache_fs.storage, cache_fs._metadata.cached_files):
        detail = layer.get(path)
        if (
            detail is None
            or detail.get(_CACHE_FORMAT_KEY) != _CACHE_FORMAT
            or detail.get(_CACHE_SERVER_KEY) != server
            or (cache_fs.expiry and now - detail.get("time", 0) > cache_fs.expiry)
            or (uid is not None and detail.get("uid") != uid)
        ):
            continue
        filename = _backing_path(cache_fs, detail, storage)
        try:
            if os.path.getsize(filename) == detail.get("size"):
                return detail, filename
        except OSError:
            continue
    return None, None


def _prepare_cache_records(cache_fs, paths):
    cache_fs._mkcache()
    cache_fs._check_cache()
    records = []
    info_indices = []
    now = time.time()
    for index, path in enumerate(paths):
        detail, filename = (
            (None, None)
            if cache_fs.check_files
            else _cached_generation(cache_fs, path, now)
        )
        if detail is None:
            info_indices.append(index)
        records.append({"detail": detail, "filename": filename, "info": None})
    if info_indices:
        selected_paths = [paths[index] for index in info_indices]
        try:
            infos = cache_fs.fs._info_many(selected_paths)
        except Exception as error:
            _rebase_error(error, info_indices, selected_paths)
            raise
        for index, info in zip(info_indices, infos):
            records[index]["info"] = info

    replacements = {}
    prepared = {}
    writable_cache = cache_fs._metadata.cached_files[-1]
    now = time.time()
    for index, (path, record) in enumerate(zip(paths, records)):
        if path in prepared:
            record.update(prepared[path])
            continue
        prepared[path] = record
        info = record["info"]
        if cache_fs.check_files:
            record["detail"], record["filename"] = _cached_generation(
                cache_fs, path, now, cache_fs.fs._ukey_from_info(info)
            )
        detail = record["detail"]
        if detail is not None:
            # Partial seed records were filtered during metadata load.
            if detail["blocks"] is not True and not isinstance(detail["blocks"], set):
                detail["blocks"] = set(detail["blocks"])
            continue

        existing = writable_cache.get(path)
        if existing is not None:
            record["old_filename"] = _backing_path(cache_fs, existing)
            replacement = existing.copy()
        else:
            replacement = {
                "original": path,
                "fn": cache_fs._mapper(path),
            }
        replacement.update(
            {
                "fn": f"vfsi-{uuid.uuid4().hex}",
                "blocks": set(),
                "size": _require_size(info, path, index=index),
                "time": now,
                "uid": cache_fs.fs._ukey_from_info(info),
                "identity": _handle_identity(info),
                _CACHE_FORMAT_KEY: _CACHE_FORMAT,
                _CACHE_SERVER_KEY: cache_fs.fs._cache_server_identity(),
            }
        )
        replacement.pop("blocksize", None)
        record["detail"] = replacement
        record["filename"] = _backing_path(cache_fs, replacement)
        replacements[path] = record

    if replacements:
        previous = writable_cache.copy()
        for path, record in replacements.items():
            writable_cache[path] = record["detail"]
        _publish_generations(cache_fs, replacements.values(), previous)
    return records


def _unused_mapper_backing(cache_fs, path):
    name = cache_fs._mapper(path)
    try:
        filename = _backing_path(cache_fs, {"fn": name})
    except ValueError:
        # A mapper can produce the name of the metadata file or cache lock.
        return None
    if os.path.lexists(filename):
        return None
    normalized_name = os.path.normpath(name)
    if any(
        isinstance(detail.get("fn"), str)
        and os.path.normpath(detail["fn"]) == normalized_name
        for detail in cache_fs._metadata.cached_files[-1].values()
    ):
        return None
    return name, filename


def _discard_unpublished_scalar_backing(cache_fs, path, filename, exc_type, error, _):
    if exc_type is None:
        return
    writable = cache_fs._metadata.cached_files[-1]
    detail = writable.get(path)
    if detail is None:
        return
    try:
        if _backing_path(cache_fs, detail) != filename:
            return
        persisted = _persisted_backing_paths(cache_fs)
        if persisted is None or os.path.realpath(filename) in persisted:
            return
        with suppress(FileNotFoundError):
            os.remove(filename)
        writable.pop(path)
    except BaseException as cleanup:
        if error.__cause__ is None:
            raise error from cleanup


def _open_complete_generation(cache_fs, path, detail, filename):
    store = _native_store(cache_fs)
    try:
        if store is None:
            file = open(filename, "rb")
        else:
            file = open(
                filename,
                "rb",
                opener=lambda name, flags: store.open_complete(name, detail["size"]),
            )
    except FileNotFoundError:
        layer, _ = _record_backing_path(cache_fs, path, detail, filename)
        if layer == len(cache_fs.storage) - 1:
            raise
        _invalidate_readonly_generation(cache_fs, layer, path)
        return None
    try:
        if len(cache_fs.storage) > 1:
            layer, _ = _record_backing_path(cache_fs, path, detail, filename)
            if layer < len(cache_fs.storage) - 1:
                # A separate writer can retire the seed while we hold only our
                # own writable lock, then reuse its mapper name. Verify the
                # metadata still describes the open fd before serving it.
                metadata = os.path.join(cache_fs.storage[layer], "cache")
                fields = object.__getattribute__(cache_fs, "__dict__")
                versions = fields.get("_vfsi_seed_versions", {})
                try:
                    version = _metadata_version(os.stat(metadata))
                    if versions.get(metadata) == version:
                        current = detail
                    else:
                        current = (
                            _load_json_metadata(metadata, store=store)
                            if store is not None
                            else _load_json_metadata(metadata)
                        ).get(path)
                except FileNotFoundError:
                    current = None
                if (
                    current is None
                    or current.get("blocks") is not True
                    or current.get(_CACHE_FORMAT_KEY) == _INVALID_CACHE_FORMAT
                    or _generation(current) != _generation(detail)
                    or os.fstat(file.fileno()).st_size != detail.get("size")
                ):
                    _invalidate_readonly_generation(cache_fs, layer, path)
                    file.close()
                    return None
        return _OwnedStream(file, file, fs=cache_fs.fs, path=path)
    except BaseException as error:
        _close_reader_on_exit(file, type(error), error, error.__traceback__)
        raise


def _is_compatible_backend(cache_fs):
    return isinstance(getattr(cache_fs, "fs", None), _TARGET_TYPES)


def _configured_blockcache_codec(cache_fs):
    return cache_fs.compression if type(cache_fs) is CachingFileSystem else None


def _open_cache_entry(fs, entry):
    if (
        type(entry) is OpenFile
        and entry.fs is fs
        and entry.compression is not None
        and _configured_blockcache_codec(fs)
        and _normalize_mode(entry.mode) == "r"
    ):
        # Keep the explicit outer codec and the cache's configured inner
        # codec. A direct cache open with an explicit codec selects one layer.
        return _open_file_entry(
            fs, entry, opener=partial(_open_with_wrappers, fs, fs.open)
        )
    return _open_file_entry(fs, entry)


class _RawBlockCache:
    """Keep upstream's sparse block reader on the encoded bytes."""

    compression = None

    def __init__(self, cache_fs):
        self._cache_fs = cache_fs

    def __getattr__(self, name):
        return getattr(self._cache_fs, name)


class _CachedReadGroup(_OpenFileChains):
    """Publish completed block-cache updates together after closing a group."""

    def __init__(self, files, chains, cache_fs, remote_files):
        super().__init__(files, chains)
        self._cache_fs = cache_fs
        self._remote_ids = {id(file) for file in remote_files}

    def finish(self):
        updates = []
        token = _CACHE_GROUP_CLOSE.set((self._cache_fs, self._remote_ids, updates))
        first_error = None
        try:
            super().finish()
        except BaseException as error:
            first_error = error
        finally:
            _CACHE_GROUP_CLOSE.reset(token)
        if updates:
            try:
                with _cache_lock(self._cache_fs):
                    _update_complete_blocks(
                        self._cache_fs, (update for _, update in updates)
                    )
            except BaseException as error:
                # The scalar path abandons readers when cache metadata fails;
                # defer_close_many already owns any unconfirmed native closes.
                # Report metadata failure as before, with any CLOSE failure
                # chained to it. A cancellation still takes priority.
                preferred = _prefer_group_error(error, first_error)
                if (
                    preferred is error
                    and first_error is not None
                    and first_error is not error
                ):
                    error.__cause__ = first_error
                for file, _ in updates:
                    _abandon_cache_reader(file, preferred)
                first_error = preferred
        if first_error is not None:
            raise first_error


def _open_many_with_cache(cache_fs, open_files):
    if not _is_compatible_backend(cache_fs):
        return _delegate_open_many(cache_fs, open_files)
    modes = [
        _normalize_mode(
            open_file.mode, compression=getattr(open_file, "compression", None)
        )
        for open_file in open_files
    ]
    _register_cache(cache_fs)
    target = cache_fs.fs

    def enter(open_file):
        fs = target if getattr(open_file, "fs", None) is target else cache_fs
        return _open_cache_entry(fs, open_file)

    if (cache_fs._intrans or target._intrans) and any(mode != "r" for mode in modes):
        if any("+" in mode for mode in modes):
            raise NotImplementedError("transactional update modes are unsupported")
        owner = cache_fs if cache_fs._intrans else target

        with target._rollback_transaction_writers(
            transaction=owner.transaction
        ) as open_tracked:
            return open_tracked(_enter_individually, open_files, enter, owner=cache_fs)

    read_owner = (
        cache_fs
        if type(open_files) is OpenFiles
        and "r" in open_files.mode
        and all(mode == "r" for mode in modes)
        else None
    )
    configured_codec = _configured_blockcache_codec(cache_fs)
    if configured_codec and any(
        mode == "r"
        and getattr(entry, "fs", None) is cache_fs
        and get_compression(
            cache_fs._strip_protocol(entry.path), entry.compression or configured_codec
        )
        for entry, mode in zip(open_files, modes)
    ):
        return _enter_individually(open_files, enter, owner=read_owner)

    if not all(_is_plain_read(open_file) for open_file in open_files):
        if all("r" in open_file.mode for open_file in open_files):
            return _enter_individually(
                open_files, partial(_open_file_entry, cache_fs), owner=read_owner
            )
        return _delegate_open_many(cache_fs, open_files)

    paths = [_cache_path(cache_fs, open_file.path) for open_file in open_files]
    cache_fs.load_cache()
    records = _prepare_cache_records(cache_fs, paths)

    results = [None] * len(paths)
    remote_indices = []
    remote_files = []
    metadata_changed = False
    try:
        refreshed = {}
        for index, path in enumerate(paths):
            record = records[index] = refreshed.get(path, records[index])
            while record["detail"]["blocks"] is True:
                results[index] = _open_complete_generation(
                    cache_fs, path, record["detail"], record["filename"]
                )
                if results[index] is not None:
                    break
                try:
                    record = _prepare_cache_records(cache_fs, [path])[0]
                except Exception as error:
                    _rebase_error(error, [index], [path])
                    raise
                records[index] = refreshed[path] = record
            if results[index] is None:
                remote_indices.append(index)

        if remote_indices:
            # VfsiFileSystem.open_many() has one block size per vector call.
            # Reuse each partial generation's established size and retain one
            # batched OPEN for every compatible cohort.
            cohorts = {}
            for index in remote_indices:
                blocksize = records[index]["detail"].get("blocksize")
                if blocksize is None:
                    blocksize = cache_fs.fs.block_size
                cohorts.setdefault(blocksize, []).append(index)
            indexed_files = {}
            store = _native_store(cache_fs)
            for blocksize, indices in cohorts.items():
                try:
                    opened = cache_fs.fs.open_many(
                        [open_files[index] for index in indices],
                        block_size=blocksize,
                        cache_type="none",
                        sizes=(
                            None
                            if store is not None
                            else [records[index]["detail"]["size"] for index in indices]
                        ),
                    )
                except Exception as error:
                    _rebase_error(error, indices, [paths[index] for index in indices])
                    raise
                remote_files.extend(opened)
                indexed_files.update(zip(indices, opened))

            for index in remote_indices:
                file = indexed_files[index]
                detail = records[index]["detail"]
                _check_cache_identity(cache_fs, detail, file, paths[index], index=index)
                old_blocksize = detail.get("blocksize")
                if old_blocksize is not None and old_blocksize != file.blocksize:
                    raise BlocksizeMismatchError(
                        "Cached file must be reopened with same block size as "
                        f"original (old: {old_blocksize}, new {file.blocksize})"
                    )
                if old_blocksize is None:
                    detail["blocksize"] = file.blocksize
                    metadata_changed = True
                file._vfsi_cache_generation = _generation(detail)
                detail["blocks"] = _mmap_blocks(
                    cache_fs, paths[index], detail, detail["blocks"]
                )
                file.cache = (
                    _NativeSparseCache(
                        cache_fs,
                        paths[index],
                        file,
                        records[index]["filename"],
                        detail,
                        index=index,
                    )
                    if store is not None
                    else _Nfs4MMapCache(
                        file.blocksize,
                        file._fetch_range,
                        file.size,
                        records[index]["filename"],
                        detail["blocks"],
                    )
                )
                file.cache_type = "mmap"
                file._vfsi_cache_initial_blocks = len(file.cache.blocks)
                close = file.close
                file.close = lambda file=file, close=close: cache_fs.close_and_update(
                    file, close
                )
                results[index] = file

        if metadata_changed:
            # Preserve the block size just established by vectorized open.
            _save_writable_metadata(cache_fs)
        retain_chains = read_owner is not None and _stock_open_files(
            open_files, read_owner, allow_older_hook=True
        )
        chains = []
        for open_file, file in zip(open_files, results):
            open_file.fobjects = [file]
            if retain_chains:
                chains.append((open_file.mode, open_file.fobjects))
        if chains and remote_files:
            return _CachedReadGroup(results, chains, cache_fs, remote_files)
        return _OpenFileChains(results, chains) if chains else results
    except BaseException as primary:
        # Reader equality can issue a stat and mask the original setup error.
        readers = {id(file): file for file in results}
        readers.update((id(file), file) for file in remote_files)
        for file in readers.values():
            if file is not None:
                try:
                    _close_reader_on_exit(
                        file, type(primary), primary, primary.__traceback__
                    )
                except BaseException:
                    pass
        # A grouped CLOSE failure retains the entire cohort's raw tokens,
        # including members whose facades have already marked themselves closed.
        cache_fs.fs._client.defer_close_many(
            [file._raw._fd for file in remote_files if file._raw._fd is not None]
        )
        for file in remote_files:
            _abandon_cache_reader(file, primary)
        raise


def install_fsspec_blockcache_compat(target_type):
    """Install persistent-cache fixes for every registered VFSI adapter."""
    global _TARGET_TYPES
    if not isinstance(target_type, type):
        raise TypeError("target_type must be a filesystem class")
    with _INSTALL_LOCK:
        if target_type not in _TARGET_TYPES:
            _TARGET_TYPES = (*_TARGET_TYPES, target_type)
        if getattr(CachingFileSystem, _PATCH_MARKER, False):
            return
        _install_fsspec_blockcache_wrappers()


def _install_fsspec_blockcache_wrappers():
    original_un_chain = fsspec_core._un_chain
    original_expand_paths = fsspec_core.expand_paths_if_needed

    def retain_url_authority(path, kwargs):
        chain = original_un_chain(path, kwargs)
        _, protocol, options = chain[-1]
        target = registry.get(protocol)
        if target not in _TARGET_TYPES:
            return chain
        if any(
            layer not in {"blockcache", "filecache", "simplecache"}
            for _, layer, _ in chain[:-1]
        ):
            return chain
        authority = options.get("_url_host", options.get("host"))
        if not isinstance(authority, str) or not authority:
            return chain
        # _un_chain feeds the path list separately from the connection
        # options, which fsspec takes from only its first URL.
        return [
            (_AuthorityPath(value, authority), layer, kw) for value, layer, kw in chain
        ]

    def authority_target(fs):
        while isinstance(fs, CachingFileSystem):
            fs = getattr(fs, "fs", None)
        return fs if type(fs) in _TARGET_TYPES else None

    def expand_checked_paths(paths, mode, num, fs, name_function):
        target = authority_target(fs)
        if target is not None:
            paths = [
                (
                    target._checked_strip_protocol(path)
                    if isinstance(path, _AuthorityPath)
                    else path
                )
                for path in paths
            ]
        return original_expand_paths(paths, mode, num, fs, name_function)

    original_init = CachingFileSystem.__init__
    init_signature = inspect.signature(original_init)
    original_open = CachingFileSystem._open
    original_check_file = CachingFileSystem._check_file
    original_public_open = CachingFileSystem.open
    original_close_and_update = CachingFileSystem.close_and_update
    original_pop_from_cache = CachingFileSystem.pop_from_cache
    original_load_cache = CachingFileSystem.load_cache
    original_save_cache = CachingFileSystem.save_cache
    original_clear_cache = CachingFileSystem.clear_cache
    original_clear_expired_cache = CachingFileSystem.clear_expired_cache
    original_transaction = CachingFileSystem.transaction
    original_start_transaction = CachingFileSystem.start_transaction
    original_open_file_enter = OpenFile.__enter__
    original_open_file_exit = OpenFile.__exit__
    original_open_file_close = OpenFile.close
    original_open_files_enter = OpenFiles.__enter__
    original_open_files_exit = OpenFiles.__exit__

    def uses_vfsi_open_file(entry):
        if type(entry) is not OpenFile:
            return False
        attributes = vars(entry)
        if (
            "close" in attributes
            or "__enter__" in attributes
            or (
                "__exit__" in attributes
                and not _is_buffer_group_exit(attributes["__exit__"])
            )
        ):
            return False
        fs = entry.fs
        return type(fs) in _TARGET_TYPES or (
            type(fs) is CachingFileSystem and _is_compatible_backend(fs)
        )

    def enter_open_file_with_compat(entry):
        if not uses_vfsi_open_file(entry):
            return original_open_file_enter(entry)
        try:
            return _open_cache_entry(entry.fs, entry)
        except FileNotFoundError as error:
            if has_magic(entry.path):
                raise FileNotFoundError(
                    "%s not found. The URL contains glob characters: you maybe needed"
                    "to pass expand=True in fsspec.open() or the storage_options of "
                    "your library. You can also set the config value 'open_expand'"
                    "before import, or fsspec.core.DEFAULT_EXPAND at runtime, to True.",
                    entry.path,
                ) from error
            raise

    def close_open_file_with_compat(entry):
        if not uses_vfsi_open_file(entry):
            return original_open_file_close(entry)
        objects = entry.fobjects
        error = _close_open_file_chain(entry.mode, objects)
        if error is not None:
            raise error
        objects.clear()

    def exit_open_file_with_compat(entry, *exc):
        if not uses_vfsi_open_file(entry):
            return original_open_file_exit(entry, *exc)
        try:
            close_open_file_with_compat(entry)
        except BaseException as cleanup:
            primary = exc[1] if len(exc) > 1 else None
            if primary is not None and primary is not cleanup:
                raise primary from cleanup
            raise

    def enter_open_files_with_compat(open_files):
        if type(open_files) is OpenFiles:
            target = authority_target(open_files.fs)
            if target is not None:
                for entry in open_files:
                    if isinstance(entry.path, _AuthorityPath):
                        target._checked_strip_protocol(entry.path)
        return original_open_files_enter(open_files)

    def exit_open_files_with_compat(open_files, *exc):
        if type(open_files) is not OpenFiles or not isinstance(
            open_files.files, (_OpenFileChains, _VectorOpenFiles)
        ):
            return original_open_files_exit(open_files, *exc)
        primary = exc[1] if len(exc) > 1 else None
        files = open_files.files
        writing = "r" not in open_files.mode
        commit = open_files.fs.commit_many if writing else None
        commit_before_close = (
            writing
            and isinstance(files, _VectorOpenFiles)
            and not hasattr(files, "raw_files")
            and getattr(commit, "__func__", None) is not VfsiFileSystem.commit_many
        )
        try:
            if commit_before_close:
                try:
                    commit(files)
                except BaseException as error:
                    try:
                        files.finish()
                    except BaseException as cleanup:
                        if cleanup is not error:
                            raise error from cleanup
                    raise
            files.finish()
            if writing and not commit_before_close:
                commit(files)
        except BaseException as cleanup:
            if primary is not None and cleanup is not primary:
                raise primary from cleanup
            raise

    def uses_vfsi_transaction(cache_fs):
        return (
            _is_compatible_backend(cache_fs)
            and type(cache_fs).open is public_open_with_compat
            and type(cache_fs)._open is open_with_compat
            and type(cache_fs).transaction_type is Transaction
            and type(cache_fs.fs).transaction_type is _VfsiTransaction
        )

    def transaction_with_compat(cache_fs):
        if cache_fs._transaction is None and uses_vfsi_transaction(cache_fs):
            # Direct block-cache writers are target-owned staged files. Use
            # their batch cleanup while retaining the cache's enrollment.
            cache_fs._transaction = _VfsiTransaction(cache_fs)
        return original_transaction.__get__(cache_fs)

    def start_transaction_with_compat(cache_fs):
        if (
            uses_vfsi_transaction(cache_fs)
            and type(cache_fs).transaction is CachingFileSystem.transaction
        ):
            transaction = cache_fs.transaction
            transaction.start()
            return transaction
        return original_start_transaction(cache_fs)

    def clear_cache_with_compat(cache_fs):
        if isinstance(cache_fs, SimpleCacheFileSystem) or not _is_compatible_backend(
            cache_fs
        ):
            return original_clear_cache(cache_fs)
        _clear_writable_cache(cache_fs)

    def clear_expired_cache_with_compat(cache_fs, expiry_time=None):
        if isinstance(cache_fs, SimpleCacheFileSystem) or not _is_compatible_backend(
            cache_fs
        ):
            return original_clear_expired_cache(cache_fs, expiry_time)
        _clear_expired_writable_cache(cache_fs, expiry_time)

    def load_cache_with_compat(cache_fs):
        fields = object.__getattribute__(cache_fs, "__dict__")
        if not fields.get("_vfsi_metadata_is_json") and not _is_compatible_backend(
            cache_fs
        ):
            return original_load_cache(cache_fs)
        with _cache_lock(cache_fs):
            return load_cache_locked(cache_fs, fields)

    def load_cache_locked(cache_fs, fields):
        metadata = cache_fs._metadata
        versions = fields.get("_vfsi_seed_versions")
        store = _native_store(cache_fs)
        if metadata._load is not fields.get(
            "_vfsi_json_loader"
        ) or store is not fields.get("_vfsi_index_store"):
            fields["_vfsi_index_store"] = store
            loader = (
                partial(_load_json_metadata, store=store)
                if store is not None
                else _load_json_metadata
            )
            if len(cache_fs.storage) > 1:
                versions = fields["_vfsi_seed_versions"] = dict.fromkeys(
                    os.path.join(storage, "cache") for storage in cache_fs.storage[:-1]
                )
                metadata._load = partial(loader, seed_versions=versions)
            else:
                snapshot = fields["_vfsi_json_snapshot"] = {}
                metadata._load = partial(loader, snapshot=snapshot)
            fields["_vfsi_json_loader"] = metadata._load
            metadata._save = (
                partial(_save_json_metadata, store=store)
                if store is not None
                else _save_json_metadata
            )
        elif versions is not None:
            for filename in versions:
                versions[filename] = None
        result = original_load_cache(cache_fs)
        # fsspec skips the loader entirely when the index has been removed.
        if "_vfsi_json_snapshot" in fields and not metadata.cached_files[-1]:
            fields["_vfsi_json_snapshot"].clear()
        if len(cache_fs.storage) > 1:
            fields["_vfsi_seed_invalidations"] = _load_seed_invalidations(cache_fs)
            _filter_readonly_generations(
                cache_fs,
                include_partial_seeds=fields.get("_vfsi_include_partial_seeds", False),
            )
        return result

    def check_file_with_compat(cache_fs, path):
        active = _CACHE_GENERATION_OPEN.get()
        if active is not None and cache_fs is active[0] and path == active[1]:
            # This open already selected a generation while holding the cache
            # lock. A second expiry check could send it through mapper creation
            # even though the backing is reserved by an existing record.
            return active[2]
        return original_check_file(cache_fs, path)

    def save_cache_with_compat(cache_fs):
        if type(cache_fs) is not CachingFileSystem or not _is_compatible_backend(
            cache_fs
        ):
            return original_save_cache(cache_fs)
        opened = _CACHE_METADATA_OPEN.get()
        with _cache_lock(cache_fs):
            if opened is not None and opened[0] is cache_fs:
                _, path, partial_detail = opened
                if (
                    partial_detail is not None
                    and cache_fs._metadata.cached_files[-1].get(path) is partial_detail
                ):
                    # A partial hit with an established size and block size
                    # has no new metadata to publish.
                    return
                # Scalar setup refreshed metadata under this same lock before
                # allocating the new sparse backing file.
                return _save_writable_metadata(cache_fs)

            previous = cache_fs._metadata.cached_files[-1]
            cache_fs.load_cache()
            changed = False
            for path, current in cache_fs._metadata.cached_files[-1].items():
                if (
                    current.get(_CACHE_FORMAT_KEY) != _CACHE_FORMAT
                    or current["blocks"] is True
                ):
                    continue
                local = previous.get(path)
                local_blocks = None
                if (
                    local is not None
                    and local.get(_CACHE_FORMAT_KEY) == _CACHE_FORMAT
                    and _generation(local) == _generation(current)
                    and local.get("blocksize") == current.get("blocksize")
                ):
                    local_blocks = local["blocks"]
                if local_blocks is True:
                    current["blocks"] = True
                    changed = True
                    continue
                live = _mmap_blocks(cache_fs, path, current)
                if live is not None:
                    if local_blocks is not None:
                        live.update(local_blocks)
                    local_blocks = live
                if local_blocks is not None:
                    changed = changed or not current["blocks"].issuperset(local_blocks)
                    local_blocks.update(current["blocks"])
                    current["blocks"] = local_blocks
            if changed:
                _save_writable_metadata(cache_fs)

    def init_with_compat(cache_fs, *args, **kwargs):
        arguments = init_signature.bind(cache_fs, *args, **kwargs).arguments
        protocol = arguments.get("target_protocol")
        protocol_type = registry.get(protocol) if isinstance(protocol, str) else None
        if isinstance(arguments.get("fs"), _TARGET_TYPES) or (
            protocol_type is not None and issubclass(protocol_type, _TARGET_TYPES)
        ):
            # fsspec loads metadata before assigning cache_fs.fs.
            cache_fs._vfsi_metadata_is_json = True
        fields = object.__getattribute__(cache_fs, "__dict__")
        fields["_vfsi_initial_target"] = arguments.get("fs")
        try:
            original_init(cache_fs, *args, **kwargs)
        finally:
            fields.pop("_vfsi_initial_target", None)

    original_setattr = CachingFileSystem.__setattr__

    def setattr_with_compat(cache_fs, name, value):
        if name != "_strip_protocol":
            return original_setattr(cache_fs, name, value)
        fields = object.__getattribute__(cache_fs, "__dict__")
        if name in fields:
            return original_setattr(cache_fs, name, value)
        # fsspec sets the instance stripper after resolving its target. That
        # resolution can import the first adapter partway through __init__.
        compatible = _is_compatible_backend(cache_fs)
        if compatible and getattr(cache_fs.fs, "_read_cache", None) is not None:
            raise ValueError("do not stack persistent fsspec and native data caches")
        blockcache = type(cache_fs) is CachingFileSystem and compatible
        if compatible and type(cache_fs) in (
            CachingFileSystem,
            SimpleCacheFileSystem,
            WholeFileCacheFileSystem,
        ):

            def strip_checked(path):
                outer = type(cache_fs)._strip_protocol(path)
                return cache_fs.fs._checked_strip_protocol(outer)

            value = strip_checked
        target = authority_target(cache_fs)
        if target is not None:
            strip = value

            def strip_authority(path):
                if isinstance(path, _AuthorityPath):
                    return target._checked_strip_protocol(path)
                return strip(path)

            value = strip_authority
        original_setattr(cache_fs, name, value)
        if blockcache:
            if not fields.get("_vfsi_metadata_is_json") or fields.get(
                "_vfsi_index_store"
            ) is not _native_store(cache_fs):
                fields["_vfsi_metadata_is_json"] = True
                cache_fs.load_cache()
            _register_cache(cache_fs)

    def public_open_with_compat(
        cache_fs,
        path,
        mode="rb",
        block_size=None,
        cache_options=None,
        compression=None,
        **kwargs,
    ):
        if not _is_compatible_backend(cache_fs):
            return original_public_open(
                cache_fs,
                path,
                mode,
                block_size=block_size,
                cache_options=cache_options,
                compression=compression,
                **kwargs,
            )
        path = cache_fs._strip_protocol(path)
        if compression is None and _normalize_mode(mode) == "r":
            compression = _configured_blockcache_codec(cache_fs)
        target = cache_fs.fs
        if (
            type(cache_fs)._open is open_with_compat
            and target._intrans
            and not cache_fs._intrans
            and _normalize_mode(mode, compression=compression) != "r"
        ):
            # The block cache passes writes through to the target. Open there
            # directly so fsspec enrolls the writer in that target's transaction.
            return target.open(
                path,
                mode,
                block_size=block_size,
                cache_options=cache_options,
                compression=compression,
                **kwargs,
            )
        return _open_with_wrappers(
            cache_fs,
            partial(original_public_open, cache_fs),
            path,
            mode,
            compression=compression,
            block_size=block_size,
            cache_options=cache_options,
            **kwargs,
        )

    def open_with_compat(cache_fs, path, *args, **kwargs):
        if not _is_compatible_backend(cache_fs):
            return original_open(cache_fs, path, *args, **kwargs)
        _register_cache(cache_fs)
        mode = kwargs.get("mode", args[0] if args else "rb")
        base_mode = _normalize_mode(mode)
        if base_mode == "r+":
            # fsspec treats any mode containing 'r' as a cache read. Update
            # the pinned remote file so writes also invalidate its replicas.
            return cache_fs.fs._open(cache_fs._strip_protocol(path), *args, **kwargs)
        if base_mode != "r":
            return original_open(cache_fs, path, *args, **kwargs)
        with _cache_lock(cache_fs):
            # Reload while holding the same storage lock; preserve custom
            # load_cache implementations on subclasses.
            if (
                type(cache_fs) is CachingFileSystem
                and type(cache_fs).load_cache is load_cache_with_compat
            ):
                load_cache_locked(
                    cache_fs, object.__getattribute__(cache_fs, "__dict__")
                )
            else:
                cache_fs.load_cache()
            normalized = _cache_path(cache_fs, path)
            detail, filename = _reset_stale_generation(cache_fs, normalized)
            while (
                type(cache_fs) is CachingFileSystem
                and "b" in mode
                and detail is not None
                and detail["blocks"] is True
            ):
                file = _open_complete_generation(cache_fs, normalized, detail, filename)
                if file is not None:
                    return file
                detail, filename = _reset_stale_generation(cache_fs, normalized)
            if _native_store(cache_fs) is not None and "b" in mode:
                if detail is None:
                    record = _prepare_cache_records(cache_fs, [normalized])[0]
                    detail, filename = record["detail"], record["filename"]
                if detail["blocks"] is not True:
                    args, kwargs = _reuse_generation_blocksize(detail, args, kwargs)
                    return _open_native_partial(
                        cache_fs, normalized, detail, filename, *args, **kwargs
                    )
            new_backing = None
            if (
                type(cache_fs) is CachingFileSystem
                and detail is None
                and normalized not in cache_fs._metadata.cached_files[-1]
            ):
                new_backing = _unused_mapper_backing(cache_fs, normalized)
                if new_backing is None:
                    record = _prepare_cache_records(cache_fs, [normalized])[0]
                    detail, filename = record["detail"], record["filename"]
            args, kwargs = _reuse_generation_blocksize(detail, args, kwargs)
            with ExitStack() as setup:
                if new_backing is not None:
                    name, backing = new_backing
                    setup.push(
                        partial(
                            _discard_unpublished_scalar_backing,
                            cache_fs,
                            normalized,
                            backing,
                        )
                    )
                opened = None

                def track_open(file):
                    nonlocal opened
                    opened = file
                    setup.push(partial(_close_failed_cache_reader, file, file.close))

                partial_hit = (
                    detail
                    if type(cache_fs) is CachingFileSystem
                    and detail is not None
                    and detail["blocks"] is not True
                    and detail.get("blocksize") is not None
                    else None
                )
                generation = (
                    (cache_fs, normalized, (detail, filename))
                    if type(cache_fs) is CachingFileSystem and detail is not None
                    else None
                )
                opened_generation = _CACHE_GENERATION_OPEN.set(generation)
                writeback = _CACHE_METADATA_OPEN.set(
                    (cache_fs, normalized, partial_hit)
                )
                token = _SCALAR_CACHE_SETUP.set((cache_fs.fs, normalized, track_open))
                mapper = cache_fs._mapper
                try:
                    if new_backing is not None:
                        # Use the validated name when upstream maps the path
                        # again. A mapper may depend on invocation order.
                        def pinned_mapper(requested):
                            return (
                                name if requested == normalized else mapper(requested)
                            )

                        cache_fs._mapper = pinned_mapper
                    raw_cache = (
                        _RawBlockCache(cache_fs)
                        if _configured_blockcache_codec(cache_fs)
                        else cache_fs
                    )
                    file = original_open(raw_cache, path, *args, **kwargs)
                finally:
                    if new_backing is not None:
                        cache_fs._mapper = mapper
                    _SCALAR_CACHE_SETUP.reset(token)
                    _CACHE_METADATA_OPEN.reset(writeback)
                    _CACHE_GENERATION_OPEN.reset(opened_generation)
                if file is not opened:
                    setup.push(partial(_close_reader_on_exit, file))
                if getattr(file, "_raw", None) is None:
                    file = _OwnedStream(file, file, fs=cache_fs.fs, path=normalized)
                else:
                    if (
                        new_backing is not None
                        and isinstance(file.cache, MMapCache)
                        and file.cache.size == 0
                        and file.cache.location is not None
                        and os.path.realpath(file.cache.location)
                        == os.path.realpath(backing)
                    ):
                        # fsspec does not mmap or create backing for an empty
                        # file. Complete generations still need a local name.
                        with open(backing, "xb"):
                            pass
                    _mark_compatible_cache(cache_fs, normalized, file)
                setup.pop_all()
                return file

    def close_and_update_with_compat(cache_fs, file, close):
        if not _is_compatible_backend(cache_fs):
            return original_close_and_update(cache_fs, file, close)
        if file.closed:
            # Native CLOSE may have succeeded before retryable local cleanup.
            return close()
        initial_blocks = getattr(file, "_vfsi_cache_initial_blocks", None)
        cache = getattr(file, "cache", None)
        if (
            initial_blocks is not None
            and cache is not None
            and len(cache.blocks) == initial_blocks
            and initial_blocks * cache.blocksize < cache.size
        ):
            # A partial reader that filled no blocks has nothing to merge.
            return close()
        close_attempted = False
        try:
            group = _CACHE_GROUP_CLOSE.get()
            if group is not None and cache_fs is group[0] and id(file) in group[1]:
                group[2].append((file, _block_update(cache_fs, file, cache)))
                close_attempted = True
                return close()
            with _cache_lock(cache_fs):
                if file.closed:
                    return close()
                _update_complete_blocks(
                    cache_fs, [_block_update(cache_fs, file, cache)]
                )
                close_attempted = True
                close()
                file.closed = True
        except BaseException as error:
            if not close_attempted and not file.closed:
                try:
                    _close_failed_cache_reader(
                        file, close, type(error), error, error.__traceback__
                    )
                finally:
                    # Failed native cleanup now belongs to the descriptor pool.
                    file.closed = True
            raise

    def open_many_with_compat(cache_fs, open_files):
        if not _is_compatible_backend(cache_fs):
            return _delegate_open_many(cache_fs, open_files)
        with _cache_lock(cache_fs):
            return _open_many_with_cache(cache_fs, open_files)

    def pop_from_cache_with_compat(cache_fs, path):
        if not _is_compatible_backend(cache_fs):
            return original_pop_from_cache(cache_fs, path)
        return _pop_writable_cache_file(cache_fs, path)

    CachingFileSystem.__init__ = init_with_compat
    CachingFileSystem.open = public_open_with_compat
    CachingFileSystem._open = open_with_compat
    CachingFileSystem._check_file = check_file_with_compat
    CachingFileSystem.close_and_update = close_and_update_with_compat
    CachingFileSystem.open_many = open_many_with_compat
    CachingFileSystem.commit_many = _delegate_commit_many
    CachingFileSystem.pop_from_cache = pop_from_cache_with_compat
    CachingFileSystem.load_cache = load_cache_with_compat
    CachingFileSystem.save_cache = save_cache_with_compat
    CachingFileSystem.clear_cache = clear_cache_with_compat
    CachingFileSystem.clear_expired_cache = clear_expired_cache_with_compat
    CachingFileSystem.transaction = property(
        transaction_with_compat, doc=original_transaction.__doc__
    )
    CachingFileSystem.start_transaction = start_transaction_with_compat
    OpenFile.__enter__ = enter_open_file_with_compat
    OpenFile.__exit__ = exit_open_file_with_compat
    OpenFile.close = close_open_file_with_compat
    OpenFiles.__enter__ = enter_open_files_with_compat
    OpenFiles.__exit__ = exit_open_files_with_compat
    fsspec_core._un_chain = retain_url_authority
    fsspec_core.expand_paths_if_needed = expand_checked_paths
    CachingFileSystem.__setattr__ = setattr_with_compat
    setattr(CachingFileSystem, _PATCH_MARKER, True)
