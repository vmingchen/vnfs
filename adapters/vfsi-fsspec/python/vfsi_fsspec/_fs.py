"""fsspec filesystem implementation for the vectorized VFSI backends."""

import datetime
import errno
import gzip
import hashlib
import inspect
import io
import math
import operator
import os
import posixpath
import re
import shutil
import sys
import tempfile
import threading
import uuid
import weakref
import zipfile
from collections import Counter, OrderedDict, deque, namedtuple
from collections.abc import MutableMapping
from concurrent.futures import ThreadPoolExecutor, as_completed
from contextlib import ExitStack, contextmanager, nullcontext, suppress
from contextvars import ContextVar
from copy import copy
from functools import partial, wraps
from glob import has_magic
from ipaddress import IPv6Address
from itertools import chain, count, groupby, islice
from stat import S_ISCHR, S_ISDIR, S_ISREG
from stringprep import in_table_b1, map_table_b2
from unicodedata import normalize, unidata_version
from urllib.parse import unquote, urlsplit

from fsspec import caching as fsspec_caching
from fsspec import compression as fsspec_compression
from fsspec.caching import (
    AllBytes,
    BaseCache,
    BlockCache,
    BytesCache,
    FirstChunkCache,
    KnownPartsOfAFile,
    ReadAheadCache,
    caches,
)
from fsspec.callbacks import DEFAULT_CALLBACK, Callback
from fsspec.compression import compr
from fsspec.core import OpenFile, OpenFiles, PickleableTextIOWrapper, get_compression
from fsspec.spec import AbstractBufferedFile, AbstractFileSystem
from fsspec.transaction import Transaction
from fsspec.utils import seek_delimiter

from ._caching import (
    _BACKGROUND_PREFETCH,
    _clip_read_prefix,
    _NativeBackgroundBlocks,
    _Nfs4BackgroundCache,
    _Nfs4MMapCache,
    _prepend_read_prefix,
    _read_blocks,
)

__all__ = ["VfsiFile", "VfsiFileSystem"]

_CODEC_INPUT_FLOOR = 1 << 20
_CODEC_READ_CHUNK = 64 << 10
_MEMORY_PATH = "<memory>"
_OPERATION_WRITERS = ContextVar("vfsi_operation_writers", default=None)
_SCALAR_CACHE_SETUP = ContextVar("vfsi_scalar_cache_setup", default=None)
_ERR_SAME_FILE = 0xFFFF_FFFD
_ERR_UNSUPPORTED = 0xFFFF_FFFE
_NFS_RETRY_UNCACHED_REP = 10068


class _NativeReadAhead(BaseCache):
    """fsspec read interface over a single Rust-owned open window."""

    name = "readahead"

    def __init__(self, file):
        self.file = file
        super().__init__(file.blocksize, file._fetch_range, file.size)
        # Whole-file reads bypass the window, including grouped opens.
        self.pool = None
        self.window = None

    @property
    def cache(self):
        return (self.window.data or b"") if self.window is not None else b""

    def _fetch(self, start, end):
        # The fork hook replaces the pool before a child can read.
        file = self.file
        if self.pool is not file.fs._memory_cache:
            self.pool = file.fs._memory_cache
            self.window = self.pool.window()
        # VfsiFile.read already clamps the range and checks the allocation.
        limit = file._raw._read_limit
        if self.name == "adaptive":
            limit = min(limit, max(end - start, self.maximum))
        prefix, lo, hi = self.window.plan(
            start, end, self.size, self.blocksize, limit, file.fs._cache_alignment
        )
        if lo == hi:
            self.hit_count += 1
            return prefix
        self.miss_count += 1
        self.total_requested_bytes += hi - lo
        skip = max(0, start - lo)
        try:
            data = file._fetch_range(lo, hi)
        except (OSError, NotImplementedError) as error:
            confirmed = getattr(error, "read_prefix", b"")
            if getattr(error, "read_offset", lo) != lo:
                raise
            if (
                skip
                and 0 < len(confirmed) <= skip
                and not _is_transport_error(error)
                and not getattr(error, "read_eof", False)
            ):
                # The aligned prefix failed before reaching any requested byte.
                return file._fetch_range(start, end)
            if confirmed or prefix:
                partial = (prefix or b"") + confirmed[skip:]
                if self.name != "adaptive" and hi > end and len(partial) >= end - start:
                    return partial[: end - start]
                error.read_offset = start
                if len(partial) > end - start:
                    error.read_eof = False
                error.read_prefix = partial[: end - start]
                if partial and getattr(error, "failure_state", None) == "not_attempted":
                    error.failure_state = "failed"
            elif skip:
                error.read_offset = start
            raise
        # Retain one actual window. Large one-shot reads go straight through.
        if len(data) <= min(limit, max(2 * self.blocksize, 1 << 20)):
            self.window.fill(lo, data)
        return (prefix or b"") + data[skip : end - lo]

    def close(self):
        self.file = None
        self.fetcher = None
        self.window = None


class _NativeAdaptive(_NativeReadAhead):
    """Run one speculative read per sequential stream on its pinned descriptor."""

    name = "adaptive"

    def __init__(self, file):
        super().__init__(file)
        options = file._cache_options
        bound = options.get("max_prefetch_size")
        self.maximum = min(
            file._raw._read_limit,
            1 << 20 if bound is None else max(0, operator.index(bound)),
        )
        self.enabled = operator.index(options.get("concurrency", 4)) > 0
        self._thread_executor = ThreadPoolExecutor(max_workers=1)
        self.pending = None
        self.previous = None

    def _prefetch(self, pool, lo, hi):
        token = _BACKGROUND_PREFETCH.set(True)
        try:
            data = self.file._fetch_range(lo, hi)
            window = pool.window()
            window.fill(lo, data)
            return window
        except (OSError, NotImplementedError):
            # Only a foreground read may recover or surface an error.
            return None
        finally:
            _BACKGROUND_PREFETCH.reset(token)

    def _fetch(self, start, end):
        if self.pending is not None:
            lo, hi, future = self.pending
            if lo <= start < hi:
                self.pending = None
                window = future.result()
                if window is not None and window.covers(start, min(end, hi)):
                    self.window = window
            elif self.previous != start or start >= hi:
                if future.cancel() or future.done():
                    self.pending = None
        data = super()._fetch(start, end)
        if self.enabled and self.previous == start and self.pending is None:
            plan = self.window.prefetch(end, self.size, self.maximum)
            if plan is not None:
                lo, hi = plan
                self.pending = (
                    lo,
                    hi,
                    self._thread_executor.submit(self._prefetch, self.pool, lo, hi),
                )
        self.previous = start + len(data)
        return data

    def close(self):
        self._thread_executor.shutdown(wait=True, cancel_futures=True)
        self.pending = None
        super().close()


class _NativeRangeCache(_NativeReadAhead):
    """A sliding byte window or a fixed first block."""

    name = "bytes"
    header = False
    required_end = 0

    def _fetch(self, start, end):
        file = self.file
        if self.pool is not file.fs._memory_cache:
            self.pool = file.fs._memory_cache
            self.window = self.pool.window()
        part, lo, hi, self.required_end = self.window.range_plan(
            start, end, self.size, self.blocksize, file._raw._read_limit, self.header
        )
        if lo == hi:
            self.hit_count += 1
            return part
        self.miss_count += 1
        self.total_requested_bytes += hi - lo
        prefix = part if lo > start else b""
        suffix = part if hi < end else b""
        skip = max(0, start - lo)
        try:
            data = file._fetch_range(lo, hi)
            if len(data) < self.required_end - lo:
                error = OSError(errno.EIO, "short read while filling cache", file.path)
                error.read_eof = True
                _prepend_read_prefix(error, data, lo)
                raise error
        except (OSError, NotImplementedError) as error:
            if getattr(error, "read_offset", lo) == lo:
                error.read_prefix = _clip_read_prefix(error, skip, end - lo)
                _prepend_read_prefix(error, prefix, start)
            raise
        self.window.fill_range(
            lo, data, self.blocksize, self.header, file._cache_options.get("trim", True)
        )
        return prefix + data[skip : end - lo] + suffix


class _NativeHeaderCache(_NativeRangeCache):
    name = "first"
    header = True


class _NativeRegionsCache(_NativeReadAhead):
    """Immutable whole-file snapshots or caller-supplied known parts."""

    def __init__(self, file):
        super().__init__(file)
        self.name = file.cache_type
        self.regions = None

    def initialize(self):
        options = self.file._cache_options
        data = options.get("data")
        self.available = self.size
        if self.name == "all":
            if data is None:
                self.miss_count += 1
                self.total_requested_bytes += self.size
                group = self.file._buffer_group
                if group is not None and self.file.fs.vectorized_buffering:
                    data = group.read_all(self.file)
                else:
                    data = self.file._fetch_range(0, self.size) if self.size else b""
            self.available = len(data)
            entries = [((0, len(data)), data)]
        else:
            entries = list((data or {}).items())
        self.regions = self.file.fs._memory_cache.regions(
            entries, options.get("strict", False)
        )

    def _fetch(self, start, end):
        try:
            result = self.regions.read(start, min(end, self.available))
        except ValueError:
            self.miss_count += 1
            raise
        self.hit_count += 1
        return result

    def close(self):
        self.regions = None
        super().close()


class _NativeListings(MutableMapping):
    """Expose the native listing store through fsspec's directory mapping."""

    def __init__(self, pool, original):
        self.use_listings_cache = original.use_listings_cache
        self.listings_expiry_time = original.listings_expiry_time
        self.max_paths = original.max_paths
        self._store = pool.listings(self.max_paths or None, self.listings_expiry_time)

    def names(self, key):
        entry = self._store.get(os.fsencode(key))
        return None if entry is None else list(entry[1])

    def __getitem__(self, key):
        value = self._store.get(os.fsencode(key))
        if value is None:
            raise KeyError(key)
        return value[0]

    def __setitem__(self, key, value):
        if self.use_listings_cache:
            # Keep a compact projection for repeated ls(detail=False).
            names = tuple(info["name"] for info in value)
            self._store.put(os.fsencode(key), (value, names))

    def __delitem__(self, key):
        if not self._store.remove(os.fsencode(key)):
            raise KeyError(key)

    def __iter__(self):
        return map(os.fsdecode, self._store.keys())

    def __len__(self):
        return self._store.live_count()

    def clear(self):
        self._store.clear()


class _NativeBlockCache(_NativeReadAhead):
    """Fetch complete blocks on demand. Each open has a separate native LRU."""

    name = "blockcache"

    def __init__(self, file):
        super().__init__(file)
        self.maxblocks = file._cache_options.get("maxblocks", 32)
        if self.maxblocks is not None:
            self.maxblocks = max(0, self.maxblocks)

    @property
    def cache(self):
        return self.window

    def cache_info(self):
        return _NativeBackgroundBlocks.CacheInfo(
            self.hit_count,
            self.miss_count,
            self.maxblocks,
            self.window.live_count() if self.window is not None else 0,
        )

    def _fetch(self, start, end):
        file = self.file
        if self.pool is not file.fs._memory_cache:
            self.pool = file.fs._memory_cache
            self.window = self.pool.blocks(self.maxblocks)
        parts = []
        for offset in range(
            start // self.blocksize * self.blocksize, end, self.blocksize
        ):
            data = self.window.get(offset)
            stop = min(offset + self.blocksize, self.size)
            skip = max(0, start - offset)
            if data is None:
                self.miss_count += 1
                self.total_requested_bytes += stop - offset
                try:
                    data = file._fetch_range(offset, stop)
                except (OSError, NotImplementedError) as error:
                    if getattr(error, "read_offset", offset) != offset:
                        raise
                    error.read_prefix = _clip_read_prefix(error, skip, end - offset)
                    _prepend_read_prefix(error, b"".join(parts), start)
                    raise
                self.window.fill(offset, data)
            else:
                self.hit_count += 1
            parts.append(data[skip : end - offset])
        return b"".join(parts)


_NATIVE_WINDOWS = {
    "readahead": (ReadAheadCache, set(), _NativeReadAhead),
    "blockcache": (BlockCache, {"maxblocks"}, _NativeBlockCache),
    "first": (FirstChunkCache, set(), _NativeHeaderCache),
    "bytes": (BytesCache, {"trim"}, _NativeRangeCache),
    "parts": (KnownPartsOfAFile, {"data", "strict"}, _NativeRegionsCache),
    "all": (AllBytes, {"data"}, _NativeRegionsCache),
}


if hasattr(fsspec_caching, "AdaptiveReadaheadCache"):
    _NATIVE_WINDOWS["adaptive"] = (
        fsspec_caching.AdaptiveReadaheadCache,
        {"concurrency", "max_prefetch_size"},
        _NativeAdaptive,
    )


def _allows_partial_fetch(cache, start, end, requested_end):
    if type(cache) in (ReadAheadCache, _NativeReadAhead):
        return True
    # BytesCache can extend a prefix, but prepending must bridge the
    # entire gap before the existing range to preserve its offsets.
    return type(cache) is BytesCache and not (
        cache.start is not None
        and start < cache.start
        and end == cache.start
        # More distant reads replace the window even if read-ahead ends
        # exactly where the old window starts.
        and cache.end - requested_end <= cache.blocksize
    )


def _path_string(path):
    """Coerce scalar paths without losing separators or changing collections."""
    if type(path) is str:
        return path
    return os.fsdecode(path) if isinstance(path, os.PathLike) else path


def _split_protocol_url(url):
    # urlsplit silently drops these characters, aliasing distinct Unix paths.
    if "\t" in url or "\r" in url or "\n" in url:
        tail = url.partition(":")[2]
        if tail.startswith("//"):
            authority = tail[2:].partition("/")[0]
            if any(char in authority for char in "\t\r\n"):
                raise ValueError("invalid whitespace in URL authority")
        url = url.replace("\t", "%09").replace("\r", "%0D").replace("\n", "%0A")
    parsed = urlsplit(url)
    if parsed.netloc and ("?" in url or "#" in url):
        raise ValueError("query strings and fragments are not supported")
    return parsed


def _ipv6_endpoint(host):
    port = None
    if host.startswith("["):
        host, closing, suffix = host[1:].partition("]")
        if not closing or (suffix and not suffix.startswith(":")):
            raise ValueError("invalid IPv6 endpoint")
        if suffix:
            port = int(suffix[1:])
    return IPv6Address(host), port


def _same_host(first, second):
    if first == second:
        return True
    if ":" in first and ":" in second:
        try:
            return _ipv6_endpoint(first) == _ipv6_endpoint(second)
        except ValueError:
            pass
    return first.casefold() == second.casefold()


def _normalize_mode(mode, *, compression=None):
    """Collapse 'b'/'t' characters: 'rt'/'r'/'rb' -> 'r', 'wb+' -> 'w+', ..."""
    if compression is None and type(mode) is str and mode in ("rb", "wb", "ab", "xb"):
        return mode[0]
    if not isinstance(mode, str):
        raise TypeError("mode must be a string")
    base = mode.replace("b", "").replace("t", "")
    if mode.count("b") + mode.count("t") > 1 or base not in (
        "r",
        "r+",
        "w",
        "w+",
        "a",
        "a+",
        "x",
        "x+",
    ):
        raise ValueError(f"unsupported mode: {mode!r}")
    if compression == "zip" and base == "a":
        # fsspec creates a fresh archive and backpatches its directory.
        # Append-only writes would place those updates at EOF instead.
        raise NotImplementedError("ZIP append is unsupported")
    if compression is not None and base.endswith("+"):
        raise NotImplementedError("compressed update modes are unsupported")
    return base


def _writable_byte_view(buffer):
    """Validate a readinto destination before any data is consumed."""
    view = memoryview(buffer)
    if view.readonly:
        raise TypeError("readinto() requires a writable buffer")
    return view.cast("B")


def _is_transport_error(error):
    return (
        isinstance(error, (ConnectionError, TimeoutError))
        or getattr(error, "transport_kind", None) is not None
    )


def _is_uncertain_mutation(error):
    # The original operation may have applied even though the reply could
    # not be replayed from the NFS session cache.
    return (
        _is_transport_error(error)
        or getattr(error, "failure_state", None) == "unknown"
        or (
            getattr(error, "status_domain", None) == "nfs"
            and getattr(error, "status_code", None) == _NFS_RETRY_UNCACHED_REP
        )
    )


def _can_reconnect(error):
    return _is_transport_error(error) and getattr(
        error, "transport_kind", None
    ) not in ("auth", "invalid_reply")


def _errno(error):
    """Read errno from structured failures or legacy/mock integer results."""
    return getattr(error, "errno", error)


def _oserror(errno_code, path, *, index=None):
    """Preserve structured native exceptions; accept legacy/mock errno maps."""
    if isinstance(errno_code, BaseException):
        error = errno_code
    elif errno_code == _ERR_UNSUPPORTED:
        error = NotImplementedError(f"operation is unsupported: {path!r}")
    else:
        # OSError selects the appropriate subclass from an actual OS errno.
        try:
            message = os.strerror(errno_code)
        except (OverflowError, ValueError):
            message = f"errno {errno_code}"
        error = OSError(errno_code, message, path)
    if isinstance(error, OSError) and error.filename is None:
        error.filename = path
    # Native vectors can be subsets of a public request. Their callers supply
    # the public position here, without losing the native status/diagnostics.
    if index is not None:
        error.index = index
    return error


def _require_regular_local_file(attrs, path, index, *, allow_character=False):
    mode = attrs.st_mode
    if not (S_ISREG(mode) or (allow_character and S_ISCHR(mode))):
        code = errno.EISDIR if S_ISDIR(mode) else errno.EINVAL
        raise _oserror(code, path, index=index)
    return attrs


def _check_transfer_destination(source, path, identity, index=None):
    if source is None:
        return
    original = source[1]
    if (
        isinstance(original, tuple)
        and isinstance(identity, tuple)
        and original[0] == identity[0]
        and (original[1] is None or identity[1] is None)
    ):
        error = OSError(
            errno.ENOTSUP, "cannot verify file identity for mounted transfer", path
        )
        raise _oserror(error, path, index=index)
    same = (
        identity in original
        if isinstance(original, frozenset)
        else (
            original in identity
            if isinstance(identity, frozenset)
            else original == identity
        )
    )
    if same:
        error = shutil.SameFileError(
            errno.EINVAL, f"{source[0]!r} and {path!r} are the same file", path
        )
        raise _oserror(error, path, index=index)


def _raise_glob_error(error):
    # A missing glob root contributes no matches to a mixed selection.
    if not isinstance(error, FileNotFoundError):
        raise error


def _expand_paths(fs, strip, path, recursive, maxdepth, assume_literal=False, **kwargs):
    """Expand local or remote sources exactly once, including on older fsspec."""
    # Older supported fsspec versions lack assume_literal and re-expand
    # matched names containing glob characters, potentially forever.
    if maxdepth is not None and maxdepth < 1:
        raise ValueError("maxdepth must be at least 1")
    paths = [path] if isinstance(path, (str, os.PathLike)) else path
    paths = [strip(item) for item in paths]
    expanded = set()
    for item in paths:
        if not assume_literal and has_magic(item):
            glob_options = kwargs
            if kwargs.get("on_error") == "raise":
                glob_options = dict(kwargs, on_error=_raise_glob_error)
            matches = set(fs.glob(item, maxdepth=maxdepth, **glob_options))
            expanded.update(matches)
            if not recursive or (maxdepth is not None and maxdepth <= 1):
                continue
            remaining_depth = None if maxdepth is None else maxdepth - 1
        else:
            matches = [item]
            remaining_depth = maxdepth
        # Glob results are literal paths, even if their names contain
        # brackets, question marks or stars. Reuse bounded find/walk.
        for match in matches:
            if recursive:
                expanded.update(
                    fs.find(
                        match,
                        maxdepth=remaining_depth,
                        withdirs=True,
                        detail=False,
                        **kwargs,
                    )
                )
            if match not in expanded and (not recursive or fs.exists(match)):
                expanded.add(match)
    if not expanded:
        raise FileNotFoundError(paths)
    return sorted(expanded)


def _local_transfer_size(path, index):
    try:
        attrs = os.stat(path)
    except OSError as error:
        _oserror(error, path, index=index)
        raise
    return _require_regular_local_file(attrs, path, index).st_size


def _make_local_transfer_directory(local, path, index):
    try:
        local.makedirs(path, exist_ok=True)
    except OSError as error:
        if index is not None:
            _oserror(error, path, index=index)
        raise


@contextmanager
def _open_local_transfer(path, mode, index=None, *, transfer_source=None):
    # Validate twice: a FIFO can replace the path after the first stat. Do
    # not wait for a peer or truncate a replacement before checking the fd.
    try:
        _require_regular_local_file(
            os.stat(path), path, index, allow_character=mode == "wb"
        )
    except OSError as error:
        if mode == "rb" or not isinstance(error, FileNotFoundError):
            if index is not None:
                _oserror(error, path, index=index)
            raise

    attrs = None

    def opener(filename, flags):
        nonlocal attrs
        fd = os.open(filename, (flags & ~os.O_TRUNC) | os.O_NONBLOCK)
        try:
            attrs = _require_regular_local_file(
                os.fstat(fd), filename, index, allow_character=mode == "wb"
            )
            if flags & os.O_TRUNC and S_ISREG(attrs.st_mode):
                _check_transfer_destination(
                    transfer_source, filename, (attrs.st_dev, attrs.st_ino), index
                )
                os.ftruncate(fd, 0)
        except BaseException:
            os.close(fd)
            raise
        return fd

    with ExitStack() as stack:
        try:
            file = _open_with_cleanup(
                stack,
                open,
                path,
                mode,
                buffering=0 if mode == "wb" else -1,
                opener=opener,
            )
        except OSError as error:
            if index is not None:
                _oserror(error, path, index=index)
            raise
        yield file, attrs


def _rebase_error(error, indices, paths):
    """Map an attributed vector error through the selected public inputs."""
    position = getattr(error, "index", None)
    if (
        isinstance(position, int)
        and not isinstance(position, bool)
        and 0 <= position < len(indices)
    ):
        _oserror(error, paths[position], index=indices[position])


def _info_dict(full_name, attrs):
    """Build an fsspec `info` dict from a native attribute dict."""
    info = {
        "name": full_name,
        "type": attrs["type"],
        "size": attrs.get("size"),
        "mode": attrs.get("mode"),
        "uid": attrs.get("uid"),
        "gid": attrs.get("gid"),
        "nlink": attrs.get("nlink"),
        "fileid": attrs.get("fileid"),
        "fs_id": attrs.get("fs_id"),
        "change": attrs.get("change"),
        "created": attrs.get("created"),
        "created_ns": attrs.get("created_ns"),
        "modified": attrs.get("modified"),
        "modified_ns": attrs.get("modified_ns"),
        "accessed": attrs.get("accessed"),
        "accessed_ns": attrs.get("accessed_ns"),
        "checksum": attrs.get("checksum"),
        "islink": attrs.get("islink", False),
    }
    # POSIX identity fields remain part of the stable fsspec metadata shape
    # even when an NFSv4 principal cannot be mapped safely to a local NSS id.
    # `None` is more accurate than dropping the keys or stripping an arbitrary
    # remote identity domain and potentially reporting the wrong local user.
    return {k: v for k, v in info.items() if v is not None or k in {"uid", "gid"}}


def _timestamp_datetime(info, attribute):
    """Return an aware UTC datetime using available nanosecond metadata."""
    nanoseconds = info.get(f"{attribute}_ns")
    if nanoseconds is not None:
        seconds, fraction = divmod(int(nanoseconds), 1_000_000_000)
        value = datetime.datetime.fromtimestamp(seconds, tz=datetime.timezone.utc)
        return value + datetime.timedelta(microseconds=fraction // 1_000)
    seconds = info.get(attribute)
    if seconds is None:
        return None
    return datetime.datetime.fromtimestamp(seconds, tz=datetime.timezone.utc)


def _depth(path):
    """Number of components below the root for an internal path."""
    if path == "/":
        return 0
    return path.count("/")


class _AuthorityPath(str):
    """A normalized fsspec path that still carries its URL authority."""

    def __new__(cls, path, authority):
        value = super().__new__(cls, path)
        value.authority = authority
        return value

    def __getnewargs__(self):
        return str(self), self.authority


class _WalkBudget:
    """One traversal's remaining materialized-entry and native-path budgets."""

    def __init__(self, fs, root):
        self.fs = fs
        self.root = root
        self.entries = fs.directory_max_entries
        self.path_bytes = fs.directory_max_path_bytes
        self.prefetched = {}
        self.epoch = fs._dircache_epoch_snapshot()

    def native_options(self):
        return {"max_entries": self.entries, "max_path_bytes": self.path_bytes}

    def sync(self):
        epoch = self.fs._dircache_epoch_snapshot()
        if epoch != self.epoch:
            self.release_prefetched()
            self.epoch = epoch

    def _path_cost(self, infos):
        return sum(
            len(
                os.fsencode(
                    self.fs._native_path(self.fs._checked_strip_protocol(info["name"]))
                )
            )
            for info in infos
        )

    def release_prefetched(self):
        if not self.prefetched:
            return False
        for infos in self.prefetched.values():
            self.entries += len(infos)
            self.path_bytes += self._path_cost(infos)
        self.prefetched.clear()
        return True

    def account(self, infos, *, prefetch=False):
        entries = len(infos)
        path_bytes = self._path_cost(infos)
        if entries > self.entries or path_bytes > self.path_bytes:
            if prefetch:
                return False
            # Prefer the current visit over reservations for later siblings.
            self.release_prefetched()
            if entries > self.entries or path_bytes > self.path_bytes:
                raise _oserror(errno.EFBIG, self.fs._fullpath(self.root))
        self.entries -= entries
        self.path_bytes -= path_bytes
        return True

    def listdir(self, native_path):
        try:
            return self.fs._client.listdir(native_path, **self.native_options())
        except OSError as error:
            if error.errno != errno.EFBIG or not self.release_prefetched():
                raise
        return self.fs._client.listdir(native_path, **self.native_options())


def _require_size(attrs, path, *, index=None):
    size = attrs.get("size") if attrs is not None else None
    if size is None:
        raise _oserror(
            OSError(errno.EIO, "file size metadata is unavailable", path),
            path,
            index=index,
        )
    return size


def _range_file_size(attrs, path):
    if attrs is not None and attrs.get("type") == "directory":
        raise IsADirectoryError(errno.EISDIR, "Is a directory", path)
    return _require_size(attrs, path)


def _range_indices(start, end):
    return (
        0 if start is None else operator.index(start),
        None if end is None else operator.index(end),
    )


def _normalize_range(start, end, size=None):
    """Normalize fsspec byte-range bounds for the native unsigned offsets."""
    if start < 0:
        if size is None:
            raise ValueError("size is required for a negative start")
        start = max(0, size + start)
    if end is not None and end < 0:
        if size is None:
            raise ValueError("size is required for a negative end")
        end = size + end
    if end is not None and end == start - 1:
        # LocalFileSystem passes this through to read(-1), which means read to
        # EOF. Preserve that established fsspec behavior for differential
        # compatibility even though it differs from ordinary slice notation.
        end = None
    elif end is not None and end < start:
        raise ValueError("read length must be non-negative or -1")
    return start, end


def _check_range_offsets(start, end):
    if start >= 1 << 64 or end >= 1 << 64:
        raise OverflowError("byte range exceeds unsigned 64-bit offsets")


def _validate_write_mode(mode):
    if mode not in ("overwrite", "create"):
        raise ValueError("mode must be 'overwrite' or 'create'")


def _bounded_batches(sizes, max_items, max_bytes):
    """Yield index lists bounded by both item count and aggregate bytes."""
    batch = []
    batch_bytes = 0
    for index, size in enumerate(sizes):
        size = max(0, int(size or 0))
        if batch and (len(batch) >= max_items or batch_bytes + size > max_bytes):
            yield batch
            batch = []
            batch_bytes = 0
        batch.append(index)
        batch_bytes += size
    if batch:
        yield batch


def _complete_callback(callback, size):
    """Mark one byte-oriented callback complete, including empty transfers."""
    callback.set_size(size)
    callback.relative_update(size)


@contextmanager
def _child_callback(callback, path1, path2):
    """Let progress hooks observe failures without turning them into success."""
    failure = None
    try:
        with callback.branched(path1, path2) as child:
            try:
                yield child
            except BaseException as error:
                failure = error
                raise
    except BaseException as cleanup:
        if failure is not None and cleanup is not failure:
            raise failure from cleanup
        raise
    # A callback may also suppress the transfer error by returning true.
    if failure is not None:
        raise failure


def _complete_child(callback, path1, path2, size):
    """Report one completed item and its byte count to a bulk callback."""
    with _child_callback(callback, path1, path2) as child:
        _complete_callback(child, size)
    callback.relative_update()


def _allocation_error(path, requested, limit):
    """Return the uniform error used when a bytes-returning API exceeds its budget."""
    return OSError(
        errno.EFBIG,
        f"read would allocate {requested} bytes, exceeding the {limit}-byte limit",
        path,
    )


def _read_checkpoint(stream):
    # A decoder may consume bytes before raising, including on its first
    # call. The number of bytes returned cannot recover the initial offset.
    try:
        if stream.seekable():
            return stream.tell()
    except (AttributeError, OSError, NotImplementedError):
        pass
    return None


def _rewind_rejected_read(stream, start, error):
    if start is not None:
        try:
            stream.seek(start)
        except Exception as rewind_error:
            raise error from rewind_error


def _bounded_readlines(stream, hint, fs, path):
    hint = -1 if hint is None else operator.index(hint)
    limit = fs.read_all_max_total_bytes
    lines = []
    consumed = 0
    start = _read_checkpoint(stream)
    try:
        while True:
            # The extra byte distinguishes EOF from a list over budget.
            line = stream.readline(limit - consumed + 1)
            if not line:
                return lines
            consumed += len(line)
            fs._check_read_allocation(consumed, path)
            lines.append(line)
            if hint > 0 and consumed > hint:
                return lines
    except BaseException as error:
        # Earlier lines also belong to this failed call. Restoring a gzip
        # checkpoint must not require the backing file to be available yet.
        if stream._gzip_reader and start is not None:
            stream._gzip_resume = start
        else:
            _rewind_rejected_read(stream, start, error)
        raise


def _binary_lines(data):
    """Split a binary read at LF, retaining each line's terminator."""
    # Reuse a single line even when it ends with LF. BytesIO handles
    # multiple lines in C and, unlike splitlines(), preserves bare CR.
    if data.find(b"\n", 0, -1) < 0:
        return [data] if data else []
    return io.BytesIO(data).readlines()


def _require_empty_read(remote, path, limit, allocation_base=0):
    # Use the pinned size when available, without allocating a data buffer.
    size = getattr(remote, "size", None)
    if size is None:
        size = len(remote.read(1))
    if size:
        raise _allocation_error(path, allocation_base + 1, limit)


def _handle_identity(attrs):
    """Object identity within this filesystem, not a file-version token.

    Native ``created`` fields currently contain POSIX ctime, which changes on
    writes and chmod. Never use them to identify an inode across reconnects.
    IDs are scoped to the configured backend/server. Both filesystem and
    file ID are required; missing fields fail closed. Zero is a valid ID.
    """
    fs_id, file_id = attrs.get("fs_id"), attrs.get("fileid")
    return None if fs_id is None or file_id is None else (fs_id, file_id)


# Unicode 12.1 Default_Ignorable_Code_Point, used by Linux filesystem casefold.
# https://www.unicode.org/Public/12.1.0/ucd/DerivedCoreProperties.txt
_LINUX_CASEFOLD_IGNORABLE = re.compile(
    "[\u00ad\u034f\u061c\u115f-\u1160\u17b4-\u17b5\u180b-\u180e"
    "\u200b-\u200f\u202a-\u202e\u2060-\u206f\u3164\ufe00-\ufe0f"
    "\ufeff\uffa0\ufff0-\ufff8\U0001bca0-\U0001bca3\U0001d173-\U0001d17a"
    "\U000e0000-\U000e0fff]"
)


# Code points that gained folding, canonical decomposition or a nonzero
# combining class after 12.1, through Unicode 17. Older entries are unchanged.
# Derived from CaseFolding.txt and UnicodeData.txt in the same UCD.
_LINUX_CASEFOLD_NEWER = re.compile(
    "([\u0897-\u089f\u08ca-\u08d2\u0c3c\u1715\u1abf-\u1add\u1ae0-\u1aeb\u1c89"
    "\u1dfa\u2c2f\ua7c0\ua7c7\ua7c9\ua7cb-\ua7cc\ua7ce\ua7d0\ua7d2\ua7d4"
    "\ua7d6\ua7d8\ua7da\ua7dc\ua7f5\ua82c\U00010570-\U0001057a"
    "\U0001057c-\U0001058a\U0001058c-\U00010592\U00010594-\U00010595"
    "\U000105c9\U000105e4\U00010d50-\U00010d65\U00010d69-\U00010d6d"
    "\U00010eab-\U00010eac\U00010efa-\U00010efb\U00010efd-\U00010eff"
    "\U00010f82-\U00010f85\U00011070\U00011383\U00011385\U0001138e"
    "\U00011391\U000113c5\U000113c7-\U000113c8\U000113ce-\U000113d0"
    "\U00011938\U0001193d-\U0001193e\U00011943\U00011f41-\U00011f42"
    "\U00016121-\U00016128\U0001612f\U00016d68-\U00016d6a"
    "\U00016ea0-\U00016eb8\U00016ff0-\U00016ff1\U0001e08f\U0001e2ae"
    "\U0001e4ec-\U0001e4ef\U0001e5ee-\U0001e5ef\U0001e6e3\U0001e6e6"
    "\U0001e6ee-\U0001e6ef\U0001e6f5])"
)
_LINUX_CASEFOLD_KNOWN_UNICODE = int(unidata_version.split(".", 1)[0]) <= 17


def _casefold_copy_name(name, *, linux):
    # Use only for scheduling. Preserve the caller's spelling for lookups and I/O.
    if name.isascii():
        return name.lower()
    if any("\ud800" <= character <= "\udfff" for character in name):
        # Casefolding filesystems can compare invalid UTF-8 as opaque bytes.
        return name
    if linux:
        if not _LINUX_CASEFOLD_KNOWN_UNICODE:
            return name
        # Newer characters are opaque and stop combining reordering. An
        # ignored code point also stops reordering before its bytes disappear.
        parts = _LINUX_CASEFOLD_NEWER.split(name)
        parts[::2] = [normalize("NFD", part.casefold()) for part in parts[::2]]
        return _LINUX_CASEFOLD_IGNORABLE.sub("", "".join(parts))
    # RFC 8881 §14.1.3 uses stringprep mapping on NFS case-insensitive exports.
    return "".join(map_table_b2(ch) for ch in name if not in_table_b1(ch))


def _is_copyable_source(kind, *, symlinks=False, directories=True):
    return (
        kind == "file"
        or (directories and kind == "directory")
        or (symlinks and kind == "symlink")
    )


def _copy_file_identity(attrs):
    # Copying a directory or a preserved symlink changes namespace entries.
    if attrs is not None and attrs["type"] == "file":
        return _handle_identity(attrs)
    return None


def _stale_handle_error(path):
    return OSError(errno.ESTALE, "cannot safely restore the original file handle", path)


def _close_reader_on_exit(reader, exc_type, primary_error, traceback, *, close=None):
    """Preserve file failures and retain native cleanup ownership on exit."""
    owner = reader.buffer if isinstance(reader, _TextIOWrapper) else reader
    raw = getattr(owner, "_raw", owner)
    fd = getattr(raw, "_fd", None)
    try:
        (reader.close if close is None else close)()
    except BaseException as cleanup_error:
        current_fd = getattr(raw, "_fd", None)
        if fd is not None or current_fd is not None:
            group = getattr(reader, "_buffer_group", None) or getattr(
                owner, "_buffer_group", None
            )
            tokens = [fd, current_fd]
            if group is not None:
                with group._lock:
                    # A failed member exit is still a close request. Its token
                    # can be deferred without abandoning healthy open siblings.
                    for member in group.files:
                        if member._raw is raw:
                            group._close_requested.add(id(member))
                            break
                    if len(group._close_requested) == len(group.files):
                        tokens.extend(member._raw._fd for member in group.files)
            raw.fs._client.defer_close_many(tokens)
        if primary_error is not None and primary_error is not cleanup_error:
            raise primary_error from cleanup_error
        raise


def _open_with_cleanup(stack, opener, /, *args, **kwargs):
    """Reserve cleanup before an opener can acquire a descriptor."""
    stream = None

    def close_stream(*exc):
        if stream is not None:
            _close_reader_on_exit(stream, *exc)

    stack.push(close_stream)
    stream = opener(*args, **kwargs)
    return stream


def _prefer_group_error(primary, error):
    """Keep the first failure unless a later cancellation must take priority."""
    if primary is None:
        return error
    if (
        error is not None
        and isinstance(primary, Exception)
        and not isinstance(error, Exception)
    ):
        if error.__cause__ is None:
            error.__cause__ = primary
        return error
    return primary


def _write_refusal(error):
    # A previously disabled writer rejects this call before dispatch.
    error.failure_state = "not_attempted"
    return error


def _prefer_group_write_error(primary, error):
    """Retain confirmed uncertainty before an ordinary write rejection."""

    def uncertainty(failure):
        state = getattr(failure, "failure_state", None)
        if state == "unknown":
            return 2
        if state == "not_attempted":
            return 0
        return int(_is_uncertain_mutation(failure))

    if (
        isinstance(primary, Exception)
        and isinstance(error, Exception)
        and uncertainty(error) > uncertainty(primary)
    ):
        return error
    return _prefer_group_error(primary, error)


def _finish_group_files(files):
    """Release every member's local resources, retaining the first failure."""
    first_error = None
    for file in files:
        try:
            file._finish_group_close()
        except BaseException as error:
            first_error = _prefer_group_error(first_error, error)
    return first_error


def _is_buffer_group_exit(hook):
    return getattr(hook, "__func__", None) is _BufferGroup._exit_group and isinstance(
        getattr(hook, "__self__", None), _BufferGroup
    )


def _stock_open_files(open_files, fs, *, allow_older_hook=False):
    return (
        type(open_files) is OpenFiles
        and open_files.fs is fs
        and all(
            type(entry) is OpenFile
            and "close" not in vars(entry)
            and (
                "__exit__" not in vars(entry)
                or (allow_older_hook and _is_buffer_group_exit(vars(entry)["__exit__"]))
            )
            for entry in open_files
        )
    )


class _VectorOpenFiles(list):
    """Keep the native cohort that belongs to this stock OpenFiles result."""

    def __init__(self, files, group):
        super().__init__(files)
        self.group = group
        if isinstance(files, _WrappedFiles):
            self.raw_files = files.raw_files
            self.open_files = files.open_files

    def finish(self):
        self.group._exit_group(None, None, None)


class _OpenFileChains(list):
    """Own the file-object chains needed to close a stock OpenFiles group."""

    def __init__(self, files, chains):
        super().__init__(files)
        # An entry can be opened again in this group or a later one. Keep
        # the fobjects list assigned for each successful open.
        self._chains = chains

    def finish(self):
        chains, self._chains = self._chains, ()
        error = None
        for mode, objects in chains:
            error = _close_open_file_chain(mode, objects, error)
            objects.clear()
        if error is not None:
            raise error


def _close_open_file_chain(mode, objects, error=None):
    # Match stock OpenFile's write flush and wrapper order.
    for stream in reversed(objects):
        try:
            if "r" not in mode and not stream.closed:
                stream.flush()
        except BaseException as failure:
            error = _prefer_group_error(error, failure)
        try:
            _close_reader_on_exit(stream, None, None, None)
        except BaseException as cleanup:
            error = _prefer_group_error(error, cleanup)
    return error


def _open_file_entry(fs, entry, *, opener=None):
    if type(entry) is not OpenFile or entry.fs is not fs:
        return entry.__enter__()
    # Stock OpenFile applies compression after filesystem.open. Use the
    # adapter's wrappers so decoding retains the public byte budget.
    file = (fs.open if opener is None else opener)(
        entry.path,
        entry.mode,
        compression=entry.compression,
        encoding=entry.encoding,
        errors=entry.errors,
        newline=entry.newline,
    )
    entry.fobjects = [file]
    return file


def _enter_individually(open_files, enter=None, *, owner=None):
    """Enter wrappers with primary-error and descriptor ownership preserved."""
    entered = []
    attempted = []
    chains = (
        []
        if owner is not None
        and _stock_open_files(open_files, owner, allow_older_hook=True)
        else None
    )
    try:
        for open_file in open_files:
            previous = None
            if type(open_file) is OpenFile and open_file.fobjects:
                # Stock entry setup can fail before it assigns a new chain.
                # Keep the previous owner's handles out of this attempt.
                previous = open_file.fobjects
                open_file.fobjects = []
            attempted.append((open_file, previous))
            entered.append(open_file.__enter__() if enter is None else enter(open_file))
            if chains is not None:
                chains.append((open_file.mode, open_file.fobjects))
    except BaseException as primary_error:
        cleanup_error = None
        exc = type(primary_error), primary_error, primary_error.__traceback__
        # The failing entry may already own a handle before wrapper setup fails.
        for open_file, previous in reversed(attempted):
            try:
                exit_file = open_file.__exit__
                if type(open_file) is OpenFile and _is_buffer_group_exit(exit_file):
                    # This bound exit hook belongs to the previous cohort.
                    OpenFile.__exit__(open_file, *exc)
                else:
                    exit_file(*exc)
            except BaseException as error:
                cleanup_error = cleanup_error or (
                    error.__cause__ if error is primary_error else error
                )
                for stream in open_file.fobjects:
                    owner = (
                        stream.buffer if isinstance(stream, _TextIOWrapper) else stream
                    )
                    raw = getattr(owner, "_raw", owner)
                    if isinstance(raw, _RawVfsiFile):
                        raw.fs._client.defer_close_many([raw._fd])
            finally:
                if previous is not None:
                    open_file.fobjects = previous
        if cleanup_error is not None:
            raise primary_error from cleanup_error
        raise
    return _OpenFileChains(entered, chains) if chains else entered


def _report_write_error_progress(error, remaining, on_progress, *, native=False):
    if on_progress is None:
        return
    accepted = (
        getattr(error, "characters_written", 0)
        if isinstance(error, BlockingIOError)
        else 0
    )
    if native:
        accepted = getattr(error, "bytes_written", accepted)
    if (
        isinstance(accepted, int)
        and not isinstance(accepted, bool)
        and 0 < accepted <= remaining
    ):
        try:
            on_progress(accepted)
        except BaseException as callback_error:
            raise error from callback_error


def _read_transfer_chunk(file, length, path, index):
    try:
        return file.read(length)
    except (OSError, NotImplementedError) as error:
        if index is not None:
            _oserror(error, path, index=index)
        raise


def _write_fully(
    file, data, on_progress=None, *, none_is_full=False, path=None, index=None
):
    """Finish a chunk without treating a valid short write as completion."""
    offset = 0
    while offset < len(data):
        try:
            written = file.write(data[offset:])
        except (OSError, NotImplementedError) as error:
            if index is not None:
                _oserror(error, path, index=index)
            _report_write_error_progress(
                error,
                len(data) - offset,
                on_progress,
                # Codec and buffered errors can describe different bytes.
                native=isinstance(file, VfsiFile) and not file._buffered_write,
            )
            raise
        if written is None:
            if isinstance(file, io.RawIOBase):
                raise _oserror(
                    BlockingIOError(errno.EAGAIN, "streamed write would block", offset),
                    path if index is not None else None,
                    index=index,
                )
            if none_is_full:
                written = len(data) - offset
        if (
            not isinstance(written, int)
            or isinstance(written, bool)
            or not 0 < written <= len(data) - offset
        ):
            raise _oserror(
                OSError(errno.EIO, "invalid progress during streamed write"),
                path if index is not None else None,
                index=index,
            )
        offset += written
        if on_progress is not None:
            on_progress(written)


def _write_lines(stream, lines):
    if stream.closed:
        raise ValueError("I/O operation on closed file")
    # IOBase ignores short write counts. Complete each line before
    # advancing the iterator, measuring typed buffers in bytes.
    for line in lines:
        if type(line) is not bytes:
            line = bytes(memoryview(line))
        if line:
            _write_fully(stream, line)
        else:
            stream.write(line)  # Preserve write-state checks for empty lines.


class _WriteSpool(tempfile.SpooledTemporaryFile):
    """Keep the rolled spool free of userspace writes and locks at fork."""

    def __init__(self, threshold):
        super().__init__(max_size=threshold, mode="w+b", buffering=0)
        self.max_bytes = None

    def _check_size(self, size):
        if self.max_bytes is not None and size > self.max_bytes:
            raise OSError(errno.EFBIG, "transactional file exceeds backend size limit")

    def write(self, data):
        # SpooledTemporaryFile rolls over only *after* BytesIO allocates
        # the payload and any sparse gap. Move to disk before either grows.
        if data and (not self._rolled or self.max_bytes is not None):
            end = self.tell() + len(data)
            self._check_size(end)
            if not self._rolled and end > self._max_size:
                self.rollover()
        return self._file.write(data)

    def truncate(self, size=None):
        position = self.tell()
        size = position if size is None else operator.index(size)
        self._check_size(size)
        if not self._rolled:
            with self._file.getbuffer() as buffer:
                grows = size > len(buffer)
            if grows:
                if size > self._max_size:
                    self.rollover()
                else:
                    # BytesIO.truncate reports growth without extending. A
                    # write past EOF supplies the same zero fill as ftruncate.
                    try:
                        self._file.seek(size - 1)
                        self._file.write(b"\0")
                    finally:
                        self._file.seek(position)
                    return size
        return self._file.truncate(size)

    def rollover(self):
        if self._rolled:
            return
        buffer = self._file
        with ExitStack() as stack:
            file = stack.enter_context(
                tempfile.TemporaryFile(**self._TemporaryFileArgs)
            )
            # The stdlib rollover assumes one write consumes the full buffer.
            _write_fully(file, buffer.getbuffer())
            file.seek(buffer.tell())
            self._file = file
            self._rolled = True
            del self._TemporaryFileArgs
            stack.pop_all()


def _record_staging_error(owner, error):
    # A caller can catch an encoder failure inside a transaction. Never
    # publish the incomplete spool, even if subsequent cleanup succeeds.
    if isinstance(owner, _OwnedStream):
        owner = owner._owner
    if isinstance(owner, _DeferredWriteFile) and owner._staging_error is None:
        owner._staging_error = error


class _DiscardedCodecOutput(io.BytesIO):
    """Sink for abandoned and inherited codec destructors, including ZIP seeks."""

    def write(self, data):
        # A trailer can follow a seek to a large offset in the parent file.
        # Never allocate space for that offset or touch the parent's spool.
        return memoryview(data).nbytes


class _CompleteWriter:
    """Supply the complete writes expected by text encoders and codecs."""

    def __init__(self, owner):
        self.owner = owner
        self._failed = False

    def __getattr__(self, name):
        return getattr(self.owner, name)

    def _check_write_state(self):
        if isinstance(self.owner, _DeferredWriteFile):
            self.owner._check_staging_state()
        if self._failed:
            raise OSError(
                errno.EIO,
                "wrapped writer has failed",
                getattr(self.owner, "path", None),
            )
        if isinstance(self.owner, VfsiFile):
            if self.owner._buffered_write:
                self.owner._check_write_process()
            if self.owner._write_failed:
                self.owner._raise_write_failure()
            if self.owner._raw._broken:
                raise _write_refusal(
                    ConnectionError("write handle is unusable after a failed operation")
                )

    def flush(self):
        self._check_write_state()
        return self.owner.flush()

    def write(self, data):
        self._check_write_state()
        if type(data) is not bytes:
            data = memoryview(data).cast("B")
        try:
            if not data:
                return self.owner.write(data)
            _write_fully(self.owner, data)
        except BaseException as error:
            # The encoder has already consumed input and cannot reproduce
            # just the unwritten portion. Suppress further writes, including
            # a misplaced trailer or publication of a partial staged stream.
            self._failed = True
            _record_staging_error(self.owner, error)
            raise
        return len(data)


class _TextInput(_CompleteWriter):
    """Supply short binary chunks when the decoder requests read-ahead."""

    def __init__(self, owner, fs):
        super().__init__(owner)
        self.fs = fs

    def read1(self, size=-1):
        if size > 0:
            limit = self.fs.read_all_max_total_bytes
            if limit == 0:
                return self.owner.readline(1)  # Probe EOF without returning data.
            size = min(size, limit)
        return getattr(self.owner, "read1", self.owner.read)(size)


class _TextIOWrapper(PickleableTextIOWrapper):
    """Preserve application failures when text-stream cleanup also fails."""

    _close_failed = False
    _closing_text = False

    def __init__(self, buffer, *args, **kwargs):
        fs = getattr(buffer, "_policy_fs", None)
        if isinstance(buffer, VfsiFile):
            fs = buffer.fs
        source = buffer
        if fs is not None and buffer.readable():
            source = _TextInput(buffer, fs)
        elif isinstance(buffer, (VfsiFile, _DeferredWriteFile)):
            source = _CompleteWriter(buffer)
        super().__init__(source, *args, **kwargs)
        self.args = (buffer, *self.args[1:])

    @property
    def buffer(self):
        owner = super().buffer
        return owner.owner if isinstance(owner, _CompleteWriter) else owner

    def detach(self):
        owner = super().detach()
        if isinstance(owner, _CompleteWriter):
            owner = owner.owner
        file = owner._owner if isinstance(owner, _OwnedStream) else owner
        if isinstance(file, _DeferredWriteFile) and file._wrapper is self:
            file._wrapper = None if file is owner else owner
        return owner

    def write(self, data):
        if self.closed:
            raise ValueError("I/O operation on closed file")
        check = getattr(super().buffer, "_check_write_state", None)
        if check is not None:
            check()
        try:
            return super().write(data)
        except BaseException as error:
            # Error handlers may raise arbitrary exceptions while encoding.
            if isinstance(data, str):
                _record_staging_error(self.buffer, error)
            raise

    def close(self):
        self._closing_text = True
        try:
            if self._close_failed and self.closed:
                # The binary layer may be closed to I/O while it still owns
                # local cleanup. Do not repeat text encoder flushing.
                buffer = self.buffer
                buffer.close()
                self._close_failed = (
                    isinstance(buffer, _OwnedStream) and buffer._owner_close_pending
                )
                return
            super().close()
        except BaseException as error:
            self._close_failed = True
            _record_staging_error(self.buffer, error)
            raise
        finally:
            self._closing_text = False
        self._close_failed = False

    def __exit__(self, *args):
        _close_reader_on_exit(self, *args)

    def __reduce__(self):
        return type(self), self.args


def _discard_codec(writer, stream, archive):
    # Never flush a trailer to an inherited or abandoned transaction spool.
    writer.owner = _DiscardedCodecOutput()
    writer._failed = False
    try:
        stream.close()
    finally:
        if archive is not None:
            archive.close()


class _OwnedStream(io.IOBase):
    """A codec stream whose close also releases its explicitly owned file."""

    _input_floor = 0

    def __init__(self, stream, owner, *, fs=None, path=None, writer=None, archive=None):
        self._discard_codec = None
        if (
            writer is not None
            and isinstance(owner, _DeferredWriteFile)
            and (type(stream) is gzip.GzipFile or archive is not None)
        ):
            # Cyclic GC can clear gzip's internal weakref before its buffer
            # flushes, or finalize a ZIP archive before its member. Keep the
            # codec outside the cycle without rooting the transaction.
            writer.owner = weakref.proxy(owner)
            self._discard_codec = weakref.finalize(
                self, _discard_codec, writer, stream, archive
            )
        self._archive = archive
        self._stream = stream
        self._owner = owner
        self._writer = writer
        self._raw = getattr(owner, "_raw", owner)
        self._policy_fs = fs if fs is not None else getattr(self._raw, "fs", None)
        self._read_path = getattr(self._raw, "path", path)
        self._closed = False
        self._owner_close_pending = True
        self._gzip_reader = isinstance(stream, gzip.GzipFile) and writer is None
        self._gzip_resume = None

    def _check_open(self):
        if self._closed:
            raise ValueError("I/O operation on closed file")

    def _check_write_state(self):
        if self._writer is not None:
            self._writer._check_write_state()

    def __getattr__(self, name):
        if name == "rewind" and self._gzip_reader:

            def rewind():
                self.seek(0)

            return rewind
        attribute = getattr(self._stream, name)
        if not callable(attribute):
            return attribute

        def call(*args, **kwargs):
            self._check_open()
            return attribute(*args, **kwargs)

        return call

    @property
    def closed(self):
        return self._closed

    def _close_owner(self, *exc):
        owner = self._owner
        try:
            _close_reader_on_exit(owner, *exc)
        except BaseException:
            # Live native descriptors now belong to the deferred-close pool.
            # A closed group member can still own local or sibling cleanup.
            group = owner._buffer_group if isinstance(owner, VfsiFile) else None
            self._owner_close_pending = (
                isinstance(owner, VfsiFile)
                and (
                    getattr(owner, "cache", None) is not None
                    or owner._write_spool is not None
                    or (group is not None and group._close_pending())
                )
            ) or (isinstance(owner, _OwnedStream) and owner._owner_close_pending)
            raise
        self._owner_close_pending = False

    def close(self):
        if self._closed:
            if self._owner_close_pending:
                owner = self._owner
                group = owner._buffer_group if isinstance(owner, VfsiFile) else None
                if (
                    isinstance(owner, VfsiFile)
                    and not owner.closed
                    and owner.fs._client.descriptor_valid(owner._fd)
                    and (group is None or not group._close_pending())
                ):
                    return  # The pool still owns the deferred native close.
                self._close_owner(None, None, None)
            return
        # The codec may be finalized before its transaction during GC.
        # Let the inherited owner isolate its spool before any trailer writes.
        if (
            isinstance(self._owner, _DeferredWriteFile)
            and self._owner._pid != os.getpid()
        ):
            self._owner.discard()
            self._owner._check_process()
        # Finalization can emit bytes. Retry only backing-file cleanup.
        self._closed = True
        try:
            with ExitStack() as stack:
                stack.push(self._close_owner)
                if self._discard_codec is not None:
                    if self._owner._staging_error is not None:
                        # Drain rejected gzip writes away from the spool.
                        self._discard_codec()
                        raise self._owner._staging_error
                    self._discard_codec.detach()
                if self._archive is not None:
                    stack.push(partial(_close_reader_on_exit, self._archive))
                self._stream.close()
                self._check_write_state()
        except BaseException as error:
            _record_staging_error(self._owner, error)
            raise

    def __enter__(self):
        self._check_open()
        return self

    def __exit__(self, *args):
        _close_reader_on_exit(self, *args)

    def __iter__(self):
        self._check_open()
        return self

    def __next__(self):
        line = self.readline()
        if not line:
            raise StopIteration
        return line

    def readable(self):
        self._check_open()
        return self._stream.readable()

    def writable(self):
        self._check_open()
        return self._stream.writable()

    def seekable(self):
        self._check_open()
        return self._stream.seekable()

    def _read_stream(self):
        # An interrupted gzip header can consume input without moving the
        # decoded cursor. Rebuild on the pinned file when the caller retries.
        # Keep the checkpoint until the entire seek succeeds, even if the
        # backing file remains unavailable across several attempts.
        start = self._gzip_resume
        if start is not None:
            self._check_open()
            self._owner.seek(0)
            decoder = gzip.GzipFile(fileobj=self._owner, mode="rb")
            try:
                if start and decoder.seek(start) != start:
                    raise OSError(
                        errno.EIO, "short gzip seek during recovery", self._read_path
                    )
            except BaseException:
                decoder.close()
                raise
            previous, self._stream = self._stream, decoder
            self._gzip_resume = None
            previous.close()
        return self._stream

    def seek(self, offset, whence=0):
        self._check_open()
        if not self._gzip_reader:
            return self._stream.seek(offset, whence)
        # Argument errors leave the decoder intact, including buffered data.
        offset = operator.index(offset)
        if not -(1 << 63) <= offset < 1 << 63:
            raise OverflowError("gzip seek offset exceeds signed 64-bit range")
        whence = operator.index(whence)
        if whence not in (io.SEEK_SET, io.SEEK_CUR, io.SEEK_END):
            raise ValueError(f"invalid whence: {whence}")
        start = self.tell()
        try:
            if self._gzip_resume is not None:
                # An explicit seek can recover even if the old checkpoint is
                # past the new EOF. Resolve relative seeks before rebuilding.
                if whence == io.SEEK_CUR:
                    if offset == 0:
                        return start
                    # A valid relative seek can exceed the signed absolute
                    # range. Gzip stops at EOF when seeking past the end.
                    offset = min(start + offset, (1 << 63) - 1)
                    whence = io.SEEK_SET
                self._gzip_resume = 0
            return self._read_stream().seek(offset, whence)
        except BaseException:
            self._gzip_resume = start
            raise

    def tell(self):
        self._check_open()
        if self._gzip_resume is not None:
            return self._gzip_resume
        return self._stream.tell()

    def truncate(self, size=None):
        self._check_open()
        return self._stream.truncate(size)

    def write(self, data):
        self._check_open()
        self._check_write_state()
        # Reject invalid buffers before the codec can consume any input.
        if self._writer is not None and type(data) is not bytes:
            data = memoryview(data).cast("B")
        try:
            return self._stream.write(data)
        except BaseException as error:
            _record_staging_error(self._owner, error)
            raise

    def flush(self):
        self._check_open()
        self._check_write_state()
        try:
            return self._stream.flush()
        except BaseException as error:
            _record_staging_error(self._owner, error)
            raise

    def fileno(self):
        self._check_open()
        return self._stream.fileno()

    def _read_bounded(self, operation, size):
        self._check_open()
        size = -1 if size is None else operator.index(size)
        # Validate and handle zero-byte probes before replaying gzip input.
        # peek(0) is a hint and may still return data.
        if self._gzip_resume is not None and size == 0 and operation != "peek":
            return b""
        stream = self._read_stream()
        method = (
            getattr(stream, "read1", stream.read)
            if operation == "read1"
            else getattr(stream, operation)
        )
        single = operation in ("read1", "peek")
        line = operation == "readline"
        advances = operation != "peek"
        fs = self._policy_fs
        if fs is None:
            return method(size)
        limit = max(fs.read_all_max_total_bytes, self._input_floor)
        # Probe past the budget by one byte, without reserving a buffer as
        # large as the budget or passing an overflowing Py_ssize_t size.
        remaining = limit + 1 if size < 0 else min(size, limit + 1)
        chunks = []
        consumed = 0
        start = (
            _read_checkpoint(self._stream) if advances or self._gzip_reader else None
        )
        try:
            step = sys.maxsize if single and size >= 0 else _CODEC_READ_CHUNK
            while True:
                requested = min(remaining, step)
                data = method(requested)
                consumed += len(data)
                if consumed > limit:
                    raise _allocation_error(self._read_path, consumed, limit)
                if not chunks and (
                    single
                    or len(data) < requested
                    or len(data) == remaining
                    or (line and data.endswith(b"\n"))
                ):
                    return data
                if data:
                    chunks.append(data)
                if len(data) < requested or (line and data.endswith(b"\n")):
                    break
                remaining -= len(data)
                if remaining == 0:
                    break
                step = min(step * 2, _CODEC_INPUT_FLOOR)
            return b"".join(chunks)
        except BaseException as error:
            if self._gzip_reader and start is not None:
                self._gzip_resume = start
            else:
                _rewind_rejected_read(self._stream, start, error)
            raise

    def read(self, size=-1):
        return self._read_bounded("read", size)

    def read1(self, size=-1):
        return self._read_bounded("read1", size)

    def _readinto(self, b, read):
        view = _writable_byte_view(b)
        data = read(len(view))
        view[: len(data)] = data
        return len(data)

    def readinto(self, b):
        return self._readinto(b, self.read)

    def readinto1(self, b):
        return self._readinto(b, self.read1)

    def peek(self, size=0):
        # Codecs treat size as a hint and may return more; check actual bytes.
        return self._read_bounded("peek", size)

    def readline(self, size=-1):
        return self._read_bounded("readline", size)

    def readlines(self, hint=-1):
        self._check_open()
        fs = self._policy_fs
        if fs is None:
            return io.IOBase.readlines(self, hint)
        return _bounded_readlines(self, hint, fs, self._read_path)


def _codec_stream(codec, file, mode, *, fs=None, path=None):
    # A decoder can ask for a full input block or an exact header even
    # when the caller requests one decoded byte. Limit compressed input
    # independently and keep the decoded budget on the outer stream.
    if mode == "r":
        if isinstance(file, VfsiFile):
            file._raw._input_floor = _CODEC_INPUT_FLOOR
        elif isinstance(file, _OwnedStream):
            file._input_floor = _CODEC_INPUT_FLOOR
    writer = None if mode == "r" else _CompleteWriter(file)
    if (
        writer is not None
        and codec == "zip"
        and compr[codec] is getattr(fsspec_compression, "unzip", None)
    ):
        # fsspec's default ZIP writer only closes the archive if member
        # close succeeds. Own both so neither outlives the backing spool.
        with ExitStack() as stack:
            archive = _open_with_cleanup(stack, zipfile.ZipFile, writer, mode="w")
            member = _open_with_cleanup(stack, archive.open, "file", mode="w")
            result = _OwnedStream(
                member, file, fs=fs, path=path, writer=writer, archive=archive
            )
            stack.pop_all()
            return result
    stream = compr[codec](file if writer is None else writer, mode=mode)
    return _OwnedStream(stream, file, fs=fs, path=path, writer=writer)


def _validate_text_options(options):
    # Use the same stdlib validation as the actual wrapper, without opening
    # a file that a write mode could create or truncate.
    with io.TextIOWrapper(io.BytesIO(), **options):
        pass


def _open_with_wrappers(fs, opener, path, mode="rb", compression=None, **kwargs):
    """Construct text/codecs with one owner and shared failure cleanup."""
    codec = get_compression(path, compression) if compression is not None else None
    base_mode = _normalize_mode(mode, compression=codec)
    text = "b" not in mode
    if codec is None and not text:
        # The opener transfers the binary stream directly to the caller.
        return opener(path, mode, **kwargs)
    text_kwargs = {
        key: kwargs.pop(key)
        for key in ("encoding", "errors", "newline")
        if text and key in kwargs
    }
    binary_mode = mode.replace("t", "") + "b" if text else mode
    if codec is not None and base_mode == "r":
        kwargs["_input_floor"] = _CODEC_INPUT_FLOOR
    if text_kwargs and base_mode != "r":
        _validate_text_options(text_kwargs)
    file = None
    try:
        with ExitStack() as stack:
            file = _open_with_cleanup(stack, opener, path, binary_mode, **kwargs)
            stream = file
            if codec is not None:
                stream = _open_with_cleanup(
                    stack, _codec_stream, codec, file, base_mode[0], fs=fs, path=path
                )
            if text:
                stream = _TextIOWrapper(stream, **text_kwargs)
            if isinstance(file, _DeferredWriteFile):
                # fsspec enrolls the binary spool, but pending text and
                # compression trailers belong to the outermost stream.
                file._wrapper = stream
            stack.pop_all()
            return stream
    except BaseException as primary:
        if isinstance(file, _DeferredWriteFile):
            transaction = fs._transaction
            if transaction is not None and file in transaction.files:
                transaction.files.remove(file)
            try:
                file.discard()
            except BaseException as cleanup:
                raise primary from cleanup
        raise


_NativeSession = namedtuple("_NativeSession", "native identity pid generation")


class _ResilientClient:
    """Own a native session with fork detection and safe read reconnects."""

    _IDEMPOTENT = frozenset(
        {
            "minor_version",
            "smb_dialect",
            "capabilities",
            "server_copy_enabled",
            "stat",
            "lstat",
            "exists",
            "stat_many",
            "lstat_many",
            "exists_many",
            "read_many",
            "read_all_many",
            "listdir",
            "listdir_many",
            "walk",
            "readlink",
            "getcwd",
        }
    )

    def __init__(
        self,
        native_module,
        factory_args,
        auto_reconnect=True,
        observer=None,
        read_cache=None,
    ):
        self._read_cache = read_cache
        self._observer = observer
        self._native_module = native_module
        self._factory_args = factory_args
        self._auto_reconnect = auto_reconnect
        self._session = None
        self._retiring = None
        with self._connect_native() as (native, identity):
            self._session = _NativeSession(native, identity, os.getpid(), 0)

    @contextmanager
    def _connect_native(self):
        current = self._session
        native = None
        try:
            if self._observer is not None and current is not None:
                self._observer.replacing()
            native = self._native_module.NfsClient(*self._factory_args)
            probe = getattr(native, "_nfs_server_identity", None)
            identity = probe() if probe is not None else None
            if (
                current is not None
                and current.identity is not None
                and identity != current.identity
            ):
                raise OSError(
                    errno.ESTALE, "NFS server identity changed during reconnect"
                )
            if self._read_cache is not None:
                if not identity:
                    raise ValueError("native cache requires verified server identity")
                if current is not None:
                    self._read_cache.clear()
                native._attach_cache(self._read_cache)
            observer = self._observer
            candidate = observer.prepare(native) if observer is not None else None
            try:
                yield native, identity
            finally:
                # Only publish capabilities if this session actually took over.
                if observer is not None and self._session is not current:
                    observer.publish(candidate)
        except BaseException as error:
            # Keep ownership of a candidate until its state is published.
            if native is not None and (current is None or self._session is current):
                try:
                    native.shutdown()
                except BaseException as cleanup:
                    raise error from cleanup
            raise

    @property
    def _native(self):
        return self._session.native

    @property
    def generation(self):
        return self._session.generation

    @property
    def closed(self):
        return self._native is None and self._retiring is None

    def ensure_ready(self):
        if self._native is None:
            raise ValueError("filesystem is closed")
        if self._session.pid != os.getpid():
            self.reconnect()

    def _release_retiring(self):
        session = self._retiring
        if session is None:
            return
        if session is self._session:
            # Cancellation arrived before replacement was published.
            self._retiring = None
            return
        try:
            if session.pid != os.getpid():
                # A child must not CLOSE handles or destroy its parent's session.
                session.native._abandon_after_fork()
            else:
                session.native.shutdown()
        except Exception as error:
            self._retiring = None
            # Ignore a lost connection only when retiring a replaced session.
            # Explicit shutdown and delayed storage errors still reach callers.
            if self._native is None or not _can_reconnect(error):
                raise
        self._retiring = None

    def reconnect(self):
        self._release_retiring()
        current = self._session
        with self._connect_native() as (native, identity):
            replacement = _NativeSession(
                native, identity, os.getpid(), current.generation + 1
            )
            # Publish the generation with the native handle so interruption cannot
            # leave old descriptor tokens referring to the replacement session.
            if current.native is not None:
                self._retiring = current
            self._session = replacement
        self._release_retiring()

    def shutdown(self):
        self._release_retiring()
        current = self._session
        if current.native is not None:
            self._retiring = current
            self._session = current._replace(
                native=None, generation=current.generation + 1
            )
            self._release_retiring()

    def _call_session(self, session, name, /, *args, **kwargs):
        # A signal handler can reconnect even under a reentrant owner lock.
        # Keep explicit client overrides, but bypass the dynamic path proxy
        # for operations whose native descriptors belong to one session.
        self.ensure_ready()
        target = vars(self).get(name)
        if target is None:
            target = getattr(session.native, name)
        if self._session is not session:
            raise _RetiredDescriptorError(
                errno.EBADF, "session changed before dispatch"
            )
        if self._observer is not None:
            return self._observer.call(name, target, args, kwargs)
        return target(*args, **kwargs)

    # Scalar descriptor calls must never be replayed on a new session.
    # Resolve the current native handle at call time without constructing
    # a dynamic dispatch closure or performing two readiness checks.
    def pread(self, *args, **kwargs):
        self.ensure_ready()
        return self._native.pread(*args, **kwargs)

    def fstat(self, *args, **kwargs):
        self.ensure_ready()
        return self._native.fstat(*args, **kwargs)

    def open(self, *args, **kwargs):
        self.ensure_ready()
        return self._native.open(*args, **kwargs)

    def close(self, *args, **kwargs):
        self.ensure_ready()
        return self._native.close(*args, **kwargs)

    def __getattr__(self, name):
        self.ensure_ready()
        target = getattr(self._native, name)
        if not callable(target):
            return target

        def call(*args, **kwargs):
            self.ensure_ready()
            try:
                target = getattr(self._native, name)
                if self._observer is not None:
                    return self._observer.call(name, target, args, kwargs)
                return target(*args, **kwargs)
            except OSError as error:
                if (
                    not _can_reconnect(error)
                    or not self._auto_reconnect
                    or name not in self._IDEMPOTENT
                ):
                    raise
                self.reconnect()
                return getattr(self._native, name)(*args, **kwargs)

        return call


_FORK_POOLS = weakref.WeakSet()


def _reset_pool_locks_after_fork():
    for pool in _FORK_POOLS:
        pool._reset_locks_after_fork()


if hasattr(os, "register_at_fork"):
    # The interpreter retains registered hooks for its lifetime. Keep one
    # hook and weak ownership so retired filesystems leave no callbacks.
    os.register_at_fork(after_in_child=_reset_pool_locks_after_fork)


class _RetiredDescriptorError(OSError):
    """A token was rejected by the pool before any native call."""


class _ClientPool:
    """Bounded pool of independent native sessions with virtual descriptors.

    Path operations are distributed across sessions, while a virtual file
    descriptor is always routed back to the session that opened it. This
    avoids the native client's per-session mutex becoming a filesystem-wide
    serialization point without sacrificing vector operations within a batch.
    """

    _FD_METHODS = frozenset(
        {
            "close",
            "read",
            "write",
            "write_positioned",
            "pread",
            "pwrite",
            "fseek",
            "fstat",
            "ftruncate",
        }
    )
    _FD_MANY_METHODS = frozenset(
        {
            "fstat_many",
            "pread_many",
            "pwrite_many",
            "append_many",
            "close_many",
            "preadv",
            "pwritev",
            "appendv",
        }
    )

    def __init__(
        self,
        native_module,
        factory_args,
        size=1,
        auto_reconnect=True,
        observer_factory=None,
        read_cache=None,
    ):
        # Allocate the pool before opening any native resources.
        # Only the compound open API carries the per-file caching decision.
        # Mixed-mode and recovery opens stay direct, including after retries.
        self._direct_open_options = {"_bypass": True} if read_cache is not None else {}
        self._clients = [None] * size
        self._auto_reconnect = auto_reconnect
        self._native_has_open_attrs = hasattr(
            native_module.NfsClient, "_open_read_many_with_attrs"
        )
        self._native_has_vector_outcomes = all(
            hasattr(native_module.NfsClient, name)
            for name in ("preadv", "pwritev", "appendv")
        )
        try:
            self._native_has_deferred_close = (
                "_deferred"
                in inspect.signature(native_module.NfsClient.close_many).parameters
            )
        except (AttributeError, TypeError, ValueError):
            self._native_has_deferred_close = False
        self._lock = threading.RLock()
        # Serialize post-fork recovery across the child's threads.
        self._reconnect_lock = threading.RLock()
        self._session_transitions = set()
        self._client_locks = [threading.RLock() for _ in self._clients]
        self._closing_clients = {}
        self._next_client = 0
        # Keep ordinary invalid descriptors such as -1 invalid at the public
        # seam. Virtual handles occupy a remote, monotonically decreasing range.
        self._fd_tokens = count(-(1 << 62), -1)
        self._fds = {}
        self._deferred_close = set()
        self._closed_generation = 0
        self._pid = os.getpid()
        self._cwd = "/"
        self._filesystem_ref = None
        self._buffer_groups = weakref.WeakSet()
        self._raw_files = weakref.WeakSet()
        try:
            for index in range(size):
                self._clients[index] = _ResilientClient(
                    native_module,
                    factory_args,
                    auto_reconnect=False,
                    read_cache=read_cache,
                    observer=observer_factory() if observer_factory else None,
                )
            identities = {client._session.identity for client in self._clients}
            if len(identities) > 1:
                raise OSError(
                    errno.ESTALE, "NFS sessions negotiated different server identities"
                )
            self._server_identity = next(iter(identities), None)
            if hasattr(os, "register_at_fork"):
                _FORK_POOLS.add(self)
        except BaseException as error:
            cleanup_error = None
            for client in self._clients:
                if client is None:
                    break
                try:
                    client.shutdown()
                except BaseException as cleanup:
                    cleanup_error = _prefer_group_error(cleanup_error, cleanup)
            if cleanup_error is not None:
                raise error from cleanup_error
            raise

    def _reset_locks_after_fork(self):
        """Discard locks that may be owned by threads absent in the child."""
        self._lock = threading.RLock()
        self._reconnect_lock = threading.RLock()
        self._session_transitions.clear()
        self._client_locks = [threading.RLock() for _ in self._client_locks]
        for raw in self._raw_files:
            raw._reset_open_lock()
        fs = self._filesystem_ref() if self._filesystem_ref is not None else None
        if fs is not None:
            fs._reset_cache_locks()
            if getattr(fs, "_memory_cache", None) is not None:
                fs._memory_cache = fs._native_module.NativeMemoryCache(
                    fs.cache_memory_bytes
                )
        for group in self._buffer_groups:
            group._reset_after_fork()

    @property
    def generation(self):
        clients = self._clients
        if not clients:
            return self._closed_generation
        if len(clients) == 1:
            return clients[0].generation
        return sum(client.generation for client in clients)

    @property
    def closed(self):
        return not self._clients

    def _choose_owner(self):
        with self._lock:
            if not self._clients:
                raise ValueError("filesystem is closed")
            index = self._next_client % len(self._clients)
            self._next_client += 1
            return index

    def _active_client(self, owner):
        # Shutdown clears the list before waiting for sessions. Revalidate
        # queued operations once they have acquired the owner lock.
        clients = self._clients
        if not clients:
            raise ValueError("filesystem is closed")
        return clients[owner]

    def _register(self, owner, native_fd, session, token=None):
        with self._lock:
            if owner >= len(self._clients):
                raise ValueError("filesystem is closed")
            if self._clients[owner]._session is not session:
                raise OSError(errno.ESTALE, "session changed while opening files")
            if token is None:
                token = next(self._fd_tokens)
            self._fds[token] = (owner, native_fd, session.generation)
            return token

    def _defer_opened(self, owner, descriptors, tokens, session):
        if owner >= len(self._clients) or self._clients[owner]._session is not session:
            # Shutdown or reconnect owns cleanup of the original session.
            return ()
        if tokens is None:
            # Interrupted before registration. Any partially allocated tokens
            # were never published and need not be reused.
            tokens = list(islice(self._fd_tokens, len(descriptors)))
        for token, fd in zip(tokens, descriptors):
            self._fds[token] = (owner, fd, session.generation)
        self._deferred_close.update(tokens)
        return tokens

    def _register_opened(self, owner, descriptors, session):
        # Reserve this call's exact tokens before publishing any descriptor.
        # A signal handler can open another file under both reentrant locks.
        tokens = None
        try:
            with self._lock:
                tokens = list(islice(self._fd_tokens, len(descriptors)))
                for token, fd in zip(tokens, descriptors):
                    self._register(owner, fd, session, token)
            return tokens
        except BaseException as error:
            with self._lock:
                pending = self._defer_opened(owner, descriptors, tokens, session)
            if pending:
                cleanup = self._close_setup_handles(pending, len(pending))
                if cleanup is not None and cleanup is not error:
                    raise error from cleanup
            raise

    def _live_descriptor(self, token):
        # Caller holds the pool lock. Reconnect may publish a new session
        # before it can acquire this lock to prune the old descriptors.
        mapping = self._fds.get(token)
        if mapping is not None:
            owner, _, generation = mapping
            if (
                owner < len(self._clients)
                and self._clients[owner].generation == generation
            ):
                return mapping
            self._fds.pop(token)
            self._deferred_close.discard(token)
        return None

    def _resolve(self, token):
        with self._lock:
            mapping = self._live_descriptor(token)
            if mapping is None:
                raise _RetiredDescriptorError(errno.EBADF, "Bad file descriptor")
            owner, native_fd, _ = mapping
            return owner, native_fd, self._clients[owner]

    def _resolve_many(self, tokens):
        resolved = []
        with self._lock:
            for index, token in enumerate(tokens):
                mapping = self._live_descriptor(token)
                if mapping is None:
                    error = _RetiredDescriptorError(errno.EBADF, "Bad file descriptor")
                    error.index = index
                    raise error
                owner, native_fd, _ = mapping
                resolved.append((owner, native_fd, self._clients[owner]))
        return resolved

    def descriptor_valid(self, token):
        """Return whether a virtual descriptor still belongs to a live session."""
        with self._lock:
            return self._live_descriptor(token) is not None

    def defer_close_many(self, tokens):
        """Retain cleanup ownership when setup fails and CLOSE is unavailable."""
        with self._lock:
            self._deferred_close.update(
                token for token in tokens if self._live_descriptor(token) is not None
            )

    def _tokens_by_owner(self, tokens):
        with self._lock:
            by_owner = {}
            for token in dict.fromkeys(tokens):
                mapping = self._live_descriptor(token)
                if mapping is not None:
                    by_owner.setdefault(mapping[0], []).append(token)
            return by_owner

    def _close_live_token(self, token):
        with self._lock:
            mapping = self._live_descriptor(token)
        if mapping is not None:
            self._close_live_tokens(mapping[0], [token], scalar=True)

    def _close_live_tokens(self, owner, tokens, *, scalar=False):
        if not self.closed and self._pid != os.getpid():
            self.ensure_ready()
        # Revalidate after taking the same lock used for session retirement.
        # Keep it through CLOSE so the vector cannot acquire stale tokens.
        with self._client_locks[owner]:
            if scalar:
                with self._lock:
                    mapping = self._live_descriptor(tokens[0])
                if mapping is None or mapping[0] != owner:
                    return
                live = tokens
            else:
                live = self._tokens_by_owner(tokens).get(owner)
            if live:
                try:
                    if scalar:
                        self.close(live[0])
                    else:
                        self.close_many(live)
                except (OSError, ValueError, NotImplementedError) as error:
                    if self.closed and (
                        isinstance(error, ValueError)
                        or (isinstance(error, OSError) and error.errno == errno.EBADF)
                    ):
                        return
                    position = getattr(error, "index", None)
                    if type(position) is int and 0 <= position < len(live):
                        # close_many already reconciled confirmed slots
                        # against the exact tokens it submitted.
                        error.index = tokens.index(live[position])
                    raise

    def _close_setup_handles(self, tokens, batch_size):
        first_error = None
        for owner, owned in self._tokens_by_owner(tokens).items():
            for start in range(0, len(owned), batch_size):
                batch = owned[start : start + batch_size]
                try:
                    self._close_live_tokens(owner, batch)
                except BaseException as error:
                    first_error = first_error or error
                    self.defer_close_many(batch)
        return first_error

    def _discard_tokens(self, tokens):
        with self._lock:
            for token in tokens:
                self._fds.pop(token, None)
                self._deferred_close.discard(token)

    def _discard_confirmed_closes(self, error, tokens):
        # An error index identifies one failed input, never a successful prefix.
        indices = getattr(error, "_closed_indices", None)
        if isinstance(indices, (list, tuple)) and all(
            type(index) is int and 0 <= index < len(tokens) for index in indices
        ):
            self._discard_tokens([tokens[index] for index in indices])

    def _close_deferred_many(self, client, session, fds):
        # Older native modules lack ownership reconciliation; keep their
        # ordinary cleanup signature usable when the shared Python layer updates.
        if self._native_has_deferred_close:
            return client._call_session(session, "close_many", fds, _deferred=True)
        return client._call_session(session, "close_many", fds)

    def _retry_deferred_closes(self):
        """Best-effort retry descriptors orphaned by a failed setup cleanup."""
        with self._lock:
            by_owner = {}
            for token in tuple(self._deferred_close):
                mapping = self._live_descriptor(token)
                if mapping is not None:
                    by_owner.setdefault(mapping[0], []).append(token)
                else:
                    self._deferred_close.discard(token)
        for owner, tokens in by_owner.items():
            with self._client_locks[owner]:
                with self._lock:
                    if not self._clients:
                        continue
                    client = self._clients[owner]
                    session = client._session
                    live = []
                    for token in tokens:
                        mapping = self._live_descriptor(token)
                        if mapping is not None and mapping[0] == owner:
                            live.append((token, mapping[1]))
                    if not live:
                        continue
                try:
                    self._close_deferred_many(
                        client, session, [native_fd for _, native_fd in live]
                    )
                except BaseException as error:
                    self._discard_confirmed_closes(error, [token for token, _ in live])
                    if not isinstance(error, Exception):
                        raise
                    if self._auto_reconnect and _can_reconnect(error):
                        with suppress(Exception):
                            self._reconnect_client(owner)
                else:
                    self._discard_tokens([token for token, _ in live])

    def _session_transition_active(self):
        return threading.get_ident() in self._session_transitions

    def _check_session_transition(self):
        if self._session_transition_active():
            raise RuntimeError("reentrant NFS session transition")

    @contextmanager
    def _session_transition(self):
        # Lifecycle calls can reenter from a signal handler despite the
        # reentrant owner locks. One transition must own publication/retirement.
        self._check_session_transition()
        thread = threading.get_ident()
        try:
            self._session_transitions.add(thread)
            yield
        finally:
            self._session_transitions.discard(thread)

    def ensure_ready(self):
        if self.closed:
            raise ValueError("filesystem is closed")
        current_pid = os.getpid()
        if self._pid != current_pid:
            self._check_session_transition()
            with self._reconnect_lock:
                # Another child thread may have completed recovery while this
                # thread waited. Only one thread may rebuild inherited sessions.
                if self._pid != current_pid:
                    self._reconnect_all()

    def _reconnect_client(self, owner):
        """Replace one failed session without disrupting healthy pool members."""
        with self._session_transition(), self._client_locks[owner]:
            with self._lock:
                if owner >= len(self._clients):
                    raise ValueError("filesystem is closed")
                client = self._clients[owner]
                cwd = self._cwd
                previous_generation = client.generation
            try:
                client.reconnect()
                if cwd != "/":
                    client.chdir(cwd)
            finally:
                # reconnect() installs the replacement before retiring the old
                # session. Even if retirement fails, old descriptors can never
                # be sent to the replacement connection.
                if client.generation != previous_generation:
                    with self._lock:
                        stale = [
                            token
                            for token, (token_owner, _, generation) in self._fds.items()
                            if token_owner == owner and generation != client.generation
                        ]
                        self._discard_tokens(stale)

    def reconnect_descriptor(self, token):
        """Reconnect only if the token still belongs to the affected session."""
        for owner in self._tokens_by_owner([token]):
            with self._client_locks[owner]:
                if self.descriptor_valid(token):
                    self._reconnect_client(owner)

    def _reconnect_all(self):
        with self._lock:
            if not self._clients:
                raise ValueError("filesystem is closed")
            owners = range(len(self._clients))
        error = None
        for owner in owners:
            try:
                self._reconnect_client(owner)
            except BaseException as exc:
                error = error or exc
        if error is not None:
            raise error
        self._pid = os.getpid()

    def reconnect(self):
        self._check_session_transition()
        with self._reconnect_lock:
            self._reconnect_all()

    def shutdown(self):
        with self._session_transition():
            with self._lock:
                if self._clients:
                    # Reject new I/O while keeping sessions reachable for a later
                    # close if interrupted before their owner lock is acquired.
                    self._closing_clients.update(enumerate(self._clients))
                    self._closed_generation = self.generation + 1
                    self._clients = []
                self._fds.clear()
                self._deferred_close.clear()
                owners = tuple(self._closing_clients)
            error = None
            for owner in owners:
                try:
                    with self._client_locks[owner]:
                        with self._lock:
                            client = self._closing_clients.get(owner)
                        if client is not None:
                            try:
                                if not client.closed:
                                    client.shutdown()
                            finally:
                                if client.closed:
                                    with self._lock:
                                        del self._closing_clients[owner]
                except BaseException as exc:
                    error = error or exc
            if error is not None:
                raise error

    def open(self, path, mode, *, _nonblocking=False, **kwargs):
        self.ensure_ready()
        self._retry_deferred_closes()
        owner = self._choose_owner()
        with self._client_locks[owner]:
            client = self._active_client(owner)
            session = client._session
            if _nonblocking and mode == "wb":
                fd = client._call_session(session, "_open_nonblocking_write", path)
            elif _nonblocking:
                fd = client._call_session(session, "_open_nonblocking", path)
            else:
                fd = client._call_session(
                    session, "open", path, mode, **kwargs, **self._direct_open_options
                )
            return self._register_opened(owner, (fd,), session)[0]

    def open_many(self, paths, modes, *, _nonblocking=False):
        if _nonblocking and (
            len(paths) != len(modes) or any(mode != "rb" for mode in modes)
        ):
            raise ValueError("nonblocking vector open requires read-only modes")
        self.ensure_ready()
        self._retry_deferred_closes()
        owner = self._choose_owner()
        with self._client_locks[owner]:
            client = self._active_client(owner)
            session = client._session
            fds = (
                client._call_session(session, "_open_many_nonblocking", paths)
                if _nonblocking
                else client._call_session(
                    session, "open_many", paths, modes, **self._direct_open_options
                )
            )
            return self._register_opened(owner, fds, session)

    def _open_read_many_with_attrs(self, paths, bypass=False):
        self.ensure_ready()
        self._retry_deferred_closes()
        owner = self._choose_owner()
        with self._client_locks[owner]:
            client = self._active_client(owner)
            session = client._session
            fds, attrs = client._call_session(
                session,
                "_open_read_many_with_attrs",
                paths,
                *([True] if bypass else []),
            )
            return self._register_opened(owner, fds, session), attrs

    _supports_nonblocking_open_many = True

    def open_many_independent(self, paths, modes, *, nonblocking=False):
        """Open descriptors concurrently across independent pooled sessions.

        Unlike open_many, this does not make one vector OPEN: every file
        must remain attached to its own session so later positional operations
        can run concurrently. It is intended for bounded reader pools.
        """
        if len(paths) != len(modes):
            raise ValueError("paths and modes must have equal lengths")
        self.ensure_ready()
        self._retry_deferred_closes()
        if not paths:
            return []
        with self._lock:
            if not self._clients:
                raise ValueError("filesystem is closed")
            pool_size = len(self._clients)
            start = self._next_client
            self._next_client += len(paths)
            owners = [(start + index) % pool_size for index in range(len(paths))]

        opened = [None] * len(paths)
        abandoned = False

        def open_one(index):
            owner = owners[index]
            with self._client_locks[owner]:
                client = self._active_client(owner)
                session = client._session
                native_fd = (
                    client._call_session(session, "_open_nonblocking", paths[index])
                    if nonblocking
                    else client._call_session(
                        session, "open", paths[index], modes[index]
                    )
                )
                token = self._register_opened(owner, (native_fd,), session)[0]
                with self._lock:
                    if abandoned:
                        # Shutdown may itself have been interrupted. Late
                        # successes still retain explicit cleanup ownership.
                        if self._live_descriptor(token) is not None:
                            self._deferred_close.add(token)
                    else:
                        opened[index] = token

        failures = []
        try:
            with ThreadPoolExecutor(max_workers=min(len(paths), pool_size)) as executor:
                futures = (
                    executor.submit(open_one, index) for index in range(len(paths))
                )
                for future in as_completed(futures):
                    try:
                        future.result()
                    except BaseException as error:
                        failures.append(error)
        except BaseException as error:
            # Even executor shutdown can be interrupted before workers finish.
            failures.insert(0, error)

        if failures:
            # Atomically stop accepting ownership from workers before inspecting
            # the slots. Each success belongs either here or to deferred cleanup.
            with self._lock:
                abandoned = True
            self._close_setup_handles(opened, len(opened))
            raise failures[0]

        return opened

    def chdir(self, path):
        """Keep the session-local working directory identical across the pool."""
        self.ensure_ready()
        try:
            with ExitStack() as stack:
                for lock in self._client_locks:
                    stack.enter_context(lock)
                clients = self._clients
                if not clients:
                    raise ValueError("filesystem is closed")
                for client in clients:
                    client.chdir(path)
                self._cwd = path
        except BaseException:
            # Rebuild every session rather than leave a partially changed pool.
            self._cwd = "/"
            self.reconnect()
            raise

    def getcwd(self):
        self.ensure_ready()
        with self._client_locks[0]:
            return self._active_client(0).getcwd()

    def __getattr__(self, name):
        if name in self._FD_METHODS:

            def fd_call(token, *args, **kwargs):
                self.ensure_ready()
                # A single-session pool already knows which lock to take.
                # Resolve the token under that lock, including after reconnect.
                owner = 0 if len(self._client_locks) == 1 else self._resolve(token)[0]
                with self._client_locks[owner]:
                    client = self._active_client(owner)
                    session = client._session
                    _, native_fd, _ = self._resolve(token)
                    try:
                        if name == "close" and token in self._deferred_close:
                            result = self._close_deferred_many(
                                client, session, [native_fd]
                            )
                        else:
                            result = client._call_session(
                                session, name, native_fd, *args, **kwargs
                            )
                    except BaseException:
                        if name == "close":
                            self.defer_close_many([token])
                        raise
                    if name == "close":
                        self._discard_tokens([token])
                return result

            return fd_call

        if name in self._FD_MANY_METHODS:

            def fd_many_call(tokens, *args, **kwargs):
                self.ensure_ready()
                tokens = tuple(tokens)
                if not tokens:
                    owner = self._choose_owner()
                    native_fds = []
                elif len(self._client_locks) == 1:
                    owner = 0
                else:
                    resolved = self._resolve_many(tokens)
                    owner = resolved[0][0]
                    if any(item[0] != owner for item in resolved):
                        raise ValueError(
                            "descriptor vector spans multiple native sessions"
                        )
                with self._client_locks[owner]:
                    client = self._active_client(owner)
                    session = client._session
                    if tokens:
                        resolved = self._resolve_many(tokens)
                        native_fds = [native_fd for _, native_fd, _ in resolved]
                    try:
                        if (
                            name == "close_many"
                            and self._native_has_deferred_close
                            and any(token in self._deferred_close for token in tokens)
                        ):
                            kwargs = {**kwargs, "_deferred": True}
                        result = client._call_session(
                            session, name, native_fds, *args, **kwargs
                        )
                    except BaseException as error:
                        if name == "close_many":
                            self._discard_confirmed_closes(error, tokens)
                            self.defer_close_many(tokens)
                        raise
                    if name == "close_many":
                        self._discard_tokens(tokens)
                return result

            return fd_many_call

        def path_call(*args, **kwargs):
            self.ensure_ready()
            self._retry_deferred_closes()
            owner = self._choose_owner()
            with self._client_locks[owner]:
                client = self._active_client(owner)
                try:
                    return getattr(client, name)(*args, **kwargs)
                except OSError as error:
                    if (
                        not _can_reconnect(error)
                        or not self._auto_reconnect
                        or name not in _ResilientClient._IDEMPOTENT
                        or self._session_transition_active()
                    ):
                        raise
                    self._reconnect_client(owner)
                    return getattr(client, name)(*args, **kwargs)

        return path_call


class _RawVfsiFile(io.RawIOBase):
    """A binary file object backed by an open vnfs descriptor.

    Direct raw construction may defer read OPEN until first I/O. Public scalar
    ``fs.open()`` pins a descriptor at open time, while bulk path operations
    keep their vectorized no-OPEN paths. Write/append modes open eagerly so
    ``wb`` truncates and ``ab`` appends at open time, matching POSIX ``open()``.
    """

    def __init__(
        self,
        fs,
        path,
        mode="rb",
        fd=None,
        identity=None,
        *,
        regular=False,
        transfer_source=None,
    ):
        super().__init__()
        # Set these first so close()/__del__ are safe even if later
        # initialization (e.g. an unsupported mode) raises.
        self._closed = False
        self._fd = fd  # None until the first I/O (read modes) or __init__ (w/a)
        self._fd_generation = fs._client.generation if fd is not None else None
        self._identity = identity
        self._require_regular = regular
        self._reset_open_lock()
        fs._client._raw_files.add(self)
        self._identity_required = fd is not None
        self._last_attrs = None
        self._broken = False
        self._write_preflight_failed = False
        self.fs = fs
        self.path = fs._checked_strip_protocol(path)
        self.mode = mode
        self._base_mode = _normalize_mode(mode)
        self._pos = 0
        self._readable = self._base_mode in ("r", "r+", "w+", "a+", "x+")
        self._writable = self._base_mode in ("r+", "w", "w+", "a", "a+", "x", "x+")
        if fd is None and self._base_mode in ("w", "w+", "a", "a+", "x", "x+"):
            try:
                with self.fs._cache_mutation(
                    [self.path], namespace=True, follow_final=self._base_mode[0] != "x"
                ):
                    self._ensure_open(transfer_source=transfer_source)
            except BaseException as error:
                _close_reader_on_exit(self, type(error), error, error.__traceback__)
                raise

    # -- internals ---------------------------------------------------------

    def _native_mode(self):
        return {
            "r": "rb",
            "r+": "rb+",
            "w": "wb",
            "w+": "wb+",
            "a": "ab",
            "a+": "ab+",
            "x": "xb",
            "x+": "xb+",
        }[self._base_mode]

    @property
    def _uses_descriptor(self):
        # A pinned reader still needs its descriptor after a failed reopen.
        return self._fd is not None or self._identity_required

    _read_shutting_down = False

    def _reset_open_lock(self):
        self._open_lock = threading.RLock()
        self._opening = False
        self._closing = False

    def _ensure_open(self, *, transfer_source=None):
        # Adaptive cache workers share this raw file. Serialize setup only,
        # allowing positioned reads to overlap after descriptor selection.
        with self._open_lock:
            if self._opening:
                raise RuntimeError("reentrant descriptor open")
            try:
                self._opening = True
                return self._ensure_descriptor(transfer_source)
            finally:
                self._opening = False

    def _ensure_descriptor(self, transfer_source):
        if self.closed or self._closing or self._read_shutting_down:
            raise ValueError("I/O operation on closed file")
        if self._broken:
            raise _write_refusal(
                ConnectionError("write handle is unusable after a failed operation")
            )
        self.fs._client.ensure_ready()
        if self._fd is not None and not self.fs._client.descriptor_valid(self._fd):
            self._fd = None
            self._fd_generation = None
            if self._writable:
                self._broken = True
                raise _write_refusal(
                    ConnectionError(
                        "write handle is unusable after its native session reconnects"
                    )
                )
        if self._fd is None:
            if self._identity_required and self._identity is None:
                raise _stale_handle_error(self.path)
            try:
                reopening_local = self._identity_required and self.fs.backend == "dummy"
                require_regular = self._require_regular or reopening_local
                if reopening_local and not self.fs._nonblocking_download:
                    # Legacy native opens can wait on a replacement FIFO.
                    attrs = self.fs._client.stat(self.fs._native_path(self.path))
                    if (
                        attrs["type"] != "file"
                        or _handle_identity(attrs) != self._identity
                    ):
                        raise _stale_handle_error(self.path)
                fd = self.fs._open_descriptor(
                    self.path,
                    self._native_mode(),
                    regular=require_regular,
                    transfer_source=transfer_source,
                )
            except FileNotFoundError:
                if self._identity_required:
                    raise _stale_handle_error(self.path) from None
                raise
            attrs = None
            identity = None
            try:
                if self._readable or self._base_mode.startswith("a") or require_regular:
                    attrs = self.fs._client.fstat(fd)
                    if require_regular and attrs["type"] != "file":
                        if self._identity_required:
                            raise _stale_handle_error(self.path)
                        raise _oserror(errno.EINVAL, self.path)
                    if self._readable:
                        identity = _handle_identity(attrs)
                        if self._identity_required and (
                            identity is None or identity != self._identity
                        ):
                            raise _stale_handle_error(self.path)
                    if self._base_mode.startswith("a"):
                        self._pos = _require_size(attrs, self.path)
                    if (
                        self._require_regular
                        and self._base_mode == "w"
                        and (
                            self.fs._nonblocking_upload
                            or self.fs._mount_identity_domain is not None
                        )
                    ):
                        _check_transfer_destination(
                            transfer_source,
                            self.path,
                            self.fs._local_transfer_identity(_handle_identity(attrs)),
                        )
                        self.fs._client.ftruncate(fd, 0)
                # Retain cleanup ownership through publication, including
                # cancellation or a close from a reentrant callback.
                self._fd = fd
                self._fd_generation = self.fs._client.generation
                if attrs is not None:
                    self._last_attrs = attrs
                    if self._readable and not self._identity_required:
                        self._identity = identity
                        # An open reader is pinned even if the backend cannot
                        # supply enough identity to reopen it after retirement.
                        self._identity_required = True
                if self.closed or self._read_shutting_down:
                    raise ValueError("I/O operation on closed file")
            except BaseException:
                if self._fd == fd:
                    self._fd = None
                    self._fd_generation = None
                try:
                    self.fs._client._close_live_token(fd)
                except BaseException:
                    self.fs._client.defer_close_many([fd])
                raise
        return self._fd

    def _pread_at(self, offset, length):
        """Retry an absolute-offset read once on a fresh session."""
        fd = self._ensure_open()
        try:
            return self.fs._client.pread(fd, length, offset)
        except OSError as error:
            return self._recover_pread(fd, offset, length, error)

    def _recover_pread(self, fd, offset, length, error):
        stale = not self.fs._client.descriptor_valid(fd)
        if not _is_transport_error(error) and (error.errno != errno.EBADF or not stale):
            raise error
        if self._writable:
            # Reopening an update handle can repeat create/truncate or
            # switch its identity. Retain the descriptor only for cleanup.
            self._broken = True
            raise error
        if (
            not self.fs.auto_reconnect
            or (_is_transport_error(error) and not _can_reconnect(error))
            or (not stale and self.fs._client._session_transition_active())
        ):
            raise error
        prefix = getattr(error, "read_prefix", b"")
        if (
            type(prefix) is not bytes
            or len(prefix) > length
            or getattr(error, "read_offset", offset) != offset
        ):
            prefix = b""
        if getattr(error, "read_eof", False) or (prefix and len(prefix) == length):
            raise error
        try:
            if not stale:
                self.fs._client.reconnect_descriptor(fd)
            # Invalidate only under the setup lock. A concurrent worker
            # may already have installed a replacement for this token.
            fd = self._ensure_open()
        except (OSError, NotImplementedError, ValueError) as recovery:
            if prefix and recovery is not error:
                raise error from recovery
            raise
        try:
            suffix = self.fs._client.pread(
                fd, length - len(prefix), offset + len(prefix)
            )
        except (OSError, NotImplementedError, ValueError) as retry:
            if prefix and retry is not error:
                if getattr(retry, "failure_state", None) == "not_attempted":
                    raise error from retry
                _prepend_read_prefix(retry, prefix, offset)
            raise
        return prefix + suffix if prefix else suffix

    def _pread(self, length):
        return self._pread_at(self._pos, length)

    def _size(self):
        # Uncached/update handles must observe growth and truncation, including
        # changes through another descriptor. Cached readers keep their own size.
        if not self.closed and self._uses_descriptor:
            fd = self._ensure_open()
            try:
                attrs = self.fs._client.fstat(fd)
            except _RetiredDescriptorError:
                if self._writable or not self.fs.auto_reconnect:
                    raise
                attrs = self.fs._client.fstat(self._ensure_open())
            return _require_size(attrs, self.path)
        return _require_size(self.fs.info(self.path), self.path)

    # -- io.RawIOBase ------------------------------------------------------

    _MAX_READ = 1 << 20  # NFS servers cap READ well below 5 MiB
    _input_floor = 0

    @property
    def _read_limit(self):
        return max(self.fs.read_all_max_total_bytes, self._input_floor)

    def _check_file_read(self, size):
        limit = self._read_limit
        if size > limit:
            raise _allocation_error(self.path, size, limit)

    @property
    def closed(self):
        return self._closed

    def readable(self):
        return self._readable

    def writable(self):
        return self._writable

    def seekable(self):
        return True

    def readinto(self, b):
        if self.closed:
            raise ValueError("I/O operation on closed file")
        if not self._readable:
            raise io.UnsupportedOperation("not readable")
        view = _writable_byte_view(b)
        if len(view) == 0:
            return 0
        length = min(len(view), self._MAX_READ)
        self._check_file_read(length)
        data = self._pread(length)
        n = len(data)
        if n:
            view[:n] = data
            self._pos += n
        return n

    def read(self, size=-1):
        if self.closed:
            raise ValueError("I/O operation on closed file")
        if not self._readable:
            raise io.UnsupportedOperation("not readable")
        if size is not None:
            size = operator.index(size)
        if size is None or size < 0:
            if not self._uses_descriptor and self._pos == 0:
                # Whole-file read: one batched read, no size stat, no OPEN.
                data, errors = self.fs._client.read_all_many(
                    [self.fs._native_path(self.path)],
                    self._read_limit,
                )
                if errors:
                    raise _oserror(errors[0], self.path)
                buf = data[0] or b""
                self._pos = len(buf)
                return buf
            # One size fetch + one read loop instead of readall()'s
            # doubling-chunk preads.
            size = max(0, self._size() - self._pos)
            if size == 0:
                return b""
        self._check_file_read(size)
        chunks = []
        remaining = size
        position = self._pos
        try:
            while remaining > 0:
                chunk = self._pread_at(position, min(remaining, self._MAX_READ))
                if not chunk:
                    break
                chunks.append(chunk)
                position += len(chunk)
                remaining -= len(chunk)
        except (OSError, NotImplementedError, ValueError) as error:
            if chunks:
                _prepend_read_prefix(error, b"".join(chunks), self._pos)
            raise
        # An exception from a later chunk leaves the cursor at the start of
        # the call, since no bytes were returned to the application.
        data = b"".join(chunks)
        self._pos = position
        return data

    def write(self, data):
        self._write_preflight_failed = False
        if self.closed:
            raise ValueError("I/O operation on closed file")
        if not self._writable:
            raise io.UnsupportedOperation("not writable")
        if not isinstance(data, (bytes, bytearray)):
            if isinstance(data, str):
                raise TypeError("a bytes-like object is required, not 'str'")
            # PyO3's byte-vector conversion otherwise consumes typed views
            # as a sequence of integers, one integer per element.
            data = bytes(memoryview(data))
        fd = self._ensure_open()
        attempted = False
        written = None
        try:
            with self.fs._cache_mutation([self.path], descriptors=[fd]):
                attempted = True
                if self._base_mode.startswith("a"):
                    # O_APPEND: the backend appends regardless of the requested offset.
                    written, new_pos = self.fs._client.write_positioned(fd, data)
                else:
                    written = self.fs._client.pwrite(fd, data, self._pos)
                    new_pos = self._pos + written
                self._pos = new_pos
        except BaseException as error:
            self._write_preflight_failed = not attempted
            if written:
                # The backend acknowledged the write before cache eviction failed.
                error.bytes_written = written
                self._broken = True
            elif attempted and written is None and not isinstance(error, Exception):
                # Cancellation can arrive after native dispatch and before
                # Python receives the outcome. Retain the token for CLOSE.
                error.failure_state = "unknown"
                self._broken = True
            elif (
                attempted
                and written is None
                and isinstance(error, (OSError, NotImplementedError))
                and (
                    _is_uncertain_mutation(error) or getattr(error, "bytes_written", 0)
                )
            ):
                self._broken = True
                try:
                    if (
                        self.fs.auto_reconnect
                        and _can_reconnect(error)
                        and self.fs._client.descriptor_valid(fd)
                    ):
                        self.fs._client.reconnect_descriptor(fd)
                except BaseException:
                    # Preserve the mutation error; reconnect is cleanup.
                    pass
                finally:
                    # Retain live tokens for CLOSE. A broken writer cannot replay.
                    if not self.fs._client.descriptor_valid(fd):
                        self._fd = None
                        self._fd_generation = None
            raise
        return written

    def seek(self, offset, whence=0):
        if self.closed:
            raise ValueError("I/O operation on closed file")
        offset = operator.index(offset)
        whence = operator.index(whence)
        if whence == 0:
            new = offset
        elif whence == 1:
            new = self._pos + offset
        elif whence == 2:
            new = self._size() + offset
        else:
            raise ValueError(f"invalid whence: {whence}")
        if new < 0:
            raise OSError(errno.EINVAL, "Invalid argument")
        self._pos = new
        return new

    def tell(self):
        return self._pos

    def truncate(self, size=None):
        if self.closed:
            raise ValueError("I/O operation on closed file")
        if not self._writable:
            raise io.UnsupportedOperation("not writable")
        size = self._pos if size is None else operator.index(size)
        if size < 0:
            raise OSError(errno.EINVAL, "Invalid argument")
        fd = self._ensure_open()
        attempted = confirmed = False
        try:
            with self.fs._cache_mutation([self.path], descriptors=[fd]):
                attempted = True
                self.fs._client.ftruncate(fd, size)
                confirmed = True
        except BaseException as error:
            if confirmed:
                # Postflight cleanup does not undo an acknowledged truncate.
                error.truncated_size = size
                self._broken = True
            elif attempted:
                if not isinstance(error, Exception):
                    error.failure_state = "unknown"
                    self._broken = True
                elif _is_uncertain_mutation(error):
                    # The server may have already applied the size change.
                    self._broken = True
            raise
        return size

    def flush(self):
        # NFS writes are FILE_SYNC (stable); nothing to flush.
        return None

    def close(self):
        if self._closed:
            return
        # A cache worker must never replace a retired token between CLOSE
        # and clearing ownership. Keep failed CLOSE retryable.
        with self._open_lock:
            if self._closed or self._closing:
                return
            try:
                self._closing = True
                if self._fd is not None:
                    self.fs._client._close_live_token(self._fd)
                self._fd = None
                self._fd_generation = None
                self._closed = True
                super().close()
            finally:
                self._closing = False

    @property
    def size(self):
        return self._size()


def _serialize_group_writer(method):
    """Keep staging and drain offsets atomic with respect to group finish."""

    @wraps(method)
    def synchronized(self, *args, **kwargs):
        group = self._buffer_group
        if group is None or not self._buffered_write:
            return method(self, *args, **kwargs)
        with group._lock:
            if group._draining:
                raise ValueError("reentrant I/O during grouped flush")
            return method(self, *args, **kwargs)

    return synchronized


class VfsiFile(AbstractBufferedFile):
    """fsspec-compatible buffered facade over a native VFSI descriptor.

    Standard read modes use fsspec's cache implementations. Writes remain
    write-through unless explicitly opted into buffering, while update modes
    containing ``+`` always retain the raw descriptor semantics.
    """

    DEFAULT_BLOCK_SIZE = 1 << 20

    def __init__(
        self,
        fs,
        path,
        mode="rb",
        fd=None,
        block_size=None,
        cache_type="readahead",
        cache_options=None,
        write_buffering=False,
        size=None,
        defer_cache=False,
        identity=None,
        *,
        input_floor=0,
        regular=False,
        transfer_source=None,
    ):
        # Validate options before a creating/truncating native OPEN.
        self._closed = True
        self._buffer_group = None
        self._base_mode = _normalize_mode(mode)
        self._cache_options = dict(cache_options or {})
        if self._base_mode == "r" and caches.get(cache_type) is KnownPartsOfAFile:
            data = self._cache_options.get("data")
            if isinstance(data, MutableMapping):
                # fsspec consumes this map while consolidating ranges. Each
                # grouped file needs its own copy of the validated data.
                self._cache_options["data"] = dict(data)
        self._raw = _RawVfsiFile(
            fs,
            path,
            mode,
            fd=fd,
            identity=identity,
            regular=regular,
            transfer_source=transfer_source,
        )
        self._raw._input_floor = input_floor
        try:
            if fd is not None and self._base_mode in ("a", "a+") and size is not None:
                self._raw._pos = size
            self._buffered_read = self._base_mode == "r" and cache_type not in (
                None,
                "none",
            )
            self._buffered_write = self._base_mode in ("w", "a", "x") and bool(
                write_buffering
            )
            self._using_buffer = self._buffered_read or self._buffered_write
            self._buffer_group = None
            self._write_spool = None
            self._write_pid = os.getpid() if self._buffered_write else None
            self._spool_read_offset = 0
            self._write_failed = False
            self._write_failure_errno = None
            self._buffer_size = size
            self._requested_read_end = None
            self.cache_type = cache_type
            self._background_cache_pid = (
                os.getpid()
                if self._buffered_read and cache_type == "background"
                else None
            )
            self._background_quiesced = False
            self._native_window = None
            if self._buffered_read and getattr(fs, "cache_engine", None) == "native":
                entry = _NATIVE_WINDOWS.get(cache_type)
                if entry is not None:
                    factory, options, native = entry
                    if (
                        caches.get(cache_type) is factory
                        and self._cache_options.keys() <= options
                    ):
                        self._native_window = native
                        if native is _NativeAdaptive:
                            self._background_cache_pid = os.getpid()
            self._deferred_cache_type = (
                cache_type
                if self._buffered_read
                and (
                    defer_cache
                    or self._native_window
                    or cache_type in ("mmap", "background")
                )
                else None
            )
            effective_block_size = block_size or self.DEFAULT_BLOCK_SIZE
            if self._buffered_read and cache_type in (
                "blockcache",
                "background",
                "first",
            ):
                effective_block_size = min(
                    effective_block_size, max(1, self._raw._read_limit)
                )

            if self._using_buffer:
                super().__init__(
                    fs,
                    self._raw.path,
                    mode=self._raw._native_mode(),
                    block_size=effective_block_size,
                    cache_type=(
                        "none" if self._deferred_cache_type is not None else cache_type
                    ),
                    cache_options=(
                        {}
                        if self._deferred_cache_type is not None
                        else self._cache_options
                    ),
                    size=size,
                    identity=identity,
                )
                if not defer_cache:
                    self._initialize_read_cache()
                if self._buffered_write and self._base_mode == "a":
                    append_size = self._raw.tell() if size is None else size
                    self._raw._pos = append_size
                    self._buffer_size = append_size
                    self.loc = append_size
            else:
                io.IOBase.__init__(self)
                self.fs = fs
                self.path = self._raw.path
                self.mode = mode
                self.blocksize = effective_block_size
                self.loc = self._raw.tell()
                self._closed = False
        except BaseException as error:
            # The facade may not yet have the fields required by flush/close.
            # Its raw owner is independently closeable throughout setup.
            self._closed = True
            _close_reader_on_exit(self._raw, type(error), error, error.__traceback__)
            raise

    @property
    def _fd(self):
        return self._raw._fd

    @_fd.setter
    def _fd(self, value):
        self._raw._fd = value

    @property
    def _fd_generation(self):
        return self._raw._fd_generation

    @_fd_generation.setter
    def _fd_generation(self, value):
        self._raw._fd_generation = value

    @property
    def size(self):
        if self._has_read_cache() and self._buffer_size is not None:
            return self._buffer_size
        return self._raw.size

    @size.setter
    def size(self, value):
        self._buffer_size = value

    def _initialize_read_cache(self):
        if self._deferred_cache_type is not None:
            cache_type = self._deferred_cache_type
            self._deferred_cache_type = None
            if self._native_window:
                self.cache = self._native_window(self)
                if (
                    isinstance(self.cache, _NativeRegionsCache)
                    and self._buffer_group is None
                ):
                    self.cache.initialize()
                return
            if cache_type == "mmap":
                factory = _Nfs4MMapCache
            elif cache_type == "background":
                factory = _Nfs4BackgroundCache
            else:
                factory = caches[cache_type]
            self.cache = factory(
                self.blocksize,
                self._fetch_range,
                self.size,
                **self._cache_options,
            )
            if cache_type == "background" and self.fs._memory_cache is not None:
                self.cache._fetch_block_cached = _NativeBackgroundBlocks(
                    self.cache, self.fs._memory_cache
                )

    def _attach_group(self, group, index):
        self._group_index = index
        self._buffer_group = group
        self._initialize_read_cache()
        if self._buffered_write:
            threshold = max(
                1,
                min(
                    self.blocksize,
                    self.fs.max_batch_bytes // max(1, len(group.files)),
                ),
            )
            self._write_spool = _WriteSpool(threshold)
            self._group_write_limit = threshold

    def _has_read_cache(self):
        return self._buffered_read or (
            self._base_mode == "r" and getattr(self, "cache", None) is not None
        )

    def _cache_is_pristine(self):
        if not self._buffered_read or self.cache_type in ("all", "parts"):
            return False
        cache = getattr(self, "cache", None)
        return cache is not None and not any(
            getattr(cache, field, 0)
            for field in ("hit_count", "miss_count", "total_requested_bytes")
        )

    def _fetch_range(self, start, end):
        # fsspec requests full final blocks. Do not probe past the size
        # pinned by this handle once the final partial block is complete.
        if self._requested_read_end is not None:
            end = min(end, self.size)
            if start >= end:
                return b""
        if self._requested_read_end is not None and _allows_partial_fetch(
            self.cache, start, end, self._requested_read_end
        ):
            # These caches retain only the bytes they actually receive, so
            # they can skip speculation beyond the active allocation cap.
            end = min(end, start + self._raw._read_limit)
        if self._background_cache_pid is not None and _BACKGROUND_PREFETCH.get():
            # The worker borrows an existing token. Only demand reads can
            # recover a token, so the worker cannot race grouped reopen.
            if self._raw._read_shutting_down:
                raise OSError(errno.EBADF, "background reader is closing", self.path)
            length = max(0, min(end, self.size) - start)
            if not length:
                return b""
            self._raw._check_file_read(length)
            data = self.fs._client.pread(self._raw._fd, length, start)
            if len(data) != length:
                raise OSError(errno.EIO, "short background read", self.path)
            return data
        try:
            return self._fill_range(start, end)
        except (OSError, NotImplementedError) as error:
            cache = getattr(self, "cache", None)
            if (
                self._requested_read_end is not None
                and type(cache) in (FirstChunkCache, BytesCache, ReadAheadCache)
                and getattr(error, "read_offset", start) == start
            ):
                # Stock fsspec windows can fetch a header before the demand
                # or only its missing suffix. Report the logical read instead.
                base = 0 if type(cache) is FirstChunkCache else cache.start
                prefix = b""
                if start > self.loc:
                    if base is None or base > self.loc or cache.cache is None:
                        raise
                    prefix = cache.cache[self.loc - base : start - base]
                    if len(prefix) != start - self.loc:
                        raise
                partial = _clip_read_prefix(
                    error, max(0, self.loc - start), self._requested_read_end - start
                )
                _prepend_read_prefix(error, prefix, self.loc, partial)
            raise

    def _fill_range(self, start, end):
        data = self._read_cache_range(start, end)
        # A short fill after truncation would shift subsequent blocks into
        # the gap. Adaptive prefetch also advances by the requested length.
        cache = getattr(self, "cache", None)
        required_end = start
        if type(cache) is caches["first"] and start == 0:
            # Only the header is reused at a fixed boundary.
            required_end = min(end, cache.blocksize)
        elif (
            isinstance(cache, (BlockCache, _NativeBlockCache, _Nfs4BackgroundCache))
            or self.cache_type == "adaptive"
            or (
                type(cache) is BytesCache
                and self._requested_read_end is not None
                and not _allows_partial_fetch(
                    cache, start, end, self._requested_read_end
                )
            )
        ):
            required_end = min(end, self.size)
        if len(data) < required_end - start:
            error = OSError(errno.EIO, "short read while filling cache", self.path)
            error.read_eof = True
            _prepend_read_prefix(error, data, start)
            raise error
        return data

    def _read_cache_range(self, start, end):
        self._raw._check_file_read(max(0, end - start))
        # Adaptive prefetch runs on fsspec workers. Group shutdown joins
        # those workers under the group lock, so they must use scalar I/O.
        if (
            self.cache_type != "adaptive"
            and self._buffer_group is not None
            and self.fs.vectorized_buffering
        ):
            return self._buffer_group.fetch(self, start, end)
        data = self._raw._pread_at(start, max(0, end - start))
        if not data or len(data) >= end - start:
            return data
        # A positive short native read is not EOF. Fixed-block caches must
        # receive the complete range before marking its blocks as populated.
        result = bytearray(data)
        while len(result) < end - start:
            try:
                chunk = self._raw._pread_at(
                    start + len(result), end - start - len(result)
                )
            except (OSError, NotImplementedError, ValueError) as error:
                _prepend_read_prefix(error, result, start)
                raise
            if not chunk:
                break
            result.extend(chunk)
        return bytes(result)

    def _fetch_ranges(self, ranges):
        """Fill sparse cache ranges through this file's pinned descriptor."""
        lengths = [end - start for start, end in ranges]
        self._raw._check_file_read(sum(lengths))
        client = self.fs._client
        vector = getattr(client, "_native_has_vector_outcomes", False)
        for batch in _bounded_batches(
            lengths, self.fs.batch_size, self.fs.max_batch_bytes
        ):
            fd = self._raw._ensure_open()
            fds = [fd] * len(batch)
            offsets = [ranges[index][0] for index in batch]
            counts = [lengths[index] for index in batch]
            try:
                if vector:
                    outcomes = client.preadv(fds, offsets, counts)
                else:
                    data, errors = client.pread_many(fds, offsets, counts)
                    outcomes = [
                        (
                            _oserror(errors[position], self.path)
                            if position in errors
                            else value
                        )
                        for position, value in enumerate(data)
                    ]
            except OSError as error:
                if not self.fs.auto_reconnect or (
                    not isinstance(error, _RetiredDescriptorError)
                    and not _can_reconnect(error)
                ):
                    raise
                for index in batch:
                    yield self._fetch_range(*ranges[index])
                continue
            if len(outcomes) != len(batch):
                raise OSError(errno.EIO, "invalid sparse read outcome count", self.path)
            for index, outcome in zip(batch, outcomes):
                start, end = ranges[index]
                if isinstance(outcome, BaseException):
                    outcome = _oserror(outcome, self.path)
                    if vector and isinstance(outcome, OSError):
                        outcome = self._raw._recover_pread(
                            fd, start, lengths[index], outcome
                        )
                    elif (
                        not vector
                        and self.fs.auto_reconnect
                        and _can_reconnect(outcome)
                    ):
                        yield self._fetch_range(start, end)
                        continue
                    else:
                        raise outcome
                value = outcome or b""
                if value and len(value) < lengths[index]:
                    try:
                        value += self._fetch_range(start + len(value), end)
                    except (OSError, NotImplementedError, ValueError) as error:
                        _prepend_read_prefix(error, value, start)
                        raise
                yield value

    def _initiate_upload(self):
        # Creation/truncation and append positioning happen when the raw
        # descriptor is opened, preserving POSIX open-time errors.
        return None

    def _raise_write_failure(self):
        message = "buffered writer is unusable after a failed flush"
        if self._write_failure_errno is not None:
            raise _write_refusal(OSError(self._write_failure_errno, message, self.path))
        raise _write_refusal(ConnectionError(message))

    def _reconcile_append_position(self, previous, written, position):
        # loc also counts bytes still buffered/spooled. Adjust only the gap
        # between the predicted append end and the backend's actual end.
        self.loc += position - (previous + written)
        self._raw._pos = position

    def _mark_write_failure(self, error):
        self._write_failed = True
        if isinstance(error, OSError) and not _is_transport_error(error):
            self._write_failure_errno = error.errno
        self._raw._broken = True

    def _fail_staging(self, error):
        self._mark_write_failure(error)
        # These bytes are unusable after a partial local write. Release them,
        # retaining any spool whose close fails for group cleanup to retry.
        self.buffer = io.BytesIO()
        if self._write_spool is not None:
            try:
                self._write_spool.close()
            except BaseException as cleanup:
                raise error from cleanup
            self._write_spool = None

    def _upload_chunk(self, final=False, *, retry_preflight=False):
        data = self.buffer.getvalue()
        offset = 0
        try:
            while offset < len(data):
                self._raw._write_preflight_failed = False
                previous = self._raw.tell()
                written = self._raw.write(data[offset:])
                if written <= 0:
                    raise OSError(errno.EIO, "short buffered write", self.path)
                if self._base_mode == "a":
                    self._reconcile_append_position(previous, written, self._raw.tell())
                offset += written
        except BaseException as error:
            if not (
                (retry_preflight or final)
                and offset == 0
                and self._raw._write_preflight_failed
            ):
                if offset:
                    prefix = getattr(error, "bytes_written", 0)
                    if type(prefix) is not int or not 0 < prefix <= len(data) - offset:
                        prefix = 0
                    error.bytes_written = offset + prefix
                    if getattr(error, "failure_state", None) == "not_attempted":
                        error.failure_state = "failed"
                self._mark_write_failure(error)
            raise
        return True

    def _check_write_process(self):
        if self._write_pid != os.getpid():
            raise _write_refusal(
                ConnectionError("buffered writer is unusable after fork")
            )

    def _stage_buffer(self):
        self._check_write_process()
        if self.buffer.tell() == 0:
            return
        if self._write_spool is None:
            raise RuntimeError("grouped writer has no staging spool")
        group = self._buffer_group
        draining = group._draining
        group._draining = True
        try:
            self._write_spool.seek(0, io.SEEK_END)
            _write_fully(self._write_spool, self.buffer.getvalue())
            self.buffer = io.BytesIO()
            group.enforce_memory_limit()
        except BaseException as error:
            self._fail_staging(error)
            raise
        finally:
            group._draining = draining

    def read(self, size=-1):
        if self.closed or self._raw._read_shutting_down:
            raise ValueError("I/O operation on closed file")
        if not self._has_read_cache():
            return self._raw.read(size)
        if (
            self._background_cache_pid is not None
            and self._background_cache_pid != os.getpid()
        ):
            # Inherited futures and executor locks belong to the parent.
            self._deferred_cache_type = self.cache_type
            self._initialize_read_cache()
            self._background_cache_pid = os.getpid()
        if size is not None:
            size = operator.index(size)
        if (
            self._buffered_read
            and self.cache_type != "blockcache"
            and (size is None or size < 0)
            and self.loc == 0
            and self._cache_is_pristine()
        ):
            if (
                self.cache_type != "adaptive"
                and self._buffer_group is not None
                and self.fs.vectorized_buffering
            ):
                data = self._buffer_group.read_all(self)
            elif self._raw._uses_descriptor:
                # A scalar open pins a native descriptor. A path-based
                # read_all_many could switch to a replacement inode after a
                # rename, even on a handle that was already read once.
                self._raw.seek(0)
                data = self._raw.read(self.size)
            else:
                data, errors = self.fs._client.read_all_many(
                    [self.fs._native_path(self.path)],
                    self._raw._read_limit,
                )
                if errors:
                    raise _oserror(errors[0], self.path)
                data = data[0] or b""
            self.loc = len(data)
            return data
        requested_end = (
            self.size if size is None or size < 0 else min(self.loc + size, self.size)
        )
        self._raw._check_file_read(max(0, requested_end - self.loc))
        if requested_end <= self.loc:
            return b""
        self._requested_read_end = requested_end
        try:
            if type(self.cache) is BlockCache and hasattr(
                self.cache, "_fetch_block_cached"
            ):
                data = _read_blocks(self.cache, self.loc, requested_end)
                self.loc += len(data)
                return data
            if isinstance(self.cache, _NativeReadAhead) or (
                isinstance(self.cache, _Nfs4BackgroundCache)
                and self.fs._memory_cache is not None
            ):
                data = self.cache._fetch(self.loc, requested_end)
                self.loc += len(data)
                return data
            read_limit = self._raw._read_limit
            if isinstance(self.cache, _Nfs4MMapCache):
                data = self.cache._fetch(
                    self.loc,
                    requested_end,
                    max_bytes=read_limit,
                    planner=self.fs._memory_cache,
                )
                self.loc += len(data)
                return data
            cold_header = (
                type(self.cache) is caches["first"]
                and self.cache.cache is None
                and self.loc < self.cache.blocksize
                and requested_end > read_limit
            )
            disconnected_window = (
                type(self.cache) is caches["bytes"]
                and self.cache.start is not None
                and (
                    self.loc < self.cache.start - read_limit
                    or requested_end > self.cache.end + read_limit
                )
            )
            if cold_header or disconnected_window:
                # These cache fills would have to read a prefix or bridge a
                # gap outside the caller's requested range.
                data = self._fetch_range(self.loc, requested_end)
                self.loc += len(data)
                return data
            if size is not None and size >= 0:
                # fsspec before 2025 did not clamp oversized reads before
                # BlockCache calculated its inclusive end block. Clamp here
                # so it cannot request a block beyond the cache's nblocks.
                size = min(size, max(0, self.size - self.loc))
            return super().read(size)
        finally:
            self._requested_read_end = None

    def readuntil(self, char=b"\n", blocks=None):
        """Read through a delimiter without exceeding the returned-data budget."""
        return self._read_until(char, blocks, -1)

    def _read_until(self, char, blocks, size):
        if size == 0:
            return self.read(0)
        if not isinstance(char, bytes):
            char = bytes(memoryview(char))
        if not char:
            raise ValueError("delimiter must not be empty")
        block_size = self.blocksize if blocks is None else operator.index(blocks)
        if block_size <= 0:
            raise ValueError("blocks must be positive")
        limit = self.fs.read_all_max_total_bytes
        if limit == 0:
            self.read(0)  # Validate closed/readable state without consuming data.
            # Cached readers retain their per-open EOF. Uncached readers need
            # a one-byte positional probe, not an unconditional read(0) EOF.
            remaining = (
                self.tell() < self.size
                if self._has_read_cache()
                else bool(self._raw._pread_at(self.tell(), 1))
            )
            self.fs._check_read_allocation(int(remaining), self.path)
            return b""
        data = bytearray()
        start = self.tell()
        try:
            while True:
                previous = len(data)
                requested = min(block_size, limit - previous + 1, limit)
                if size >= 0:
                    requested = min(requested, size - previous)
                part = self.read(requested)
                if not part:
                    return bytes(data)
                data.extend(part)
                found = data.find(char, max(0, previous - len(char) + 1))
                if found >= 0:
                    end = found + len(char)
                    self.fs._check_read_allocation(end, self.path)
                    self.seek(start + end)
                    return bytes(memoryview(data)[:end])
                self.fs._check_read_allocation(len(data), self.path)
                if size >= 0 and len(data) == size:
                    return bytes(data)
        except BaseException:
            # No bytes have been delivered to the caller, even if earlier
            # blocks were consumed before the failing read.
            if not self.closed and self.tell() != start:
                self.seek(start)
            raise

    def readline(self, size=-1):
        size = -1 if size is None else operator.index(size)
        return self._read_until(b"\n", None, size)

    def readlines(self, hint=-1):
        hint = -1 if hint is None else operator.index(hint)
        start = self.tell()
        try:
            if hint <= 0:
                return _binary_lines(self.read())

            limit = self.fs.read_all_max_total_bytes
            if limit == 0:
                self.readline(1)  # Check for data even when no bytes may be returned.
                return []
            data = bytearray()
            chunk_size = min(self.blocksize, hint + 1)
            while True:
                previous = len(data)
                # Read one extra byte at the budget boundary to recognize EOF.
                requested = min(chunk_size, limit - previous + 1, limit)
                part = self.read(requested)
                if not part:
                    break
                data.extend(part)
                # IOBase stops after the first complete line beyond the hint.
                end = data.find(b"\n", max(hint, previous)) + 1
                if end:
                    self.fs._check_read_allocation(end, self.path)
                    if end < len(data):
                        self.seek(start + end)
                        del data[end:]
                    break
                self.fs._check_read_allocation(len(data), self.path)
                chunk_size = min(self.blocksize, chunk_size * 2)
            return _binary_lines(bytes(data))
        except BaseException:
            # No bytes have been delivered to the caller, even if earlier
            # blocks were consumed before the failing read.
            if not self.closed and self.tell() != start:
                self.seek(start)
            raise

    def readinto(self, b):
        if self.closed:
            raise ValueError("I/O operation on closed file")
        if not self._has_read_cache():
            return self._raw.readinto(b)
        return super().readinto(_writable_byte_view(b))

    def writelines(self, lines, /):
        _write_lines(self, lines)

    @_serialize_group_writer
    def write(self, data):
        if self.closed:
            raise ValueError("I/O operation on closed file")
        if not self._using_buffer:
            return self._raw.write(data)
        if not self._buffered_write:
            return super().write(data)
        self._check_write_process()
        if isinstance(data, str):
            raise TypeError("a bytes-like object is required, not 'str'")
        if self._write_failed:
            self._raise_write_failure()
        if self.forced:
            raise ValueError("This file has been force-flushed, can only close")
        if self._buffer_group is None:
            written = self.buffer.write(data)
            self.loc += written
            complete = self.buffer.tell() // self.blocksize * self.blocksize
            if complete:
                payload = self.buffer.getvalue()
                self.buffer = io.BytesIO(payload[:complete])
                if self.offset is None:
                    self.offset = 0
                    self._initiate_upload()
                if self._upload_chunk(final=False) is not False:
                    self.offset += complete
                    self.buffer = io.BytesIO(payload[complete:])
                    self.buffer.seek(0, io.SEEK_END)
            return written
        view = memoryview(data).cast("B")
        written = 0
        while written < len(view):
            room = self._group_write_limit - self.buffer.tell()
            if room <= 0:
                self._stage_buffer()
                room = self._group_write_limit
            chunk = min(room, len(view) - written)
            self.buffer.write(view[written : written + chunk])
            written += chunk
            if self.buffer.tell() >= self._group_write_limit:
                self._stage_buffer()
        self.loc += written
        return written

    def seek(self, offset, whence=0):
        if self.closed:
            raise ValueError("I/O operation on closed file")
        if not self._has_read_cache() and not self._buffered_write:
            return self._raw.seek(offset, whence)
        requested = operator.index(offset)
        whence = operator.index(whence)
        if whence == 0:
            position = requested
        elif whence == 1:
            position = self.tell() + requested
        elif whence == 2:
            position = self.size + requested
        else:
            position = 0
        if whence in (0, 1, 2) and position < 0:
            raise OSError(errno.EINVAL, "Invalid argument")
        return super().seek(requested, whence)

    def tell(self):
        if self.closed:
            raise ValueError("I/O operation on closed file")
        if not self._has_read_cache() and not self._buffered_write:
            return self._raw.tell()
        return super().tell()

    def truncate(self, size=None):
        if self.closed:
            raise ValueError("I/O operation on closed file")
        if not self._using_buffer:
            return self._raw.truncate(size)
        if self._buffered_write:
            if self.forced:
                raise ValueError("This file has been force-flushed, can only close")
            self.flush()
            if size is None:
                size = self.tell()
            try:
                return self._raw.truncate(size)
            except BaseException as error:
                if self._raw._broken:
                    self._mark_write_failure(error)
                raise
        raise io.UnsupportedOperation("not writable")

    @_serialize_group_writer
    def flush(self, force=False):
        if self.closed:
            raise ValueError("I/O operation on closed file")
        if not self._using_buffer:
            return self._raw.flush()
        if self._buffered_read:
            return None
        self._check_write_process()
        if self._write_failed:
            self._raise_write_failure()
        if self._buffer_group is None:
            if force:
                was_forced = self.forced
                try:
                    return super().flush(force=True)
                except BaseException:
                    if (
                        not was_forced
                        and not self._write_failed
                        and self._raw._write_preflight_failed
                    ):
                        self.forced = False
                    raise
            if self.buffer.tell() == 0:
                return None
            if self.offset is None:
                self.offset = 0
                self._initiate_upload()
            buffered = self.buffer.seek(0, io.SEEK_END)
            if self._upload_chunk(retry_preflight=True) is not False:
                self.offset += buffered
                self.buffer = io.BytesIO()
            return None
        if force:
            if self.forced:
                return None
            self.forced = True
        try:
            self._stage_buffer()
            if not self._buffer_group._finalizing_wrappers:
                self._buffer_group.flush_files([self])
        except BaseException:
            if force and not self._write_failed:
                self.forced = False
            raise
        return None

    def readable(self):
        if self.closed:
            return False
        if not self._has_read_cache() and not self._buffered_write:
            return self._raw.readable()
        return super().readable()

    def writable(self):
        if self.closed:
            return False
        if not self._using_buffer:
            return self._raw.writable()
        return super().writable()

    def seekable(self):
        if self.closed:
            return False
        if not self._has_read_cache() and not self._buffered_write:
            return self._raw.seekable()
        return super().seekable()

    @_serialize_group_writer
    def close(self):
        group = self._buffer_group
        if group is not None and group._finalizing_wrappers:
            # Encoders can close their sink while still producing final bytes.
            # Keep native handles live until the group has drained all spools.
            if self._buffered_write and not self.closed and not self._write_failed:
                self._stage_buffer()
            return
        if self.closed:
            if self._has_read_cache():
                self._close_read_cache()
            if group is not None and not group._group_closed:
                group.request_close(self)
            return
        self._quiesce_background_cache()
        if self._write_failed and self._buffer_group is None:
            # A failed upload may have committed a prefix. Release any remaining
            # descriptor without flushing or replaying its buffered bytes.
            # If CLOSE fails, retain ownership so cleanup is still retryable.
            self._raw.close()
            if not self._raw.closed:
                return
            self._closed = True
            self._raise_write_failure()
        group = self._buffer_group
        if group is not None:
            if self._buffered_write:
                try:
                    self.flush(force=True)
                except BaseException as error:
                    # A failed writer must still join cohort cleanup, without
                    # replaying its data or closing healthy siblings early.
                    try:
                        group.request_close(self)
                    except BaseException as cleanup:
                        raise error from cleanup
                    self._closed = True
                    raise
            group.request_close(self)
            self._closed = True
            if self._has_read_cache():
                self._close_read_cache()
            return
        if self._buffered_write and not self.forced:
            try:
                self.flush(force=True)
            except BaseException as error:
                # A final upload may commit a prefix before failing. Close the
                # native handle without replaying data, and preserve the write
                # error if cleanup also fails.
                _close_reader_on_exit(
                    self._raw, type(error), error, error.__traceback__
                )
                self._closed = True
                raise
        self._raw.close()
        # A nested close must leave the wrapper retryable until native
        # cleanup succeeds in the outer call.
        if not self._raw.closed:
            return
        self._closed = True
        if self._has_read_cache():
            self._close_read_cache()

    def _quiesce_background_cache(self):
        if (
            self._background_cache_pid is None
            or self._background_quiesced
            or self.cache is None
        ):
            return
        lock = (
            self._buffer_group._lock
            if self._buffer_group is not None
            else self.fs._client._lock
        )
        with lock:
            # Keep this reader out of future grouped demand reads even if
            # waiting for the borrowed background read is interrupted.
            self._raw._read_shutting_down = True
        if self._background_cache_pid != os.getpid():
            self.cache = None
            return
        # Older fsspec lacks close(). Newer close() marks itself closed before
        # joining, so call shutdown directly and keep it retryable on interruption.
        self.cache._thread_executor.shutdown(wait=True, cancel_futures=True)
        self._background_quiesced = True

    def _close_read_cache(self):
        cache = getattr(self, "cache", None)
        close = getattr(cache, "close", None)
        if callable(close):
            close()
        self.cache = None

    def __exit__(self, *args):
        _close_reader_on_exit(self, *args)

    @property
    def closed(self):
        return getattr(self, "_closed", True)

    @closed.setter
    def closed(self, value):
        self._closed = value

    def _finish_group_close(self):
        self._raw._fd = None
        self._raw._fd_generation = None
        self._raw._closed = True
        self._closed = True
        # Retain references if local cleanup fails so it can be retried.
        error = None
        for resource in (getattr(self, "cache", None), self._write_spool):
            close = getattr(resource, "close", None)
            if callable(close):
                try:
                    close()
                except BaseException as cleanup:
                    error = _prefer_group_error(error, cleanup)
        if error is not None:
            raise error
        self._write_spool = None
        self.cache = None


class _WrappedFiles(list):
    """Grouped binary handles and their fsspec text/compression wrappers."""

    def __init__(self, raw_files, open_files):
        super().__init__()
        self.raw_files = raw_files
        self.open_files = open_files
        self.chains = []
        self.group = raw_files[0]._buffer_group
        self.group._wrapped_files = self

    def wrap(self, *, group_exit):
        for file, open_file in zip(self.raw_files, self.open_files):
            previous_exit = exit_hook = None
            if not group_exit and "r" not in open_file.mode:
                # OpenFiles explicitly invokes each entry's __exit__ before
                # commit_many. Hand that phase to the existing coordinator;
                # leave close() and the standalone context-manager protocol alone.
                previous_exit = vars(open_file).get("__exit__")
                exit_hook = self.group._exit_group
                open_file.__exit__ = exit_hook
            objects = [file]
            open_file.fobjects = objects
            self.chains.append((open_file, objects, exit_hook, previous_exit))
            if open_file.compression is not None:
                file = _codec_stream(open_file.compression, file, file._base_mode[0])
                objects.append(file)
            if "b" not in open_file.mode:
                file = _TextIOWrapper(
                    file,
                    encoding=open_file.encoding,
                    errors=open_file.errors,
                    newline=open_file.newline,
                )
                objects.append(file)
            # A slice or concatenation of the returned list can still commit
            # this group through any member, including a wrapped stream.
            file._buffer_group = self.group
            self.append(file)
        return self


class _ClosedDuringReopen(ValueError):
    """A reader was closed while restoring a group of descriptors."""


class _BufferGroup:
    """Coordinate cache misses and buffered flushes across OpenFiles."""

    def __init__(self, fs, files):
        self.fs = fs
        self.files = list(files)
        self._lock = threading.RLock()
        self._reading_vector = False
        self._draining = False
        self._ranges = {}
        self._whole_files = {}
        self._speculative_order = OrderedDict()
        self._speculative_bytes = 0
        self._close_requested = set()
        self._group_closed = False
        self._wrapped_files = None
        self._open_file_chains = ()
        self._finalizing_wrappers = False
        self._finalized = False
        self._finalization_error = None
        fs._client._buffer_groups.add(self)
        self._native_group = None
        for index, file in enumerate(self.files):
            file._attach_group(self, index)
        # Eager reads can prefetch siblings only after all windows are attached.
        if fs._memory_cache is not None:
            for file in self.files:
                if isinstance(getattr(file, "cache", None), _NativeRegionsCache):
                    file.cache.initialize()

    def _use_native_group(self, current):
        # A persistent wrapper attaches mmap after opening its raw files.
        if self.fs._memory_cache is None or not isinstance(
            current.cache, (_NativeReadAhead, _Nfs4MMapCache, _Nfs4BackgroundCache)
        ):
            return False
        if self._native_group is None:
            self._native_group = self.fs._memory_cache.group()
        return True

    def _reset_after_fork(self):
        self._lock = threading.RLock()
        self._reading_vector = False
        self._draining = False
        self._finalizing_wrappers = False
        if self._native_group is not None:
            self._native_group = self.fs._memory_cache.group()
        self._ranges.clear()
        self._whole_files.clear()
        self._speculative_order.clear()
        self._speculative_bytes = 0

    def _take_speculative(self, whole, key):
        store = self._whole_files if whole else self._ranges
        value = store.pop(key, None)
        if value is not None:
            self._speculative_bytes -= len(value)
            self._speculative_order.pop((whole, key), None)
        return value

    def _store_speculative(self, whole, key, value):
        # Bound retained prefetch across all waves, not just each vector RPC.
        budget = min(self.fs.max_batch_bytes, self.fs.read_all_max_total_bytes)
        self._take_speculative(whole, key)
        if not value or len(value) > budget:
            return
        while self._speculative_bytes + len(value) > budget:
            oldest = next(iter(self._speculative_order))
            self._take_speculative(*oldest)
        store = self._whole_files if whole else self._ranges
        store[key] = value
        self._speculative_order[(whole, key)] = None
        self._speculative_bytes += len(value)

    def _active_readers(self, current):
        yield current
        current_cache = getattr(current, "cache", None)
        for file in self.files:
            if (
                file is not current
                and not file.closed
                and not file._raw._read_shutting_down
                and file._has_read_cache()
                and type(getattr(file, "cache", None)) is type(current_cache)
                and file.blocksize == current.blocksize
            ):
                yield file

    def _has_speculative_data(self, file):
        identity = id(file)
        return identity in self._whole_files or any(
            key[0] == identity for key in self._ranges
        )

    def in_memory_bytes(self):
        with self._lock:
            total = 0
            for file in self.files:
                buffer = getattr(file, "buffer", None)
                if buffer is not None:
                    total += buffer.tell()
                spool = file._write_spool
                if spool is not None and not spool.closed and not spool._rolled:
                    position = spool.tell()
                    total += spool.seek(0, io.SEEK_END)
                    spool.seek(position)
            return total

    def enforce_memory_limit(self):
        with self._lock:
            if self.in_memory_bytes() < self.fs.max_batch_bytes:
                return
            for file in self.files:
                spool = file._write_spool
                if spool is not None and not spool.closed and not spool._rolled:
                    position = spool.tell()
                    size = spool.seek(0, io.SEEK_END)
                    spool.seek(position)
                    if size:
                        try:
                            spool.rollover()
                        except BaseException as error:
                            file._fail_staging(error)
                            raise

    def _rebase_file_error(self, error, files):
        position = getattr(error, "index", None)
        if (
            isinstance(position, int)
            and not isinstance(position, bool)
            and 0 <= position < len(files)
        ):
            file = files[position]
            _oserror(error, file.path, index=file._group_index)

    @staticmethod
    def _split_read_outcomes(outcomes):
        data = []
        errors = {}
        for index, result in enumerate(outcomes):
            if isinstance(result, BaseException):
                errors[index] = result
                data.append(None)
            else:
                data.append(result)
        return data, errors

    def _read_independently(
        self, method, files, offsets, lengths, setup_errors, *, retry_setup=False
    ):
        # Keep speculative failures local to their own input. For modern
        # adapters, a single-item vector preserves native read progress and
        # leaves suffix recovery to the same coordinator as a batched read.
        client = self.fs._client
        outcomes = []
        for file, offset, length in zip(files, offsets, lengths):
            setup_error = setup_errors.get(id(file)) if setup_errors else None
            if setup_error is not None and not (
                retry_setup and _can_reconnect(setup_error)
            ):
                # This file never dispatched READ. Keep its setup diagnostic
                # distinct from any other reader restored in the same call.
                error = copy(setup_error)
                error.__cause__ = setup_error
                error.filename = file.path
                error.index = file._group_index
                error.failure_state = "not_attempted"
                outcomes.append(error)
                continue
            try:
                if method == "preadv":
                    fd = file._raw._ensure_open()
                    try:
                        values = client.preadv([fd], [offset], [length])
                    except _RetiredDescriptorError:
                        if file._raw.writable() or not self.fs.auto_reconnect:
                            raise
                        fd = file._raw._ensure_open()
                        values = client.preadv([fd], [offset], [length])
                else:
                    outcomes.append(file._raw._pread_at(offset, length))
                    continue
            except (OSError, NotImplementedError) as error:
                if method == "preadv":
                    # Setup or outer vector rejection did not execute READ.
                    error.failure_state = "not_attempted"
                outcomes.append(error)
                continue
            if len(values) != 1:
                raise OSError(errno.EIO, "invalid positioned-read outcome count")
            outcomes.append(values[0])
        return outcomes

    def _read_vector(self, method, files, offsets, lengths, *, reconnect=False):
        # Signal handlers can reenter under the group RLock. Keep one
        # owner through both vector setup and independent scalar retries.
        if self._reading_vector:
            raise RuntimeError("reentrant grouped read")
        try:
            self._reading_vector = True
            return self._dispatch_read_vector(
                method, files, offsets, lengths, reconnect
            )
        finally:
            self._reading_vector = False

    def _dispatch_read_vector(self, method, files, offsets, lengths, reconnect):
        client = self.fs._client
        # Fork recovery can invalidate the whole pool. It must succeed before
        # any descriptor can be treated as healthy.
        client.ensure_ready()
        setup_errors = None
        try:
            if reconnect or (
                self.fs.auto_reconnect
                and any(not client.descriptor_valid(file._raw._fd) for file in files)
            ):
                setup_errors = self._reopen_readers(files, reconnect=reconnect)
            if setup_errors is None:
                fds = [file._raw._ensure_open() for file in files]
                one_session = (
                    self.fs.connection_pool_size == 1
                    or len({client._resolve(fd)[0] for fd in fds}) <= 1
                )
            else:
                one_session = False
        except OSError as error:
            if _is_transport_error(error):
                raise
        else:
            if one_session:
                try:
                    return getattr(client, method)(fds, offsets, lengths)
                except Exception as error:
                    self._rebase_file_error(error, files)
                    raise
        # Setup can fail for a single file, or previous scalar recovery may
        # have distributed pinned handles among native sessions.
        outcomes = self._read_independently(
            method,
            files,
            offsets,
            lengths,
            setup_errors,
            retry_setup=method == "pread_many"
            and self.fs.auto_reconnect
            and not reconnect,
        )
        if method == "preadv":
            return outcomes
        return self._split_read_outcomes(outcomes)

    def _reopen_readers(self, files, *, reconnect=False):
        client = self.fs._client
        active = [
            file
            for file in files
            if not file.closed and file.readable() and not file._raw.writable()
        ]
        errors = {}
        if reconnect:
            by_token = {}
            for file in active:
                by_token.setdefault(file._raw._fd, []).append(file)
            for tokens in client._tokens_by_owner(by_token).values():
                try:
                    client.reconnect_descriptor(tokens[0])
                except OSError as error:
                    errors.update(
                        (id(file), error)
                        for token in tokens
                        for file in by_token[token]
                    )
        # Failed owners cannot supply this retry even if their old token is
        # still registered. Leave other live tokens on their original owners.
        active = [
            file
            for file in active
            if id(file) not in errors and not client.descriptor_valid(file._raw._fd)
        ]
        if not active:
            return errors or None
        local = self.fs.backend == "dummy"
        nonblocking = local and self.fs._nonblocking_reopen_many
        if local and not nonblocking:
            # An older local backend lacks nonblocking vector OPEN. Reopen
            # individually, then keep the read vector when all are healthy.
            for file in active:
                try:
                    file._raw._ensure_open()
                except (OSError, NotImplementedError) as error:
                    errors[id(file)] = error
            return errors or None
        fds = []
        try:
            fds = client.open_many(
                [self.fs._native_path(file.path) for file in active],
                ["rb"] * len(active),
                **({"_nonblocking": True} if nonblocking else {}),
            )
            if len(fds) != len(active):
                raise OSError(errno.EIO, "invalid reopened descriptor count")
            attrs = client.fstat_many(fds)
            if len(attrs) != len(active):
                raise OSError(errno.EIO, "invalid reopened metadata count")
            for file, attr in zip(active, attrs):
                identity = _handle_identity(attr)
                if (
                    (local and attr["type"] != "file")
                    or file._raw._identity is None
                    or identity != file._raw._identity
                ):
                    raise _stale_handle_error(file.path)
            # Publish under the same cleanup guard as OPEN and validation.
            # An interrupted batch must release even its unpublished handles.
            generation = client.generation
            for file, fd in zip(active, fds):
                if file.closed or file._raw.closed:
                    raise _ClosedDuringReopen("I/O operation on closed file")
                file._raw._fd = fd
                file._raw._fd_generation = generation
            for file, fd in zip(active, fds):
                if file.closed or file._raw.closed:
                    raise _ClosedDuringReopen("I/O operation on closed file")
                if file._raw._fd != fd:
                    raise OSError(errno.EAGAIN, "reader changed during reopen")
            return errors or None
        except BaseException as error:
            index = getattr(error, "index", None)
            self._rebase_file_error(error, active)
            if fds:
                for file, fd in zip(active, fds):
                    if file._raw._fd == fd:
                        file._raw._fd = None
                        file._raw._fd_generation = None
                try:
                    client.close_many([fd for fd in fds if client.descriptor_valid(fd)])
                except BaseException:
                    client.defer_close_many(fds)
            if isinstance(error, _ClosedDuringReopen):
                # A speculative sibling may have closed during publication.
                # Keep its setup error local and retry surviving readers.
                closed = [file for file in files if file.closed or file._raw.closed]
                if closed and len(closed) < len(files):
                    errors.update((id(file), error) for file in closed)
                    return errors
            if not isinstance(error, (OSError, NotImplementedError)):
                raise
            if isinstance(error, NotImplementedError) or _is_transport_error(error):
                # An attributed setup failure leaves other stale readers
                # eligible for independent identity-checked reopen.
                affected = (
                    [active[index]]
                    if type(index) is int and 0 <= index < len(active)
                    else active
                )
                errors.update((id(file), error) for file in affected)
            # A dict (including empty) requests independent fallback. None
            # below denotes a successful restore with no per-file failures.
            return errors

    def _read_error_matches_file(self, error, file):
        index = getattr(error, "index", None)
        if index is not None and (type(index) is not int or index != file._group_index):
            return False
        filename = getattr(error, "filename", None)
        if filename is None:
            return True
        if filename not in (file.path, self.fs._native_path(file.path)):
            return False
        return index is not None or not any(
            member is not file
            and filename in (member.path, self.fs._native_path(member.path))
            for member in self.files
        )

    def _pread_many(self, files, offsets, lengths, *, required=None):
        data, errors = self._pread_many_once(files, offsets, lengths, required=required)
        # Speculation gets one wave. Complete only required cache fills;
        # internal callers without a selected file require every result.
        partial = {
            index: bytearray(value)
            for index, value in enumerate(data)
            if index not in errors
            and value
            and len(value) < lengths[index]
            and (required is None or files[index] is required)
        }
        pending = list(partial)
        while pending:
            try:
                more, failures = self._pread_many_once(
                    [files[index] for index in pending],
                    [offsets[index] + len(partial[index]) for index in pending],
                    [lengths[index] - len(partial[index]) for index in pending],
                )
            except (OSError, NotImplementedError, ValueError) as error:
                # A grouped reopen can fail on a different file. Only attach
                # progress when the exception can describe this continuation.
                if len(pending) == 1:
                    index = pending[0]
                    if self._read_error_matches_file(error, files[index]):
                        _prepend_read_prefix(error, partial[index], offsets[index])
                raise
            remaining = []
            for position, index in enumerate(pending):
                if position in failures:
                    error = _oserror(failures[position], files[index].path)
                    _prepend_read_prefix(error, partial[index], offsets[index])
                    errors[index] = error
                    data[index] = None
                elif more[position]:
                    partial[index].extend(more[position])
                    if len(partial[index]) < lengths[index]:
                        remaining.append(index)
            pending = remaining
        for index, value in partial.items():
            if index not in errors:
                data[index] = bytes(value)
        return data, errors

    def _read_vector_with_recovery(self, method, files, offsets, lengths):
        try:
            return self._read_vector(method, files, offsets, lengths)
        except OSError as error:
            # These outer errors reject before dispatch. If a token already
            # retired, reopen readers without replacing the healthy session.
            retired = isinstance(error, _RetiredDescriptorError)
            if not self.fs.auto_reconnect or (
                not retired
                and (
                    not _can_reconnect(error)
                    or self.fs._client._session_transition_active()
                )
            ):
                raise
            return self._read_vector(
                method, files, offsets, lengths, reconnect=not retired
            )

    def _pread_many_once(self, files, offsets, lengths, *, required=None):
        if getattr(self.fs._client, "_native_has_vector_outcomes", False):
            outcomes = self._read_vector_with_recovery(
                "preadv", files, offsets, lengths
            )
            if len(outcomes) != len(files):
                raise OSError(errno.EIO, "invalid positioned-read outcome count")
            retry = [
                index
                for index, result in enumerate(outcomes)
                if isinstance(result, OSError)
                and (required is None or files[index] is required)
                and self.fs.auto_reconnect
                and _can_reconnect(result)
                and not files[index]._raw.writable()
                and not getattr(result, "read_eof", False)
                and len(getattr(result, "read_prefix", b"")) < lengths[index]
            ]
            if retry and not self.fs._client._session_transition_active():
                prefixes = {
                    index: getattr(outcomes[index], "read_prefix", b"")
                    for index in retry
                }
                try:
                    resumed = self._read_vector(
                        "preadv",
                        [files[index] for index in retry],
                        [offsets[index] + len(prefixes[index]) for index in retry],
                        [lengths[index] - len(prefixes[index]) for index in retry],
                        reconnect=True,
                    )
                except (OSError, NotImplementedError, ValueError):
                    # Reconnect cannot erase successful siblings or replace the
                    # original failure when recovery itself is unavailable.
                    resumed = [outcomes[index] for index in retry]
                    prefixes = dict.fromkeys(retry, b"")
                if len(resumed) != len(retry):
                    raise OSError(errno.EIO, "invalid resumed-read outcome count")
                for index, result in zip(retry, resumed):
                    prefix = prefixes[index]
                    if isinstance(result, BaseException):
                        if getattr(result, "failure_state", None) == "not_attempted":
                            # A rejected suffix did not replace the first read failure.
                            continue
                        if prefix:
                            _prepend_read_prefix(result, prefix, offsets[index])
                    else:
                        result = prefix + result
                    outcomes[index] = result
            return self._split_read_outcomes(outcomes)
        return self._read_vector_with_recovery("pread_many", files, offsets, lengths)

    def fetch(self, current, start, end):
        end = min(end, current.size)
        if end <= start:
            return b""  # mmap may request an empty block exactly at EOF.
        with self._lock:
            if self._use_native_group(current):
                demand = current._requested_read_end
                required = (
                    min(end, demand)
                    if demand is not None and type(current.cache) is _NativeReadAhead
                    else end
                )
                if demand is not None and isinstance(current.cache, _NativeRangeCache):
                    required = max(current.cache.required_end, min(end, demand))
                cached = self._native_group.take(id(current), start, required, end)
                if cached is not None:
                    return cached
                return self._read_batch(current, start, end)
            key = (id(current), start, end)
            prefetched = self._take_speculative(False, key)
            if prefetched is not None:
                return prefetched
            # Fixed-size fills must cover the complete range before they
            # can be cached. BytesCache and ReadAheadCache retain the actual
            # extent and can fetch another range on a later miss.
            required_end = current._requested_read_end
            coverage_end = (
                required_end
                if required_end is not None
                and _allows_partial_fetch(current.cache, start, end, required_end)
                else end
            )
            for cached_key, value in list(self._ranges.items()):
                identity, cached_start, cached_end = cached_key
                if (
                    identity == id(current)
                    and cached_start <= start
                    and cached_end >= coverage_end
                ):
                    self._take_speculative(False, cached_key)
                    offset = start - cached_start
                    return value[offset : offset + end - start]

            return self._read_batch(current, start, end)

    def read_all(self, current):
        with self._lock:
            current._raw._check_file_read(current.size)
            # Buffered readers use their open-time size snapshot. Empty files
            # need neither a READ nor a speculative entry to remember EOF.
            if current.size == 0:
                return b""
            if self._use_native_group(current):
                cached = self._native_group.take(
                    id(current), 0, current.size, current.size
                )
                if cached is not None:
                    return cached
                return self._read_batch(current, 0, None)
            prefetched = self._take_speculative(True, id(current))
            if prefetched is not None:
                return prefetched
            # A whole-file read supersedes a speculative prefix left for this
            # handle. Drop it instead of retaining stale group memory.
            identity = id(current)
            for key in [key for key in self._ranges if key[0] == identity]:
                self._take_speculative(False, key)
            return self._read_batch(current, 0, None)

    def _needs_prefetch(self, file, start, end):
        cache = file.cache
        if isinstance(cache, _NativeRegionsCache):
            return (
                cache.name == "all"
                and cache.regions is None
                and file._cache_options.get("data") is None
                and file.size <= file._raw._read_limit
            )
        if isinstance(cache, _Nfs4MMapCache):
            return start // file.blocksize not in cache.blocks
        if isinstance(cache, _Nfs4BackgroundCache):
            return not cache._fetch_block_cached.is_key_cached(start // file.blocksize)
        return (
            cache.window is None
            or cache.pool is not self.fs._memory_cache
            or not cache.window.covers(
                start,
                min(
                    file.size,
                    start + file.blocksize,
                    end if end is not None else file.size,
                ),
            )
        )

    def _read_batch(self, current, start, end):
        """Read the required file first, then at most one block per sibling."""
        whole = end is None
        budget = min(self.fs.max_batch_bytes, self.fs.read_all_max_total_bytes)
        native = self._use_native_group(current)
        if native:
            candidates = (
                (file, id(file), file.size, file.loc)
                for file in self._active_readers(current)
                if file is current or self._needs_prefetch(file, start, end)
            )
            # Eager snapshots consume every sibling in this group on open.
            block = (
                budget
                if whole and isinstance(current.cache, _NativeRegionsCache)
                else current.blocksize
            )
            files, lengths = self._native_group.plan(
                candidates, start, end, block, budget, self.fs.batch_size
            )
        else:
            files, lengths = self._python_batch(current, start, end, budget)

        data, errors = self._pread_many(
            files, [start] * len(files), lengths, required=current
        )
        if current.closed:
            raise ValueError("I/O operation on closed file")
        current_data = None
        for index, (file, length, value) in enumerate(zip(files, lengths, data)):
            if index in errors:
                if file is current:
                    raise _oserror(
                        errors[index], current.path, index=current._group_index
                    )
                continue
            value = value or b""
            if file is current:
                current_data = value
            elif len(value) == length:
                # Never mark a short speculative prefix as a full block.
                if native:
                    self._native_group.retain(id(file), start, value, budget)
                elif whole and length == file.size:
                    self._store_speculative(True, id(file), value)
                else:
                    self._store_speculative(
                        False, (id(file), start, start + length), value
                    )
        if current_data is None:
            raise OSError(errno.EIO, "buffered read returned no data", current.path)
        return current_data

    def _python_batch(self, current, start, end, budget):
        whole = end is None
        files = []
        lengths = []
        total = 0
        for file in self._active_readers(current):
            stop = file.size if whole else min(end, file.size)
            if file is not current:
                if not whole and file.loc > start:
                    continue
                if self._has_speculative_data(file):
                    continue
                stop = min(stop, start + file.blocksize)
            length = stop - start
            if length <= 0 or (files and total + length > budget):
                continue
            files.append(file)
            lengths.append(length)
            total += length
            if (
                len(files) >= self.fs.batch_size
                or total >= budget
                or (not whole and end - start > 2 * current.blocksize)
            ):
                break
        return files, lengths

    def flush_files(self, files):
        # RLock allows encoder close to flush its sink. Once native writes
        # start, callbacks must not replay a wave or stage new bytes.
        self._draining = True
        try:
            self._drain_files(files)
        finally:
            self._draining = False

    def _drain_files(self, files):
        pending = []
        first_error = None
        initial_offsets = []
        partial = {}
        for file in files:
            if file._write_failed or file._write_spool is None:
                continue
            try:
                end = file._write_spool.seek(0, io.SEEK_END)
            except OSError as error:
                file._mark_write_failure(error)
                first_error = first_error or _oserror(
                    error, file.path, index=file._group_index
                )
                continue
            if file._spool_read_offset < end:
                pending.append((file, end))
                initial_offsets.append((file, file._spool_read_offset))
        while pending:
            wave = []
            datas = []
            total = 0
            for file, end in pending:
                # Full waves cannot admit later files. Avoid reading payloads
                # only to discard and reread them in every subsequent wave.
                if len(wave) >= self.fs.batch_size or total == self.fs.max_batch_bytes:
                    break
                if wave and (file._base_mode == "a") != (wave[0]._base_mode == "a"):
                    continue
                length = min(
                    file.blocksize,
                    self.fs.max_batch_bytes,
                    end - file._spool_read_offset,
                )
                if total + length > self.fs.max_batch_bytes:
                    continue
                try:
                    file._write_spool.seek(file._spool_read_offset)
                    data = file._write_spool.read(length)
                except OSError as error:
                    file._mark_write_failure(error)
                    first_error = first_error or _oserror(
                        error, file.path, index=file._group_index
                    )
                    continue
                except BaseException as error:
                    # A canceled spool read submits none of this wave. Keep
                    # its cursor retryable and report all earlier confirmations.
                    self._report_flush_progress(error, initial_offsets, partial)
                    if first_error is not None and not isinstance(error, Exception):
                        raise error from first_error
                    raise
                if not data:
                    error = OSError(
                        errno.EIO, "incomplete buffered write spool", file.path
                    )
                    file._mark_write_failure(error)
                    first_error = first_error or _oserror(
                        error, file.path, index=file._group_index
                    )
                    continue
                wave.append(file)
                datas.append(data)
                total += len(data)
            if not wave:
                break
            dispatched = False
            processed = False
            try:
                fds = [file._raw._ensure_open() for file in wave]
                with self.fs._cache_mutation(
                    [file.path for file in wave], descriptors=fds
                ):
                    dispatched = True
                    if getattr(self.fs._client, "_native_has_vector_outcomes", False):
                        appending = wave[0]._base_mode == "a"
                        outcomes = (
                            self.fs._client.appendv(fds, datas)
                            if appending
                            else self.fs._client.pwritev(
                                fds, [file._raw._pos for file in wave], datas
                            )
                        )
                        if len(outcomes) != len(wave):
                            raise OSError(
                                errno.EIO, "invalid buffered-write outcome count"
                            )
                        for file, data, result in zip(wave, datas, outcomes):
                            if isinstance(result, BaseException):
                                # A failed append prefix has no trustworthy actual
                                # position. Retain its error and never replay it.
                                file._mark_write_failure(result)
                                index = file._group_index
                                prefix = getattr(result, "bytes_written", 0)
                                if (
                                    isinstance(prefix, int)
                                    and not isinstance(prefix, bool)
                                    and 0 < prefix <= len(data)
                                ):
                                    partial[index] = prefix
                                first_error = _prefer_group_write_error(
                                    first_error,
                                    _oserror(result, file.path, index=index),
                                )
                                continue
                            written = result[0] if appending else result
                            if appending:
                                file._reconcile_append_position(
                                    file._raw._pos, written, result[1]
                                )
                            else:
                                file._raw._pos += written
                            file._spool_read_offset += written
                            if written != len(data):
                                error = OSError(
                                    errno.EIO, "short buffered write", file.path
                                )
                                error.failure_state = "failed"
                                error.bytes_written = written
                                error.index = file._group_index
                                file._mark_write_failure(error)
                                first_error = _prefer_group_write_error(
                                    first_error, error
                                )
                    elif wave[0]._base_mode == "a":
                        results = self.fs._client.append_many(fds, datas)
                        for file, data, (written, position) in zip(
                            wave, datas, results
                        ):
                            if written != len(data):
                                raise OSError(
                                    errno.EIO, "short buffered append", file.path
                                )
                            file._reconcile_append_position(
                                file._raw._pos, written, position
                            )
                            file._spool_read_offset += written
                    else:
                        offsets = [file._raw._pos for file in wave]
                        results = self.fs._client.pwrite_many(fds, offsets, datas)
                        for file, data, written in zip(wave, datas, results):
                            if written != len(data):
                                raise OSError(
                                    errno.EIO, "short buffered write", file.path
                                )
                            file._raw._pos += written
                            file._spool_read_offset += written
                    processed = True
            except BaseException as error:
                if dispatched:
                    if not processed:
                        # A signal may interrupt the native call before Python
                        # receives outcomes for writes that already applied.
                        if (
                            not isinstance(error, Exception)
                            and getattr(error, "failure_state", None) is None
                        ):
                            error.failure_state = "unknown"
                        self._rebase_file_error(error, wave)
                    for file in wave:
                        if not file._write_failed:
                            file._mark_write_failure(error)
                primary = error
                if first_error is not None and isinstance(error, Exception):
                    if processed or not dispatched:
                        primary = first_error
                    elif not isinstance(
                        first_error, Exception
                    ) or _is_uncertain_mutation(first_error):
                        primary = _prefer_group_write_error(first_error, error)
                self._report_flush_progress(primary, initial_offsets, partial)
                if primary is not error:
                    raise primary from error
                if first_error is not None and not isinstance(error, Exception):
                    raise error from first_error
                raise
            pending = [
                (file, end)
                for file, end in pending
                if not file._write_failed and file._spool_read_offset < end
            ]
        if first_error is not None:
            self._report_flush_progress(first_error, initial_offsets, partial)
            raise first_error
        return initial_offsets

    def _report_flush_progress(self, error, initial_offsets, partial):
        for file, previous in initial_offsets:
            written = file._spool_read_offset - previous
            if written > 0:
                index = file._group_index
                partial[index] = partial.get(index, 0) + written
        if partial:
            error.bytes_written_by_index = partial

    def _exit_group(self, exc_type, primary_error, traceback):
        try:
            self.finish()
        except BaseException as cleanup_error:
            self.fs._client.defer_close_many(file._fd for file in self.files)
            if primary_error is not None and primary_error is not cleanup_error:
                raise primary_error from cleanup_error
            raise

    def retain_open_file_chains(self, entries):
        self._open_file_chains = tuple(entry.fobjects for entry in entries)

    def _release_open_file_chains(self):
        chains, self._open_file_chains = self._open_file_chains, ()
        for objects in chains:
            objects.clear()

    def _record_finalization_error(self, file, error):
        if isinstance(error, OSError):
            error.index = file._group_index
            # Setting filename on a message-only exception (e.g. after
            # fork) makes OSError.__str__ discard its diagnostic.
            if error.errno is not None and error.filename is None:
                error.filename = file.path
        self._finalization_error = _prefer_group_write_error(
            self._finalization_error, error
        )

    def finish(self):
        """Finalize encoders once, drain bounded write waves, then close all."""
        with self._lock:
            if self._draining or self._finalizing_wrappers:
                raise ValueError("reentrant group finalization")
            # Only the first attempt drains writers. Keep progress on a
            # retained write error, but never credit it to a new close error.
            drained = ()
            if not self._finalized:
                try:
                    if self._wrapped_files is not None:
                        self._finalize_wrappers()
                        if self._finalization_error is not None and not isinstance(
                            self._finalization_error, Exception
                        ):
                            raise self._finalization_error
                    self._draining = True
                    buffered = []
                    for file in self.files:
                        if not file._buffered_write or file.closed:
                            continue
                        try:
                            if file._write_failed:
                                file._raise_write_failure()
                            file._stage_buffer()
                        except Exception as error:
                            self._record_finalization_error(file, error)
                        else:
                            buffered.append(file)
                    drained = self._drain_files(buffered)
                    if self._finalization_error is not None:
                        self._report_flush_progress(
                            self._finalization_error, drained, {}
                        )
                except BaseException as error:
                    self._finalization_error = _prefer_group_write_error(
                        self._finalization_error, error
                    )
                    progress = getattr(error, "bytes_written_by_index", None)
                    if progress and self._finalization_error is not error:
                        self._finalization_error.bytes_written_by_index = progress
                finally:
                    self._finalized = True
                    self._release_open_file_chains()
                    # No writer will be drained again, even when native
                    # CLOSE needs a retry. Retain only cleanup ownership.
                    for file in self.files:
                        if file._raw.writable():
                            file._closed = True
                    self._draining = False
            try:
                self.close_all()
            except BaseException as cleanup_error:
                # Bulk context exit requested all closes even if quiescence
                # or local cleanup failed before reaching native CLOSE.
                self._close_requested.update(map(id, self.files))
                self._retain_wrapper_closes()
                primary = _prefer_group_error(self._finalization_error, cleanup_error)
                if primary is not cleanup_error:
                    if primary.__cause__ is None:
                        raise primary from cleanup_error
                    raise primary
                if drained:
                    self._report_flush_progress(cleanup_error, drained, {})
                if not isinstance(cleanup_error, Exception):
                    self._finalization_error = cleanup_error
                raise
            if self._finalization_error is not None:
                raise self._finalization_error

    def _finalize_wrappers(self):
        self._finalizing_wrappers = True
        try:
            for file, (entry, objects, exit_hook, previous_exit) in zip(
                self.files, self._wrapped_files.chains
            ):
                try:
                    # Continue down the chain after an encoder fails, and then
                    # continue with every sibling. Never retry failed encoders.
                    for stream in reversed(objects):
                        try:
                            if not stream.closed:
                                stream.close()
                        except BaseException as error:
                            self._record_finalization_error(file, error)
                            file._write_failed = True
                            file._raw._broken = True
                finally:
                    objects.clear()
                    if (
                        exit_hook is not None
                        and vars(entry).get("__exit__") is exit_hook
                    ):
                        if previous_exit is None:
                            del entry.__exit__
                        else:
                            entry.__exit__ = previous_exit
        finally:
            self._finalizing_wrappers = False

    def _close_pending(self):
        return not self._group_closed and len(self._close_requested) == len(self.files)

    def _retain_wrapper_closes(self):
        if self._wrapped_files is None:
            return
        # A failure can belong to a sibling that closed before the final
        # member requested group cleanup. Let any public stream retry it.
        for stream in self._wrapped_files:
            if isinstance(stream, _TextIOWrapper):
                stream._close_failed = True
                stream = stream.buffer
            if isinstance(stream, _OwnedStream):
                stream._owner_close_pending = True

    def request_close(self, file):
        with self._lock:
            if self._group_closed:
                return
            self._close_requested.add(id(file))
            if self._close_pending():
                try:
                    self.close_all()
                except BaseException:
                    self._retain_wrapper_closes()
                    raise

    def close_all(self):
        with self._lock:
            if self._group_closed:
                return
            quiesce_error = None
            for member in self.files:
                try:
                    # Background prefetches use scalar reads, so joining
                    # their workers cannot wait on this group lock.
                    member._quiesce_background_cache()
                except BaseException as error:
                    quiesce_error = _prefer_group_error(quiesce_error, error)
            if quiesce_error is not None:
                raise quiesce_error
            # Scalar prefetch can run outside the group lock. Drain descriptor
            # setup and bar further reopens before snapshotting close tokens.
            for member in self.files:
                raw = member._raw
                if raw.readable() and not raw.writable():
                    with raw._open_lock:
                        raw._read_shutting_down = True
            members = {
                member._raw._fd: member
                for member in self.files
                if member._raw._fd is not None
            }
            client = self.fs._client
            by_owner = client._tokens_by_owner(members)
            first_error = None
            if not client.closed:
                for owner, tokens in by_owner.items():
                    for start in range(0, len(tokens), self.fs.batch_size):
                        fds = tokens[start : start + self.fs.batch_size]
                        batch = [members[fd] for fd in fds]
                        try:
                            client._close_live_tokens(owner, fds)
                        except BaseException as error:
                            if (
                                isinstance(error, OSError)
                                and error.errno is None
                                and error.filename is None
                            ):
                                # Adding a filename changes OSError formatting
                                # from args to the separate strerror field.
                                error.strerror = str(error)
                            self._rebase_file_error(error, batch)
                            local_error = _finish_group_files(
                                [
                                    member
                                    for member in batch
                                    if not self.fs._client.descriptor_valid(
                                        member._raw._fd
                                    )
                                ]
                            )
                            first_error = _prefer_group_error(first_error, error)
                            first_error = _prefer_group_error(first_error, local_error)
                        else:
                            local_error = _finish_group_files(batch)
                            first_error = _prefer_group_error(first_error, local_error)
            if first_error is not None:
                raise first_error

            local_error = _finish_group_files(self.files)
            if local_error is not None:
                raise local_error
            self._group_closed = True
            self._release_open_file_chains()
            self._native_group = None
            self._ranges.clear()
            self._whole_files.clear()
            self._speculative_order.clear()
            self._speculative_bytes = 0


class _DeferredWriteFile:
    """Disk-spooled transactional write staged beside its destination."""

    _events = count(1)

    def __init__(self, fs, path, mode="wb", *, create_parents=False):
        # Some backends can conditionally publish a private local spool
        # directly, without exposing a temporary name in the remote directory.
        stage = getattr(type(fs), "_stage_snapshot_write", None)
        if stage is None:
            if not fs._native_has_create_permissions:
                raise ImportError(
                    "transactional writes require native private-create support; "
                    "upgrade nfs4fs or vsmb alongside vfsi-fsspec"
                )
            permission_capability = getattr(fs._native_module, "CAP_POSIX_METADATA", 0)
            if not permission_capability or not (
                fs._client.capabilities() & permission_capability
            ):
                raise NotImplementedError(
                    "transactional writes require backend private-create and "
                    "POSIX permission support"
                )
        self.fs = fs
        self.path = path  # internal path
        self.mode = mode
        self._create_parents = create_parents
        self._pid = os.getpid()
        with ExitStack() as stack:
            # Construction can fail before transaction enrollment. Own the
            # local spool until append seeding and initialization both succeed.
            self._spool = _open_with_cleanup(
                stack, _WriteSpool, fs.transaction_spool_threshold
            )
            self._closed = False
            self._committed = False
            self._discard_pending = False
            self._prepared = False
            self._stage_owned = False
            self._staging_error = None
            self._wrapper = None
            self._published = False
            self._publication_attempt = 0
            self._stale_append = False
            self._snapshot_at = next(self._events) if "a" in mode else None
            parent = posixpath.dirname(path) or "/"
            # Keep the staging component independent of the destination length;
            # a valid NAME_MAX-sized basename must still be writable atomically.
            self.temp_path = posixpath.join(parent, f".nfs4fs-txn-{uuid.uuid4().hex}")
            self._local_stage = stage(fs, path, mode) if stage else None
            if self._local_stage is not None:
                self._spool.max_bytes = self._local_stage.max_bytes
                _write_fully(self._spool, self._local_stage.prefix)
                del self._local_stage.prefix
            elif "a" in mode and self._run_scalar(fs.exists, path):
                fs._copy_remote_to_fileobj(path, self._spool)
                self._spool.seek(0, io.SEEK_END)
            stack.pop_all()

    def __del__(self):
        # A transaction abandoned without completion still owns its local
        # wrapper. Never publish files or remove remote stages from GC.
        if getattr(self, "_wrapper", None) is not None:
            with suppress(BaseException):
                if self._pid != os.getpid():
                    self.discard()
                else:
                    self._finish_wrapper()
        spool = getattr(self, "_spool", None)
        if spool is not None:
            with suppress(BaseException):
                spool.close()

    def _run_scalar(self, operation, *args):
        try:
            return operation(*args)
        except Exception as error:
            # A scalar handle must not expose its private operation's vector index.
            position = getattr(error, "index", None)
            if (
                isinstance(position, int)
                and not isinstance(position, bool)
                and position == 0
            ):
                del error.index
            raise

    def _check_process(self):
        if self._pid != os.getpid():
            raise _write_refusal(
                ConnectionError("transactional writer is unusable after fork")
            )

    def _check_staging_state(self):
        self._check_process()
        if self._staging_error is not None:
            raise self._staging_error

    def _update_spool(self, operation, *args, allow_invalid=False):
        self._check_staging_state()
        try:
            return operation(*args)
        except (OSError, MemoryError, KeyboardInterrupt, SystemExit) as error:
            # A failed write or rollover must prevent publication even
            # if the caller catches the error inside the transaction.
            # Rolled spools report invalid seeks/truncations as EINVAL.
            if not (
                allow_invalid
                and isinstance(error, OSError)
                and error.errno == errno.EINVAL
            ):
                self._staging_error = error
            raise

    def writable(self):
        return True

    def readable(self):
        return False

    def seekable(self):
        return True

    def writelines(self, lines, /):
        _write_lines(self, lines)

    def write(self, data):
        if self._closed:
            raise ValueError("I/O operation on closed file")
        if isinstance(data, str):
            raise TypeError("a bytes-like object is required, not 'str'")
        if "a" in self.mode:
            self._update_spool(self._spool.seek, 0, io.SEEK_END)
        if type(data) is not bytes:
            data = memoryview(data).cast("B")
        if not data:
            return self._update_spool(self._spool.write, data)
        self._update_spool(_write_fully, self._spool, data)
        return len(data)

    def seek(self, offset, whence=0):
        if self._closed:
            raise ValueError("I/O operation on closed file")
        return self._update_spool(self._spool.seek, offset, whence, allow_invalid=True)

    def tell(self):
        if self._closed:
            raise ValueError("I/O operation on closed file")
        self._check_process()
        return self._spool.tell()

    def truncate(self, size=None):
        if self._closed:
            raise ValueError("I/O operation on closed file")
        return self._update_spool(self._spool.truncate, size, allow_invalid=True)

    def flush(self):
        if self._closed:
            raise ValueError("I/O operation on closed file")
        self._update_spool(self._spool.flush)

    def __enter__(self):
        if self._closed:
            raise ValueError("I/O operation on closed file")
        return self

    def __exit__(self, *args):
        self.close()

    def close(self):
        if self._pid != os.getpid():
            self.discard()
            return
        # Closing .buffer directly bypasses the text encoder. Only detach()
        # transfers ownership after flushing any pending characters.
        if (
            isinstance(self._wrapper, _TextIOWrapper)
            and not self._wrapper._closing_text
        ):
            _record_staging_error(self, ValueError("buffer closed before text stream"))
        # The spool is retained until the transaction prepares or discards it.
        self._closed = True
        self._wrapper = None

    @staticmethod
    def discard_many(files):
        error = None
        for file in files:
            try:
                file.discard()
            except BaseException as exc:
                error = error or exc
        if error is not None:
            raise error

    def _finish_wrapper(self):
        wrapper, self._wrapper = self._wrapper, None
        if wrapper is not None:
            try:
                wrapper.close()
            except BaseException as error:
                _record_staging_error(self, error)
                raise

    def prepare(self):
        """Prepare local or remote staging without publishing the target."""
        self._check_staging_state()
        if self._discard_pending:
            self.discard()
            return
        if self._prepared or self._published or self._committed:
            return
        self._finish_wrapper()
        self._check_staging_state()
        if self._local_stage is not None:
            self._local_stage.prepare(self._spool)
            if self._create_parents or self.fs.auto_mkdir:
                self._run_scalar(
                    self.fs._ensure_dirs, [posixpath.dirname(self.path) or "/"]
                )
            self._closed = True
            self._prepared = True
            return
        if "x" in self.mode and self._run_scalar(self.fs.exists, self.path):
            raise FileExistsError(errno.EEXIST, "File exists", self.path)
        try:
            attrs = self.fs._client.stat(self.fs._native_path(self.path))
        except FileNotFoundError:
            permissions = None  # New transactional files stay private.
        else:
            mode = attrs.get("mode")
            if mode is None:
                raise OSError(errno.EIO, "file mode metadata is unavailable", self.path)
            permissions = mode & 0o777
        if self._create_parents or self.fs.auto_mkdir:
            self._run_scalar(
                self.fs._ensure_dirs, [posixpath.dirname(self.temp_path) or "/"]
            )
        self._spool.seek(0)
        # Cleanup is permitted only after exclusive OPEN acknowledges creation.
        # A collision or lost OPEN reply does not establish ownership of the name.
        fd = self.fs._client.open(
            self.fs._native_path(self.temp_path), "xb", permissions=0o600
        )
        self._stage_owned = True
        remote = None
        write_error = None
        try:
            try:
                remote = VfsiFile(self.fs, self.temp_path, "xb", fd=fd)
                while True:
                    chunk = self._spool.read(self.fs.transfer_chunk_size)
                    if not chunk:
                        break
                    _write_fully(remote, chunk)
            except BaseException as error:
                write_error = error
                raise
            finally:
                if remote is not None:
                    _close_reader_on_exit(remote, None, write_error, None)
                else:
                    # A partially initialized stream may already have
                    # transferred cleanup to the pool.
                    client = self.fs._client
                    with client._lock:
                        deferred = fd in client._deferred_close
                    if not deferred:
                        try:
                            client._close_live_token(fd)
                        except BaseException as cleanup:
                            client.defer_close_many([fd])
                            if write_error is not None and write_error is not cleanup:
                                raise write_error from cleanup
                            raise
            if permissions is not None:
                self.fs._client.chmod(self.fs._native_path(self.temp_path), permissions)
        except BaseException as primary:
            try:
                self._run_scalar(self.fs.rm, self.temp_path)
            except FileNotFoundError:
                self._stage_owned = False
            except OSError:
                # Retain ownership so transaction/manual discard can retry.
                pass
            except BaseException as cleanup:
                raise primary from cleanup
            else:
                self._stage_owned = False
            raise
        # The stage is a snapshot. Further spool writes would never be published.
        self._closed = True
        self._prepared = True

    @property
    def _pending_publication(self):
        return not (self._committed or self._discard_pending or self._published)

    @staticmethod
    def _check_writers(files, history):
        pending = [file for file in files if file._pending_publication]
        if pending and pending[0]._local_stage is not None:
            # Each guarded publication expects the original destination.
            # Two snapshots of one path cannot both be published reliably.
            if len({file.path for file in pending}) != len(pending):
                raise ValueError("conditional publication requires one writer per path")
        appends = [file for file in pending if file._snapshot_at]
        if not appends:
            return
        # A manually committed writer can finish after another writer seeded
        # its append spool. Publishing that snapshot would undo the commit.
        for file in appends:
            if file._stale_append:
                raise ValueError(
                    f"transactional append requires a single writer for {file.path!r}"
                )
        oldest = min(file._snapshot_at for file in appends)
        # A failed batch may have published any sibling, even after the
        # reported failure. A writer's own retry is not a competing writer.
        current = set(appends)
        newer = [
            file
            for file in history
            if file._publication_attempt > oldest and file not in current
        ]
        if len(pending) == 1 and not newer:
            return
        paths = list(dict.fromkeys(file.path for file in pending + newer))
        keys = appends[0].fs._transaction_entry_keys(paths) if len(paths) > 1 else {}
        latest = {}
        for file in newer:
            key = keys.get(file.path, file.path)
            latest[key] = max(latest.get(key, 0), file._publication_attempt)
        writers = Counter(keys.get(file.path, file.path) for file in pending)
        for file in appends:
            key = keys.get(file.path, file.path)
            if writers[key] > 1 or latest.get(key, 0) > file._snapshot_at:
                raise ValueError(
                    f"transactional append requires a single writer for {file.path!r}"
                )

    def finalize(self):
        self._run_scalar(self.finalize_many, [self])

    def _label_publication_error(self, error, index):
        _oserror(error, self.path, index=index)
        if isinstance(error, OSError):
            error.filename = self.path

    @staticmethod
    def finalize_many(files):
        files = list(files)
        if files:
            fs = files[0].fs
            for file in files:
                file._check_process()
                if file.fs is not fs:
                    raise ValueError("staged files must share a filesystem")
            history = fs.transaction.files if fs._intrans else files
            _DeferredWriteFile._check_writers(files, history)
        _DeferredWriteFile._publish_prepared(files)

    @staticmethod
    def _record_publication(files):
        # A failed batch can publish any member. Keep cleanup ownership
        # separate from this conservative record of attempted publication.
        fs = files[0].fs
        if fs._intrans:
            # A parent alias may disappear before transaction completion.
            # Remember conflicts while both paths still resolve.
            publishing = set(files)
            appends = [
                file
                for file in fs.transaction.files
                if file._snapshot_at
                and file._pending_publication
                and file not in publishing
            ]
            if appends:
                paths = list(dict.fromkeys(file.path for file in files + appends))
                keys = fs._transaction_entry_keys(paths) if len(paths) > 1 else {}
                targets = {keys.get(file.path, file.path) for file in files}
                for file in appends:
                    if keys.get(file.path, file.path) in targets:
                        file._stale_append = True
        attempt = next(_DeferredWriteFile._events)
        for file in files:
            file._publication_attempt = attempt

    @staticmethod
    def _publish_prepared(files):
        pending = [
            (index, file) for index, file in enumerate(files) if not file._committed
        ]
        if not pending:
            return
        for _, file in pending:
            file._check_process()
            if not file._published and not file._prepared:
                raise ValueError("staged file is not prepared")
        fs = pending[0][1].fs
        if any(file.fs is not fs for _, file in pending):
            raise ValueError("staged files must share a filesystem")
        with fs._cache_mutation(
            (file.path for _, file in pending if not file._published),
            namespace=True,
            follow_final=False,
        ):
            if pending[0][1]._local_stage is not None:
                for index, file in pending:
                    if not file._published:
                        _DeferredWriteFile._record_publication([file])
                        try:
                            file._local_stage.publish(file._spool)
                        except (OSError, NotImplementedError) as error:
                            file._label_publication_error(error, index)
                            raise
                        file._published = True
                    file.discard()
                return
            # Preserve input order and vectorize contiguous overwriting renames.
            # LINK publishes a staged exclusive create atomically without replacing
            # an existing destination, including a dangling symlink.
            for (published, exclusive), run in groupby(
                pending, key=lambda item: (item[1]._published, "x" in item[1].mode)
            ):
                if published:
                    _DeferredWriteFile.discard_many(file for _, file in run)
                elif exclusive:
                    for index, file in run:
                        _DeferredWriteFile._record_publication([file])
                        try:
                            fs._client.hardlink(
                                fs._native_path(file.temp_path),
                                fs._native_path(file.path),
                            )
                        except (OSError, NotImplementedError) as error:
                            file._label_publication_error(error, index)
                            raise
                        file._published = True
                        file._closed = True
                        file.discard()  # unlink only our staging name and close spool
                else:
                    batch = list(run)
                    _DeferredWriteFile._record_publication([file for _, file in batch])
                    try:
                        fs._client.rename_many(
                            [
                                (
                                    fs._native_path(file.temp_path),
                                    fs._native_path(file.path),
                                )
                                for _, file in batch
                            ]
                        )
                    except (OSError, NotImplementedError) as error:
                        position = getattr(error, "index", None)
                        if type(position) is int and 0 <= position < len(batch):
                            index, file = batch[position]
                            file._label_publication_error(error, index)
                        raise
                    # Record every acknowledged publication before cleanup
                    # that may fail and be retried.
                    for _, file in batch:
                        file._published = True
                        file._closed = True
                        file._prepared = False
                        file._stage_owned = False
                    for _, file in batch:
                        file.discard()

    def commit(self):
        if self._committed:
            return
        self.prepare()
        self.finalize()

    def discard(self):
        # Revoke publication before either cleanup step can fail. Transaction
        # completion may retry cleanup but must never publish discarded bytes.
        self._discard_pending = True
        self._prepared = False
        inherited = self._pid != os.getpid()
        if inherited:
            # The parent still owns any remote stage. The rolled spool has
            # no pending buffered writes, so closing this copy is local.
            self._stage_owned = False
        primary = None
        try:
            # Close codecs while their private spool can still accept trailers.
            if inherited:
                # Detach the inherited spool before any codec finalization.
                # Do not invoke arbitrary third-party codecs in the child.
                stream = self._wrapper
                if isinstance(stream, _TextIOWrapper):
                    stream = stream.buffer
                if isinstance(stream, _OwnedStream) and stream._writer is not None:
                    stream._closed = True
                    stream._owner_close_pending = False
                    if stream._discard_codec is not None:
                        stream._discard_codec()
                    else:
                        stream._writer.owner = _DiscardedCodecOutput()
            else:
                self._finish_wrapper()
            if self._stage_owned:
                try:
                    self._run_scalar(self.fs.rm, self.temp_path)
                except FileNotFoundError:
                    pass
                self._stage_owned = False
        except BaseException as error:
            primary = error
            raise
        finally:
            self._closed = True
            self._wrapper = None
            try:
                self._spool.close()
            except BaseException as cleanup:
                if primary is not None:
                    raise primary from cleanup
                raise
        self._committed = True
        self._discard_pending = False
        self._staging_error = None

    @property
    def closed(self):
        return self._closed


class _VfsiTransaction(Transaction):
    """Stage writes, then publish ordered rename batches and exclusive links."""

    _started = False
    _pid = None

    def __init__(self, fs):
        super().__init__(fs)
        self._managed_writes = set()

    @contextmanager
    def _hold_managed_write(self):
        hold = object()
        try:
            self._managed_writes.add(hold)
            yield
        finally:
            self._managed_writes.discard(hold)

    def start(self):
        if self.fs is None:
            raise RuntimeError("transaction has already completed")
        # Enrollment ends during preparation, but the transaction remains
        # active until publication and cleanup finish.
        if self._started or self.fs._intrans:
            raise RuntimeError("a transaction is already active")
        super().start()
        self._pid = os.getpid()
        self._started = True

    def __exit__(self, exc_type, exc_value, traceback):
        try:
            return super().__exit__(exc_type, exc_value, traceback)
        except BaseException as cleanup:
            if exc_value is not None and exc_value is not cleanup:
                raise exc_value from cleanup
            raise

    def complete(self, commit=True):
        if self._managed_writes and self._pid == os.getpid():
            raise RuntimeError("cannot complete a transaction during a managed write")
        files = list(self.files)
        self.files.clear()
        fs = self.fs
        inherited = self._pid is not None and self._pid != os.getpid()
        # Enrollment ends before preparation; callbacks cannot enqueue writes
        # into the already-drained transaction.
        if fs is not None:
            fs._intrans = False
        try:
            if not commit:
                _DeferredWriteFile.discard_many(files)
                return
            prepared = []
            try:
                if inherited:
                    raise ConnectionError("transaction is unusable after fork")
                _DeferredWriteFile._check_writers(files, files)
                for file in files:
                    file.prepare()
                    prepared.append(file)
                _DeferredWriteFile._publish_prepared(prepared)
            except BaseException as error:
                try:
                    _DeferredWriteFile.discard_many(files)
                except BaseException as cleanup_error:
                    if cleanup_error is not error:
                        raise error from cleanup_error
                raise
        finally:
            if fs is not None:
                fs._intrans = False
                fs._transaction = None
                # This custom transaction bypasses AbstractFileSystem's normal
                # end_transaction path, so flush its deferred invalidations.
                invalidated = list(fs._invalidated_caches_in_transaction)
                fs._invalidated_caches_in_transaction.clear()
                if not inherited:
                    for path in invalidated:
                        fs.invalidate_cache(path)
            self.fs = None


class VfsiFileSystem(AbstractFileSystem):
    """An fsspec filesystem over a vectorized VFSI backend.

    Parameters
    ----------
    host: str
        Network filesystem server host (default 127.0.0.1).
    root: str
        Export-relative path prefix, e.g. ``"git/vnfs_tests"``. This is not a
        security boundary: server-side symlink resolution can leave the
        prefix. Use a server export rooted at the intended directory for
        isolation.
    backend: Protocol selected by the adapter, e.g. "nfs", "smb", or "dummy"
        ``dummy`` uses a local-directory implementation of the same vectorized
        API. ``smb`` connects to the SMB2/3 share named by ``share``.
    dummy_root: str or None
        Filesystem root for the dummy backend (a unique temp dir when None).
    block_size: int
        Default byte size for per-open read and opt-in write buffers.
    cache_type: str or None
        A cache registered by fsspec. ``"none"`` disables read buffering.
    cache_options: dict or None
        Default keyword arguments for the selected fsspec cache.
    write_buffering: bool
        Delay standard-mode writes until flush or close. Disabled by default.
    vectorized_buffering: bool
        Fan buffered OpenFiles reads and writes into bounded VFSI vectors.
    use_listings_cache: bool
        Cache directory listings when true. Disabled by default because NFS
        and SMB namespaces are commonly modified by other clients.
    listings_expiry_time: float or None
        Number of seconds a cached listing remains valid.
    max_paths: int or None
        Maximum number of directory paths retained by fsspec's ``DirCache``.
    read_all_max_total_bytes: int
        Byte budget for a read, including whole files, ranges, and decoded data.
        Batched reads share the budget across inputs.
    directory_max_entries: int
        Maximum entries materialized by one directory listing or tree walk.
    directory_max_path_bytes: int
        Maximum aggregate path bytes materialized by a listing or tree walk.
    walk_max_depth: int
        Maximum recursive depth materialized by a native tree walk.
    connection_pool_size: int
        Independent native sessions used to overlap operations from threads.
    """

    protocol = "vfsi"
    root_marker = "/"
    transaction_type = _VfsiTransaction
    _native_module = None
    _backend_options = None
    _stage_snapshot_write = None
    _observer_factory = None
    _supported_backends = frozenset({"nfs", "smb", "dummy"})
    _default_dir_mode = 0o755

    def __init__(
        self,
        host="127.0.0.1",
        root="",
        backend="nfs",
        dummy_root=None,
        auto_mkdir=False,
        compound_size_limit=None,
        minor_version=None,
        share=None,
        username="",
        password="",
        domain="",
        batch_size=128,
        max_batch_bytes=64 * 1024 * 1024,
        transfer_chunk_size=8 * 1024 * 1024,
        transaction_spool_threshold=8 * 1024 * 1024,
        block_size=1 * 1024 * 1024,
        cache_type="readahead",
        cache_options=None,
        write_buffering=False,
        vectorized_buffering=True,
        connect_timeout=10.0,
        request_timeout=5.0,
        auto_reconnect=True,
        use_listings_cache=False,
        listings_expiry_time=None,
        max_paths=None,
        read_all_max_total_bytes=16 * 1024 * 1024,
        directory_max_entries=100_000,
        directory_max_path_bytes=16 * 1024 * 1024,
        walk_max_depth=128,
        auth=None,
        service_principal=None,
        connection_pool_size=1,
        cache_dir=None,
        cache_max_bytes=None,
        cache_block_size=4096,
        cache_consistency="close_to_open",
        cache_engine="python",
        cache_memory_bytes=64 << 20,
        _mount_config=None,
        **kwargs,
    ):
        if backend not in self._supported_backends:
            choices = ", ".join(repr(name) for name in sorted(self._supported_backends))
            raise ValueError(f"backend must be one of {choices}")
        native_module = type(self)._native_module
        if native_module is None:
            raise TypeError(
                "VfsiFileSystem is a backend base class; install and use "
                "a protocol adapter such as nfs4fs or vsmbfs"
            )
        if backend != "dummy" and not host:
            raise ValueError("host must not be empty for network backends")
        if compound_size_limit is not None and compound_size_limit <= 0:
            raise ValueError("compound_size_limit must be a positive integer")
        if minor_version not in (None, 1, 2):
            raise ValueError("minor_version must be 1, 2, or None")
        if auth is None and backend == "nfs":
            raise ValueError(
                "auth must be explicitly set to 'auth_sys', 'krb5', or 'krb5i'"
            )
        if auth is not None and auth not in ("auth_sys", "krb5", "krb5i"):
            raise ValueError("auth must be 'auth_sys', 'krb5', or 'krb5i'")
        if auth is None:
            auth = "auth_sys"
        if backend != "nfs" and (auth != "auth_sys" or service_principal is not None):
            raise ValueError("secure authentication options are NFS-only")
        if service_principal is not None and not isinstance(service_principal, str):
            raise TypeError("service_principal must be a string or None")
        if service_principal is not None and auth == "auth_sys":
            raise ValueError("service_principal requires auth='krb5' or 'krb5i'")
        for name, value in (
            ("batch_size", batch_size),
            ("max_batch_bytes", max_batch_bytes),
            ("transfer_chunk_size", transfer_chunk_size),
            ("transaction_spool_threshold", transaction_spool_threshold),
            ("block_size", block_size),
            ("connection_pool_size", connection_pool_size),
        ):
            if not isinstance(value, int) or isinstance(value, bool) or value <= 0:
                raise ValueError(f"{name} must be a positive integer")
        for name, value in (
            ("read_all_max_total_bytes", read_all_max_total_bytes),
            ("directory_max_entries", directory_max_entries),
            ("directory_max_path_bytes", directory_max_path_bytes),
            ("walk_max_depth", walk_max_depth),
        ):
            if not isinstance(value, int) or isinstance(value, bool) or value < 0:
                raise ValueError(f"{name} must be a non-negative integer")
        if cache_type not in caches:
            choices = sorted(str(name) for name in caches if name is not None)
            raise ValueError(f"cache_type must be one of {choices}")
        if cache_options is not None and not isinstance(cache_options, dict):
            raise TypeError("cache_options must be a dict or None")
        for name, value in (
            ("connect_timeout", connect_timeout),
            ("request_timeout", request_timeout),
        ):
            if (
                not isinstance(value, (int, float))
                or isinstance(value, bool)
                or not math.isfinite(value)
                or value <= 0
            ):
                raise ValueError(f"{name} must be a positive number")
        root = "" if root is None else str(root)
        root_parts = [part for part in root.split("/") if part]
        if any(part in {".", ".."} for part in root_parts):
            raise ValueError("root must not contain '.' or '..' components")
        super().__init__(
            use_listings_cache=use_listings_cache,
            listings_expiry_time=listings_expiry_time,
            max_paths=max_paths,
            **kwargs,
        )
        self.host = host
        self.backend = backend
        if self.protocol in ("nfs4", "vfsi", "vsmbfs"):
            parent = type(self)._parent
            filesystem = weakref.ref(self)

            def checked_parent(path):
                # fsspec computes all parents before its first automatic
                # mkdir, including on the first lazy plugin import.
                if isinstance(path, _AuthorityPath):
                    path = filesystem()._checked_strip_protocol(path)
                return parent(path)

            self._parent = checked_parent
        # Like LocalFileSystem: write-mode operations create missing parent
        # directories only when auto_mkdir is set.
        self.auto_mkdir = auto_mkdir
        # Per-compound payload cap (bytes) for merged path I/O; None uses the
        # native default (1 MiB).
        self.compound_size_limit = compound_size_limit
        # None negotiates the highest supported version; 1 or 2 pins it.
        self.minor_version = minor_version
        self.share = share
        self.username = username
        self.domain = domain
        self.auth = auth
        self.service_principal = service_principal
        self.connection_pool_size = connection_pool_size
        self.batch_size = batch_size
        self.max_batch_bytes = max_batch_bytes
        self.transfer_chunk_size = transfer_chunk_size
        self.transaction_spool_threshold = transaction_spool_threshold
        self.block_size = block_size
        self.cache_type = cache_type
        self.cache_options = dict(cache_options or {})
        self.write_buffering = bool(write_buffering)
        self.vectorized_buffering = bool(vectorized_buffering)
        self.connect_timeout = float(connect_timeout)
        self.request_timeout = float(request_timeout)
        self.auto_reconnect = bool(auto_reconnect)
        self.read_all_max_total_bytes = read_all_max_total_bytes
        self.directory_max_entries = directory_max_entries
        self.directory_max_path_bytes = directory_max_path_bytes
        self.walk_max_depth = walk_max_depth
        self._root = root.strip("/")
        factory_args = (
            host,
            backend,
            dummy_root if backend == "dummy" else None,
            compound_size_limit,
            minor_version,
            share,
            username,
            password,
            domain,
            self.connect_timeout,
            self.request_timeout,
            self.read_all_max_total_bytes,
            self.directory_max_entries,
            self.directory_max_path_bytes,
            self.walk_max_depth,
            self.auth,
            self.service_principal,
        )
        if self._backend_options is not None:
            if _mount_config is not None or backend in ("nfs", "smb", "dummy"):
                raise ValueError("unexpected extension options")
            factory_args += (None, self.auto_reconnect, self._backend_options)
        disable_native_recovery = backend in ("nfs", "smb") and not self.auto_reconnect
        if _mount_config is not None or disable_native_recovery:
            factory_args += (_mount_config,)
        if disable_native_recovery:
            if (
                "auto_reconnect"
                not in inspect.signature(native_module.NfsClient).parameters
            ):
                adapter = "nfs4fs" if backend == "nfs" else "vsmb"
                raise ImportError(
                    "auto_reconnect=False requires a native adapter with recovery "
                    f"control; upgrade {adapter} alongside vfsi-fsspec"
                )
            factory_args += (False,)
        try:
            bounded_reads = (
                "max_total_bytes"
                in inspect.signature(native_module.NfsClient.read_all_many).parameters
            )
        except (AttributeError, TypeError, ValueError):
            bounded_reads = False
        if not bounded_reads:
            raise ImportError(
                "bounded vector reads require a compatible native adapter; "
                "upgrade nfs4fs or vsmbfs alongside vfsi-fsspec"
            )
        try:
            self._native_has_create_permissions = (
                "permissions"
                in inspect.signature(native_module.NfsClient.open).parameters
            )
        except (AttributeError, TypeError, ValueError):
            self._native_has_create_permissions = False
        try:
            self._native_has_listdir_follow_final = (
                backend == "dummy"
                and "follow_final"
                in inspect.signature(native_module.NfsClient.listdir).parameters
            )
        except (AttributeError, TypeError, ValueError):
            self._native_has_listdir_follow_final = False
        self._nonblocking_download = backend == "dummy" and hasattr(
            native_module.NfsClient, "_open_nonblocking"
        )
        self._nonblocking_reopen_many = backend == "dummy" and hasattr(
            native_module.NfsClient, "_open_many_nonblocking"
        )
        self._nonblocking_upload = backend == "dummy" and hasattr(
            native_module.NfsClient, "_open_nonblocking_write"
        )
        self._native_has_casefold_probe = backend in ("dummy", "nfs") and hasattr(
            native_module.NfsClient, "_directory_ignores_case"
        )
        self._native_has_empty_dir_probe = backend == "nfs" and hasattr(
            native_module.NfsClient, "_directory_is_empty"
        )
        self._native_has_typed_remove = backend == "dummy" and hasattr(
            native_module.NfsClient, "_remove_many_typed"
        )
        if cache_engine not in ("auto", "python", "native"):
            raise ValueError("cache_engine must be auto, python or native")
        if type(cache_memory_bytes) is not int or not 0 < cache_memory_bytes < 1 << 64:
            raise ValueError("cache_memory_bytes must be a positive uint64")
        available = backend == "nfs" and hasattr(native_module, "NativeMemoryCache")
        if cache_engine == "native" and not available:
            raise ValueError(
                "native buffering requires direct NFS on Linux with matching bindings"
            )
        self.cache_engine = (
            "native" if available and cache_engine != "python" else "python"
        )
        self.cache_memory_bytes = cache_memory_bytes
        self._memory_cache = (
            native_module.NativeMemoryCache(cache_memory_bytes)
            if self.cache_engine == "native"
            else None
        )
        if self._memory_cache is not None and use_listings_cache:
            self.dircache = _NativeListings(self._memory_cache, self.dircache)
        self._cache_alignment = cache_block_size if cache_dir is not None else 1
        self._read_cache = None
        if cache_dir is not None or cache_max_bytes is not None:
            if backend != "nfs" or not hasattr(native_module, "NativeReadCache"):
                raise ValueError("native data cache requires direct NFS on Linux")
            if (
                cache_dir is None
                or cache_max_bytes is None
                or cache_consistency != "close_to_open"
            ):
                raise ValueError(
                    "provide cache_dir and cache_max_bytes with close_to_open consistency"
                )
            self._read_cache = native_module.NativeReadCache(
                cache_dir, cache_max_bytes, cache_block_size
            )
        self._client = _ClientPool(
            native_module,
            factory_args,
            size=self.connection_pool_size,
            read_cache=self._read_cache,
            observer_factory=self._observer_factory,
            auto_reconnect=self.auto_reconnect,
        )
        self._mount_identity_domain = getattr(
            _mount_config, "_local_identity_domain", None
        )
        self._reset_cache_locks()
        self._dircache_generation = self._client.generation
        self._dircache_epoch = 0
        self._dircache_fill_generation = 0
        self._persistent_cache_refs = []
        self._client._filesystem_ref = weakref.ref(self)

    def buffer_stats(self):
        """Return native per-open window and grouped prefetch counters."""
        return self._memory_cache.stats() if self._memory_cache is not None else {}

    def data_cache_stats(self):
        """Return native sparse cache counters, or an empty dict when disabled."""
        return self._read_cache.stats() if self._read_cache is not None else {}

    def clear_data_cache(self, path=None):
        """Evict native data separately from listings and Python file buffers."""
        if self._read_cache is None:
            return
        if path is not None:
            try:
                identity = _handle_identity(
                    self._client.stat(
                        self._native_path(self._checked_strip_protocol(path))
                    )
                )
            except OSError:
                identity = None
            if identity is not None:
                self._read_cache.evict(*identity)
                return
        self._read_cache.clear()

    def _reset_cache_locks(self):
        self._dircache_lock = threading.RLock()
        self._persistent_cache_lock = threading.RLock()

    def _check_read_allocation(self, requested, path=None):
        """Bound every public operation that returns newly allocated bytes."""
        requested = max(0, int(requested))
        if requested > self.read_all_max_total_bytes:
            raise _allocation_error(path, requested, self.read_all_max_total_bytes)

    def _stream_read_size(self):
        """Bound one streaming buffer without imposing an aggregate file cap."""
        return max(1, min(self.transfer_chunk_size, self.read_all_max_total_bytes))

    @property
    def closed(self):
        """Whether this filesystem is closed to new I/O."""
        return self._client.closed

    def close(self):
        """Release the native connection and evict this cached instance."""
        self._client._check_session_transition()
        with self._dircache_lock:
            self._dircache_epoch += 1
            self.dircache.clear()
        try:
            if not self._client.closed or self._client._closing_clients:
                self._client.shutdown()
        finally:
            if self._client.closed:
                self._read_cache = None
            # _ClientPool.shutdown() invalidates the pool before releasing
            # native sessions. If cleanup then raises, this object is still
            # unusable and must not remain available from fsspec's cache.
            token = getattr(self, "_fs_token_", None)
            cache = type(self)._cache
            if token is not None and cache.get(token) is self:
                cache.pop(token, None)

    def __enter__(self):
        if self.closed:
            raise ValueError("filesystem is closed")
        return self

    def __exit__(self, exc_type, exc_value, traceback):
        _close_reader_on_exit(self, exc_type, exc_value, traceback)

    def start_transaction(self):
        """Begin a write transaction outside a context manager."""
        transaction = self.transaction
        transaction.start()
        return transaction

    def open(
        self,
        path,
        mode="rb",
        block_size=None,
        cache_options=None,
        compression=None,
        **kwargs,
    ):
        # Normalize before compression inference or native setup.
        path = self._checked_strip_protocol(path)
        return _open_with_wrappers(
            self,
            super().open,
            path,
            mode,
            compression=compression,
            block_size=block_size,
            cache_options=cache_options,
            **kwargs,
        )

    @classmethod
    def _directory_operand(cls, path):
        """Check for a trailing slash before normalization removes it."""
        # Plain filenames containing %2F stay literal. Only registered URLs
        # decode percent escapes, and only the final escape can yield a slash.
        return path.endswith("/") or (
            path.endswith(("%2F", "%2f")) and cls._decode_path(path).endswith("/")
        )

    def _strip_pattern(self, path, *, explicit_glob=False):
        # fsspec uses the trailing separator to select directories only.
        # Preserve that distinction until glob sees the normalized pattern.
        path = _path_string(path)
        internal = self._checked_strip_protocol(path)
        if (
            isinstance(path, str)
            and internal != "/"
            and self._directory_operand(path)
            and (explicit_glob or has_magic(internal))
        ):
            return internal + "/"
        return internal

    def glob(self, path, *args, **kwargs):
        return super().glob(
            self._strip_pattern(path, explicit_glob=True), *args, **kwargs
        )

    def expand_path(
        self, path, recursive=False, maxdepth=None, assume_literal=False, **kwargs
    ):
        return _expand_paths(
            self,
            self._checked_strip_protocol if assume_literal else self._strip_pattern,
            path,
            recursive,
            maxdepth,
            assume_literal,
            **kwargs,
        )

    def smb_dialect(self):
        """Return the negotiated SMB dialect revision, or ``None``."""
        return self._client.smb_dialect()

    # -- path handling -----------------------------------------------------

    @classmethod
    def _get_kwargs_from_urls(cls, urlpath):
        host = cls._url_authority(urlpath)
        return {"host": host} if host is not None else {}

    @classmethod
    def _url_authority(cls, urlpath):
        """Extract a server from ``nfs4://server/path`` style URLs.

        Credentials remain explicit constructor options so they do not leak
        through logs, tracebacks, or copied URLs. A port is retained for SMB,
        whose native backend accepts ``host:port``.
        """
        if type(urlpath) is str and ":" not in urlpath:
            return None
        urlpath = _path_string(urlpath)
        if not isinstance(urlpath, str):
            return None
        protos = (cls.protocol,) if isinstance(cls.protocol, str) else cls.protocol
        scheme, separator, _ = urlpath.partition(":")
        if not separator or scheme.lower() not in protos:
            return None
        parsed = _split_protocol_url(urlpath)
        if not parsed.netloc:
            return None
        if parsed.username is not None or parsed.password is not None:
            raise ValueError("credentials in VFSI URLs are not supported")
        host = parsed.hostname
        if host is None:
            raise ValueError("explicit URL authority must include a hostname")
        address, _, scope = host.partition("%")
        if ":" in address and len(scope) > 2 and scope.startswith("25"):
            host = address + "%" + unquote(scope[2:], errors="surrogateescape")
        if parsed.port is not None:
            host = f"[{host}]:{parsed.port}" if ":" in host else f"{host}:{parsed.port}"
        return host

    @classmethod
    def _strip_protocol(cls, path):
        if (
            type(path) is str
            and path.startswith("/")
            and not path.endswith("/")
            and "//" not in path
            and "/." not in path
        ):
            return path
        if isinstance(path, list):
            return [cls._strip_protocol(p) for p in path]
        path = _path_string(path)
        if not isinstance(path, str):
            path = str(path)
        return posixpath.normpath(cls._decode_path(path)).rstrip("/") or cls.root_marker

    @classmethod
    def _decode_path(cls, path):
        """Decode a protocol path without collapsing symlink target components."""
        scheme, separator, tail = path.partition(":")
        if separator:
            protos = (cls.protocol,) if isinstance(cls.protocol, str) else cls.protocol
            if scheme.lower() in protos:
                parsed = _split_protocol_url(path)
                if parsed.netloc:
                    path = parsed.path
                else:
                    # Preserve literal ? and # in filenames without a server.
                    # Only the slashes immediately after the scheme introduce
                    # an authority. Later :// sequences belong to the path.
                    path = tail.removeprefix("//")
                # Unix filenames may contain bytes that are not valid UTF-8.
                path = unquote(path, errors="surrogateescape")
        # Export paths have one root separator, even for a double slash.
        return "/" + path.lstrip("/")

    @classmethod
    def _parent(cls, path):
        parent = super()._parent(path)
        if isinstance(path, _AuthorityPath):
            return _AuthorityPath(parent, path.authority)
        return parent

    def _checked_strip_protocol(self, path):
        """Normalize an instance path without silently changing its server."""
        # Plain paths have no authority. Keep str subclasses on the full
        # path because they may carry an authority separately.
        if type(path) is str and ":" not in path:
            return type(self)._strip_protocol(path)
        if isinstance(path, list):
            return [self._checked_strip_protocol(item) for item in path]
        path = _path_string(path)
        self._check_authority(path)
        return type(self)._strip_protocol(path)

    def _check_authority(self, path):
        if isinstance(path, str):
            requested_host = (
                path.authority
                if isinstance(path, _AuthorityPath)
                else type(self)._url_authority(path)
            )
            if requested_host is not None and not _same_host(requested_host, self.host):
                raise ValueError(
                    f"URL authority {requested_host!r} does not match "
                    f"filesystem host {self.host!r}"
                )

    def unstrip_protocol(self, name):
        """Format an internal path as a URL that resolves to the same file."""
        name = _path_string(name)
        scheme, separator, _ = name.partition(":")
        protos = (self.protocol,) if isinstance(self.protocol, str) else self.protocol
        if separator and scheme.lower() in protos:
            return name
        return self._fullpath(self._strip_protocol(name))

    def _native_path(self, internal):
        """Internal ('/a/b') -> root-prefixed path for the native client."""
        if self._root:
            if internal == "/":
                return "/" + self._root
            return "/" + self._root + internal
        return internal

    def _internalize(self, native):
        """Root-prefixed native path -> internal ('/a/b')."""
        if self._root:
            prefix = "/" + self._root
            if native == prefix:
                return "/"
            if native.startswith(prefix + "/"):
                return native[len(prefix) :]
        return native

    def _fullpath(self, internal):
        """Internal ('/a/b') -> a full path for this registered protocol."""
        protocol = self.protocol if isinstance(self.protocol, str) else self.protocol[0]
        # Escape percent first, then protect literal fsspec chain separators
        # so opening a metadata URL cannot silently truncate the filename.
        return protocol + "://" + internal.replace("%", "%25").replace("::", "%3A%3A")

    # -- directory listing cache -----------------------------------------

    def _sync_dircache_generation(self):
        """Reject closed clients and discard cache state after reconnects."""
        self._client.ensure_ready()
        generation = self._client.generation
        with self._dircache_lock:
            if generation != self._dircache_generation:
                self._dircache_epoch += 1
                self.dircache.clear()
                self._dircache_generation = generation

    def _dircache_epoch_snapshot(self):
        """Return an epoch that a native listing must match before caching."""
        self._sync_dircache_generation()
        with self._dircache_lock:
            return self._dircache_epoch

    @staticmethod
    def _copy_listing(infos):
        """Keep callers from mutating dictionaries retained in ``DirCache``."""
        return [dict(info) for info in infos]

    def _cached_listing(self, internal):
        self._sync_dircache_generation()
        with self._dircache_lock:
            try:
                infos = self.dircache[internal]
            except KeyError:
                return None
            return self._copy_listing(infos)

    def _store_listing(self, internal, infos, fill_epoch):
        # A native operation may have reconnected transparently. Clear cache
        # entries from the old session before retaining its fresh result.
        self._sync_dircache_generation()
        if not self.dircache.use_listings_cache:
            return False
        stored = self._copy_listing(infos)
        with self._dircache_lock:
            if fill_epoch != self._dircache_epoch:
                return False
            self.dircache[internal] = stored
            self._dircache_fill_generation += 1
            return True

    def _canonical_namespace_paths(
        self,
        paths,
        *,
        follow_final=False,
        directory_ids=None,
        dependencies=None,
        leaf_identities=None,
    ):
        """Resolve namespace paths in bounded waves, optionally recording dependencies."""
        root = "/" + self._root
        mapped = {}
        known = {}
        targets = {}
        try:
            pending = [
                (path, native, native if follow_final else posixpath.dirname(native))
                for path in paths
                for native in (self._native_path(path),)
            ]
            for _ in range(40):
                prefixes_by_path = []
                missing = {}
                for _, _, parent in pending:
                    components = parent.strip("/").split("/") if parent != "/" else []
                    prefixes = [
                        "/" + "/".join(components[:i])
                        for i in range(1, len(components) + 1)
                    ]
                    prefixes_by_path.append(prefixes)
                    missing.update(
                        (prefix, None) for prefix in prefixes if prefix not in known
                    )
                missing = list(missing)
                for batch in _bounded_batches(
                    [len(os.fsencode(prefix)) for prefix in missing],
                    self.batch_size,
                    self.max_batch_bytes,
                ):
                    selected = [missing[index] for index in batch]
                    attrs, errors = self._client.lstat_many(selected)
                    if any(
                        _errno(code) not in (errno.ENOENT, errno.ENOTDIR)
                        for code in errors.values()
                    ):
                        return {}, True
                    known.update(zip(selected, attrs))
                unresolved = []
                for (path, native, parent), prefixes in zip(pending, prefixes_by_path):
                    link = next(
                        (
                            prefix
                            for prefix in prefixes
                            if known[prefix] is not None
                            and known[prefix]["type"] == "symlink"
                        ),
                        None,
                    )
                    visited = prefixes
                    if link is not None:
                        if link not in targets:
                            checked_directories = []
                            target = self._client.readlink(link)
                            parts = target.split("/")
                            if ".." in parts:
                                last_parent = len(parts) - 1 - parts[::-1].index("..")
                                resolved = (
                                    "/"
                                    if target.startswith("/")
                                    else posixpath.dirname(link)
                                )
                                # Before removing a parent step, prove every
                                # intervening name is an ordinary directory.
                                for part in parts[: last_parent + 1]:
                                    if part == "..":
                                        resolved = posixpath.dirname(resolved)
                                    elif part not in ("", "."):
                                        resolved = posixpath.join(resolved, part)
                                        if resolved not in known:
                                            known[resolved] = self._client.lstat(
                                                resolved
                                            )
                                        attrs = known[resolved]
                                        if (
                                            attrs is None
                                            or attrs["type"] != "directory"
                                        ):
                                            return {}, True
                                        checked_directories.append(resolved)
                                target = posixpath.join(
                                    resolved, *parts[last_parent + 1 :]
                                )
                            targets[link] = target, checked_directories
                        suffix = parent[len(link) :].lstrip("/")
                        target, checked_directories = targets[link]
                        if follow_final and not suffix and target.endswith(("/", "/.")):
                            # A grouped reader needs a regular file. Normalizing
                            # away the directory requirement can admit a writer
                            # that will create a file the reader cannot open.
                            return {}, True
                        parent = posixpath.normpath(
                            posixpath.join(posixpath.dirname(link), target, suffix)
                        )
                        unresolved.append((path, native, parent))
                        if dependencies is not None:
                            visited = (
                                prefixes[: prefixes.index(link) + 1]
                                + checked_directories
                            )
                    if dependencies is not None:
                        entries = dependencies.setdefault(path, {})
                        for prefix in visited:
                            attrs = known[prefix]
                            if (
                                attrs is not None
                                and attrs["type"] in ("symlink", "directory")
                                and (
                                    not self._root
                                    or prefix == root
                                    or prefix.startswith(root + "/")
                                )
                            ):
                                # Alternate spellings can resolve to the same entry.
                                entries[self._internalize(prefix)] = _handle_identity(
                                    attrs
                                )
                    if link is not None:
                        continue
                    canonical = posixpath.normpath(
                        parent
                        if follow_final
                        else posixpath.join(parent, posixpath.basename(native))
                    )
                    if (
                        self._root
                        and canonical != root
                        and not canonical.startswith(root + "/")
                    ):
                        # A server symlink can leave the configured view. Such
                        # names cannot be represented safely as internal paths.
                        return {}, True
                    mapped[path] = self._internalize(canonical)
                    if leaf_identities is not None and canonical in known:
                        attrs = known[canonical]
                        if attrs is None:
                            leaf_identities[path] = None
                        elif (identity := _handle_identity(attrs)) is not None:
                            leaf_identities[path] = identity
                pending = unresolved
                if not pending:
                    if directory_ids is not None:
                        directory_ids.update(
                            (self._internalize(path), _handle_identity(attrs))
                            for path, attrs in known.items()
                            if attrs is not None
                            and attrs["type"] == "directory"
                            and (
                                not self._root
                                or path == root
                                or path.startswith(root + "/")
                            )
                        )
                    return mapped, False
        except (OSError, NotImplementedError, ValueError):
            # Cache maintenance must not hide the mutation's actual outcome.
            return {}, True
        return {}, True  # Too many symlinks, including cycles: evict conservatively.

    def _canonical_entry_keys(self, paths, *, ignores_case, follow_final=False):
        """Identify directory entries by their anchored parent and full suffix."""
        directories = {"/": None}
        canonical, uncertain = self._canonical_namespace_paths(
            paths, follow_final=follow_final, directory_ids=directories
        )
        if uncertain:
            return None

        keys = {}
        equivalents = {}
        fold_name = partial(_casefold_copy_name, linux=self.backend == "dummy")
        for path in paths:
            parent, name = posixpath.split(canonical[path])
            suffix = [name]
            while parent not in directories:
                # A new directory inherits its containing directory's policy.
                parent, name = posixpath.split(parent)
                suffix.append(name)
            suffix = tuple(reversed(suffix))
            anchor = directories[parent] or parent
            keys[path] = (anchor, suffix)
            if self._native_has_casefold_probe:
                folded = tuple(map(fold_name, suffix))
                equivalents.setdefault((anchor, folded), []).append(
                    (path, parent, suffix)
                )

        directory_casefold = {}
        for key, entries in equivalents.items():
            if len({suffix for _, _, suffix in entries}) < 2:
                continue
            for path, parent, _ in entries:
                if parent not in directory_casefold:
                    directory_casefold[parent] = ignores_case(parent, path)
                if directory_casefold[parent]:
                    keys[path] = key
        return keys

    def _transaction_entry_keys(self, paths):
        def ignores_case(parent, _path):
            try:
                return self._client._directory_ignores_case(self._native_path(parent))
            except NotImplementedError:
                if self.backend == "nfs":
                    raise
                return False
            except OSError as error:
                if self.backend == "nfs" or error.errno not in (
                    errno.ENOTTY,
                    errno.EOPNOTSUPP,
                ):
                    raise
                return False

        keys = self._canonical_entry_keys(paths, ignores_case=ignores_case)
        if keys is None:
            raise ValueError("cannot resolve transaction destination aliases")
        return keys

    def _evict_dircache(
        self, subtrees=(), exact=(), identities=(), uncertain=False, namespace=False
    ):
        """Evict many cache keys atomically with one generation bump/scan."""
        subtrees = set(subtrees)
        exact = set(exact)
        with self._dircache_lock:
            self._dircache_epoch += 1
            # SMB may resolve different spellings to the same directory.
            # The client cannot match all server-side aliases lexically.
            if "/" in subtrees or (namespace and self.backend == "smb"):
                self.dircache.clear()
                return
            if not subtrees and not identities and not uncertain:
                for key in exact:
                    self.dircache.pop(key, None)
                return
            keys = list(self.dircache)
            canonical = {}
            dependencies = {}
            if namespace and keys:
                probes = {posixpath.join(key, ".vfsi-cache-entry"): key for key in keys}
                visited = {}
                resolved, unknown = self._canonical_namespace_paths(
                    probes, dependencies=visited
                )
                if unknown:
                    self.dircache.clear()
                    return
                canonical = {
                    key: posixpath.dirname(resolved[probe])
                    for probe, key in probes.items()
                }
                dependencies = {
                    probes[probe]: entries for probe, entries in visited.items()
                }
            for key in keys:
                if identities or uncertain:
                    infos = self.dircache.get(key, ())
                    if any(
                        uncertain or _handle_identity(info) in identities
                        for info in infos
                    ):
                        exact.add(key)
                entries = dependencies.get(key, {})
                in_subtree = False
                for candidate in {key, canonical.get(key, key), *entries}:
                    while candidate != "/":
                        if candidate in subtrees:
                            in_subtree = True
                            break
                        candidate = posixpath.dirname(candidate.rstrip("/")) or "/"
                if (
                    key in exact
                    or canonical.get(key) in exact
                    or in_subtree
                    or any(identity in identities for identity in entries.values())
                ):
                    self.dircache.pop(key, None)

    def _register_persistent_cache(self, cache_fs, invalidator):
        """Register a cache wrapper for same-client mutation notifications."""
        with self._persistent_cache_lock:
            retained = []
            found = False
            for cache_ref, callback in self._persistent_cache_refs:
                cache = cache_ref()
                if cache is None:
                    continue
                retained.append((cache_ref, callback))
                if cache is cache_fs:
                    found = True
            if not found:
                retained.append((weakref.ref(cache_fs), invalidator))
            self._persistent_cache_refs = retained

    def _invalidate_persistent_caches(
        self,
        paths,
        subtrees=False,
        descriptors=None,
        evict_listings=True,
        *,
        follow_final=True,
        resolve_final_links=False,
    ):
        """Invalidate affected paths and every cached alias of their objects."""
        internals = {self._checked_strip_protocol(path) for path in paths}
        if not internals:
            return set(), False
        with self._persistent_cache_lock:
            retained = []
            registered = []
            for cache_ref, invalidator in self._persistent_cache_refs:
                cache = cache_ref()
                if cache is None:
                    continue
                retained.append((cache_ref, invalidator))
                registered.append((cache, invalidator))
            self._persistent_cache_refs = retained
        with self._dircache_lock:
            has_listings = bool(self.dircache)
        if not registered and not has_listings:
            return set(), False
        uncertain = False
        try:
            if descriptors is not None:
                attrs = self._client.fstat_many(descriptors)
                errors = {}
            else:
                stat = (
                    self._client.stat_many if follow_final else self._client.lstat_many
                )
                attrs, errors = stat([self._native_path(path) for path in internals])
                # Before a namespace mutation, only links and directories
                # need a full leaf resolution in addition to inode matching.
                resolve_final_links = resolve_final_links or (
                    subtrees
                    and not follow_final
                    and any(
                        attr is not None and attr["type"] in ("directory", "symlink")
                        for attr in attrs
                    )
                )
            identities = {
                identity
                for attr in attrs
                if attr is not None
                if (identity := _handle_identity(attr)) is not None
            }
            uncertain = any(
                attr is not None and _handle_identity(attr) is None for attr in attrs
            ) or any(
                _errno(code) not in (errno.ENOENT, errno.ENOTDIR)
                for code in errors.values()
            )
        except OSError:
            # Metadata permissions/availability must not prevent a permitted
            # write. Conservatively discard cached generations in this case.
            identities = set()
            uncertain = True
        if evict_listings and has_listings:
            self._evict_dircache(identities=identities, uncertain=uncertain)
        for cache, invalidator in registered:
            invalidator(
                cache,
                internals,
                subtrees=subtrees,
                identities=identities,
                uncertain=uncertain,
                resolve_final_links=resolve_final_links,
            )
        return identities, uncertain

    def invalidate_cache(self, path=None):
        """Discard a cached listing and all cached descendants.

        This follows fsspec's public contract for ``path`` while still calling
        the base method so invalidations are replayed after transactions.
        """
        internal = None if path is None else self._checked_strip_protocol(path)
        self._evict_dircache(subtrees={"/" if internal is None else internal})
        super().invalidate_cache(internal)

    def _invalidate_parent_listing(self, path):
        """Discard only the listing containing ``path``."""
        internal = self._checked_strip_protocol(path)
        parent = posixpath.dirname(internal.rstrip("/")) or "/"
        self._evict_dircache(exact={parent})
        # Preserve fsspec's deferred transaction invalidation behavior. Its
        # public invalidation is broader when replayed, which is conservative.
        super().invalidate_cache(parent)

    @contextmanager
    def _cache_mutation(
        self, paths, *, descriptors=None, namespace=False, follow_final=True
    ):
        """Invalidate before mutation and retire any fills made during it."""
        paths = list(paths)
        if not paths:
            yield
            return
        # Include listings completed while the initial invalidation is
        # returning, before the mutation has reached the backend.
        with self._dircache_lock:
            fill_generation = self._dircache_fill_generation
        if namespace:
            self._invalidate_namespace(paths, follow_final=follow_final)
        else:
            self._invalidate_persistent_caches(paths, descriptors=descriptors)
            for path in paths:
                self._invalidate_parent_listing(path)
        primary = None
        try:
            yield
        except BaseException as error:
            primary = error
            raise
        finally:
            try:
                try:
                    if namespace:
                        self._invalidate_namespace(
                            paths, evict_listings=False, follow_final=follow_final
                        )
                    else:
                        with self._persistent_cache_lock:
                            registered = any(
                                ref() is not None
                                for ref, _ in self._persistent_cache_refs
                            )
                        if registered:
                            self._invalidate_persistent_caches(
                                paths, descriptors=descriptors, evict_listings=False
                            )
                finally:
                    with self._dircache_lock:
                        # Reject pending stale listings too. If nothing refilled,
                        # avoid a second scan of unrelated cached directories.
                        self._dircache_epoch += 1
                        if self._dircache_fill_generation != fill_generation:
                            self.dircache.clear()
            except BaseException as cleanup:
                if primary is not None:
                    raise primary from cleanup
                raise

    def _invalidate_namespace(self, paths, evict_listings=True, *, follow_final=True):
        """Invalidate object subtrees, parents, and cached parent metadata."""
        internals = {self._checked_strip_protocol(path) for path in paths}
        if not internals:
            return
        with self._persistent_cache_lock:
            registered = any(
                cache_ref() is not None for cache_ref, _ in self._persistent_cache_refs
            )
        if not registered:
            if not evict_listings:
                return
            if self.backend == "smb":
                # SMB already retires all listings on namespace changes.
                # Metadata probes only matter for persistent cache wrappers.
                self.invalidate_cache()
                return
        if registered or self.dircache:
            canonical, unknown = self._canonical_namespace_paths(
                internals, follow_final=follow_final
            )
            internals.update(canonical.values())
            if unknown:
                internals.add("/")
        identities, uncertain = self._invalidate_persistent_caches(
            internals,
            subtrees=True,
            evict_listings=False,
            follow_final=follow_final,
            # Recheck the final aliases of a replaced entry. A cache refill
            # or an earlier external change can leave an alias on the old inode.
            resolve_final_links=not evict_listings and not follow_final,
        )
        parents = {
            posixpath.dirname(internal.rstrip("/")) or "/" for internal in internals
        }
        # A namespace mutation changes the containing directory's own mtime,
        # change attribute, and sometimes nlink. Those attributes are cached
        # in the listing one level above the containing directory.
        parent_containers = {
            posixpath.dirname(parent.rstrip("/")) or "/" for parent in parents
        }
        if evict_listings:
            self._evict_dircache(
                subtrees=internals,
                exact=parents | parent_containers,
                identities=identities,
                uncertain=uncertain,
                namespace=True,
            )
            for internal in internals | parents | parent_containers:
                super().invalidate_cache(internal)

    def _infos_from_native_entries(self, entries):
        infos = [
            _info_dict(self._fullpath(self._internalize(entry["name"])), entry)
            for entry in entries
        ]
        infos.sort(key=lambda info: info["name"])
        return infos

    def _cached_walk_tree(self, root, maxdepth):
        """Return a complete cached subtree, or None on any cache miss."""
        root_depth = _depth(root)
        requested_depth = None if maxdepth is None else maxdepth - 1
        hard_limit = requested_depth is None or requested_depth > self.walk_max_depth
        limit = None if requested_depth is None else root_depth + requested_depth
        tree = []
        pending = [root]
        budget = _WalkBudget(self, root)
        while pending:
            directory = pending.pop()
            infos = self._cached_listing(directory)
            if infos is None:
                return None
            budget.account(infos)
            tree.append((directory, infos))
            children = []
            for info in infos:
                if info["type"] != "directory":
                    continue
                child = self._checked_strip_protocol(info["name"])
                child_depth = _depth(child)
                if hard_limit and child_depth > root_depth + self.walk_max_depth:
                    raise _oserror(errno.EFBIG, self._fullpath(root))
                if limit is None or child_depth <= limit:
                    children.append(child)
            pending.extend(reversed(children))
        return tree

    def _native_walk_tree(self, internal, fill_epoch, maxdepth=None):
        requested_depth = None if maxdepth is None else maxdepth - 1
        if requested_depth is None:
            native_tree = self._client.walk(self._native_path(internal), sort=True)
        else:
            native_tree = self._client.walk(
                self._native_path(internal),
                sort=True,
                max_depth=min(self.walk_max_depth, requested_depth),
            )
        self._sync_dircache_generation()
        tree = []
        for native_dir, entries in native_tree:
            directory = self._internalize(native_dir)
            infos = self._infos_from_native_entries(entries)
            tree.append((directory, infos))

        root_depth = _depth(internal)
        hard_limit = requested_depth is None or requested_depth > self.walk_max_depth
        if hard_limit and any(
            info["type"] == "directory"
            and _depth(self._checked_strip_protocol(info["name"]))
            > root_depth + self.walk_max_depth
            for _, infos in tree
            for info in infos
        ):
            raise _oserror(errno.EFBIG, self._fullpath(internal))

        for directory, infos in tree:
            self._store_listing(directory, infos, fill_epoch)
        return tree

    def _prefetch_walk_children(self, children, on_error, budget):
        """Retain bounded sibling listings until visited, independently of TTL cache."""
        if not children or on_error == "raise":
            return
        uncached = [child for child in children if self._cached_listing(child) is None]
        if not uncached:
            return
        for start in range(0, len(uncached), self.batch_size):
            cohort = uncached[start : start + self.batch_size]
            budget.sync()
            fill_epoch = budget.epoch
            try:
                groups = self._client.listdir_many(
                    [self._native_path(child) for child in cohort],
                    recursive=False,
                    **budget.native_options(),
                )
            except OSError as error:
                # Normal traversal reports errors in visit order. Leave an
                # over-budget cohort for scalar visits with the actual budget.
                if error.errno == errno.EFBIG:
                    return
                continue
            budget.sync()
            if fill_epoch != budget.epoch:
                # Namespace changes or reconnects while fetching invalidate
                # these results too. Normal traversal will fetch them afresh.
                continue
            for child, entries in zip(cohort, groups):
                infos = self._infos_from_native_entries(entries)
                if not budget.account(infos, prefetch=True):
                    return
                budget.prefetched[child] = infos
                self._store_listing(child, infos, fill_epoch)

    def _best_effort_walk_tree(self, root, maxdepth, on_error):
        """Walk one directory at a time after a failed native traversal."""
        root_depth = _depth(root)
        requested_depth = None if maxdepth is None else maxdepth - 1
        depth_limit = (
            self.walk_max_depth
            if requested_depth is None
            else min(self.walk_max_depth, requested_depth)
        )
        max_entry_depth = root_depth + depth_limit
        hard_limit = requested_depth is None or requested_depth > self.walk_max_depth
        tree = []
        pending = [root]
        budget = _WalkBudget(self, root)
        while pending:
            directory = pending.pop()
            try:
                infos = self.ls(
                    directory, detail=True, refresh=True, _walk_budget=budget
                )
            except OSError as error:
                if getattr(error, "errno", None) == errno.EFBIG:
                    raise
                if on_error == "raise":
                    raise
                if callable(on_error):
                    on_error(error)
                continue
            budget.account(infos)
            tree.append((directory, infos))
            children = [
                self._checked_strip_protocol(info["name"])
                for info in infos
                if info["type"] == "directory"
            ]
            if _depth(directory) >= max_entry_depth:
                if hard_limit and children:
                    raise _oserror(errno.EFBIG, self._fullpath(root))
                continue
            pending.extend(reversed(children))
        return tree

    # -- batched directory creation ---------------------------------------

    def _rebase_directory_error(self, error, prefixes, paths):
        """Attribute an implicit parent only when it serves one requested path."""
        position = getattr(error, "index", None)
        if (
            isinstance(position, int)
            and not isinstance(position, bool)
            and 0 <= position < len(prefixes)
        ):
            prefix = prefixes[position]
            matches = [
                index
                for index, path in enumerate(paths)
                if path == prefix or path.startswith(prefix + "/")
            ]
            _oserror(error, self._internalize(prefix))
            if len(matches) == 1:
                error.index = matches[0]
            else:
                del error.index

    def _ensure_dirs(
        self, paths, mode=None, *, verify_existing=False, parents_only=False
    ):
        """``mkdir -p`` a set of internal paths with as few compounds as
        possible: one batched existence probe, then one mkdirv batch per
        missing depth level."""
        mode = self._default_dir_mode if mode is None else mode
        paths = list(dict.fromkeys(p for p in paths if p not in ("",)))
        if not paths:
            return
        native_paths = [self._native_path(p) for p in paths]
        prefixes = set()
        for native in native_paths:
            if parents_only:
                native = posixpath.dirname(native)
            comps = [c for c in native.split("/") if c]
            prefixes.update("/" + "/".join(comps[:i]) for i in range(1, len(comps) + 1))
        ordered = sorted(prefixes, key=lambda p: (p.count("/"), p))
        if not ordered:
            return
        try:
            exists = self._client.exists_many(list(ordered))
        except Exception as error:
            self._rebase_directory_error(error, ordered, native_paths)
            raise
        missing = [p for p, ok in zip(ordered, exists) if not ok]
        if verify_existing:
            # The caller observed missing leaves before this probe. A name
            # that appeared since then must resolve to a directory.
            missing_paths = set(missing)
            appeared = [path for path in native_paths if path not in missing_paths]
            if appeared:
                try:
                    stats, errors = self._client.stat_many(appeared)
                except Exception as error:
                    self._rebase_directory_error(error, appeared, native_paths)
                    raise
                for index, (native, attrs) in enumerate(zip(appeared, stats)):
                    if index in errors and _errno(errors[index]) == errno.ENOENT:
                        missing.append(native)
                        continue
                    if index in errors or attrs is None or attrs["type"] != "directory":
                        cause = errors.get(
                            index, errno.EIO if attrs is None else errno.EEXIST
                        )
                        error = _oserror(cause, self._internalize(native), index=index)
                        self._rebase_directory_error(error, appeared, native_paths)
                        raise error
        by_depth = {}
        for p in missing:
            by_depth.setdefault(p.count("/"), []).append(p)
        internal_missing = [
            internal
            for native in missing
            if self._native_path(internal := self._internalize(native)) == native
        ]
        with self._cache_mutation(internal_missing, namespace=True, follow_final=False):
            for depth in sorted(by_depth):
                pending = by_depth[depth]
                while pending:
                    try:
                        self._client.mkdir_many(pending, mode)
                        break
                    except FileExistsError as collision:
                        self._rebase_directory_error(collision, pending, native_paths)
                        if _is_uncertain_mutation(collision):
                            raise
                        # A concurrent mkdir-p may have won after exists_many.
                        # Accept only paths that now resolve to directories and
                        # retry siblings that remain absent.
                        try:
                            stats, errors = self._client.stat_many(pending)
                        except Exception as error:
                            self._rebase_directory_error(error, pending, native_paths)
                            raise
                        missing = []
                        found_directory = False
                        for index, native in enumerate(pending):
                            if index in errors:
                                if _errno(errors[index]) == errno.ENOENT:
                                    missing.append(native)
                                    continue
                                error = _oserror(
                                    errors[index],
                                    self._internalize(native),
                                    index=index,
                                )
                                self._rebase_directory_error(
                                    error, pending, native_paths
                                )
                                raise error from None
                            attrs = stats[index]
                            if attrs is None or attrs["type"] != "directory":
                                raise
                            found_directory = True
                        if not missing:
                            break
                        if not found_directory:
                            raise
                        pending = missing
                    except Exception as error:
                        self._rebase_directory_error(error, pending, native_paths)
                        raise

    def _ensure_file_parents(self, paths):
        parents = list(
            dict.fromkeys(
                posixpath.dirname(path)
                for path in paths
                if posixpath.dirname(path) not in ("", "/")
            )
        )
        try:
            self._ensure_dirs(parents)
        except Exception as error:
            self._rebase_directory_error(error, parents, paths)
            raise

    def _makedirs_batched(self, paths, exist_ok=False):
        """fsspec ``makedirs`` semantics for many paths, batched."""
        paths = list(dict.fromkeys(self._checked_strip_protocol(p) for p in paths))
        if not paths:
            return
        native = [self._native_path(p) for p in paths]
        try:
            lstats, lerrs = self._client.lstat_many(native)
        except Exception as error:
            _rebase_error(error, range(len(paths)), paths)
            raise
        missing = []
        existing = []
        for i, p in enumerate(paths):
            if lstats[i] is not None:
                existing.append((i, p))
            else:
                code = lerrs.get(i)
                if code is not None and _errno(code) != errno.ENOENT:
                    raise _oserror(code, p, index=i)
                missing.append(p)
        if existing and not exist_ok:
            raise FileExistsError(errno.EEXIST, f"File exists: {existing[0][1]!r}")
        if existing:
            try:
                estats, eerrs = self._client.stat_many(
                    [self._native_path(p) for _, p in existing]
                )
            except Exception as error:
                _rebase_error(
                    error,
                    [index for index, _ in existing],
                    [path for _, path in existing],
                )
                raise
            for j, (i, p) in enumerate(existing):
                if estats[j] is not None and estats[j]["type"] == "directory":
                    continue
                if j in eerrs and _errno(eerrs[j]) != errno.ENOENT:
                    raise _oserror(eerrs[j], p, index=i)
                raise _oserror(errno.EEXIST, p, index=i)
        if missing:
            try:
                self._ensure_dirs(missing, verify_existing=True)
            except Exception as error:
                positions = {path: index for index, path in enumerate(paths)}
                _rebase_error(error, [positions[path] for path in missing], missing)
                raise

    # -- metadata ----------------------------------------------------------

    def info(self, path, **kwargs):
        internal = self._checked_strip_protocol(path)
        stats, errors = self._client.stat_many([self._native_path(internal)])
        if errors:
            raise _oserror(errors[0], internal)
        return _info_dict(self._fullpath(internal), stats[0])

    def _info_many(self, paths):
        """Return metadata for several paths in one vector operation."""
        internals = [self._checked_strip_protocol(path) for path in paths]
        stats, errors = self._client.stat_many(
            [self._native_path(path) for path in internals]
        )
        if errors:
            index = min(errors)
            raise _oserror(errors[index], internals[index], index=index)
        return [
            _info_dict(self._fullpath(path), stat)
            for path, stat in zip(internals, stats)
        ]

    def ls(self, path, detail=True, refresh=False, **kwargs):
        internal = self._checked_strip_protocol(path)
        budget = kwargs.pop("_walk_budget", None)
        if budget is not None and internal in budget.prefetched:
            infos = budget.prefetched.pop(internal)
            return (
                self._copy_listing(infos)
                if detail
                else [info["name"] for info in infos]
            )
        if not refresh:
            if not detail and isinstance(self.dircache, _NativeListings):
                self._sync_dircache_generation()
                with self._dircache_lock:
                    names = self.dircache.names(internal)
                if names is not None:
                    return names
            cached = self._cached_listing(internal)
            if cached is not None:
                if detail:
                    return cached
                return [info["name"] for info in cached]
        else:
            self._evict_dircache(exact={internal})
        fill_epoch = self._dircache_epoch_snapshot()
        native_path = self._native_path(internal)
        followed_final = False
        try:
            try:
                entries = (
                    self._client.listdir(native_path)
                    if budget is None
                    else budget.listdir(native_path)
                )
            except PermissionError:
                if budget is not None or not self._native_has_listdir_follow_final:
                    raise
                entries = self._client.listdir(native_path, follow_final=True)
                followed_final = True
        except NotADirectoryError:
            # The path is a file (or symlink to one): report it directly.
            info = self.info(internal, **kwargs)
            return [info] if detail else [info["name"]]
        infos = self._infos_from_native_entries(entries)
        # Walks also use this cache. Only retain listings admitted by the
        # original path resolution policy.
        if not followed_final:
            self._store_listing(internal, infos, fill_epoch)
        if detail:
            return infos
        return [d["name"] for d in infos]

    def exists(self, path, **kwargs):
        try:
            internal = self._checked_strip_protocol(path)
            return self._client.exists_many([self._native_path(internal)])[0]
        except (FileNotFoundError, NotADirectoryError):
            return False

    def _info_of_type(self, path, *kinds):
        try:
            info = self.info(path)
        except (FileNotFoundError, NotADirectoryError):
            return None
        return info if info["type"] in kinds else None

    def isfile(self, path):
        return self._info_of_type(path, "file") is not None

    def isdir(self, path):
        return self._info_of_type(path, "directory") is not None

    def size(self, path):
        return self.info(path).get("size")

    def sizes(self, paths):
        """Size of each path in one stat_many batch."""
        internals = [self._checked_strip_protocol(p) for p in paths]
        stats, errors = self._client.stat_many(
            [self._native_path(p) for p in internals]
        )
        out = []
        for i, p in enumerate(internals):
            if stats[i] is None:
                raise _oserror(errors[i], p)
            out.append(stats[i].get("size"))
        return out

    def created(self, path):
        return _timestamp_datetime(self.info(path), "created")

    def modified(self, path):
        return _timestamp_datetime(self.info(path), "modified")

    def ukey(self, path):
        return self._ukey_from_info(self.info(path))

    def _ukey_from_info(self, info):
        # Like LocalFileSystem (a hash of `info`, which includes the name),
        # the key changes when the file is renamed as well as when its
        # contents change.
        return hashlib.sha256(
            f"{info.get('name')}:{self._version_token(info)}".encode(
                "utf-8", "surrogateescape"
            )
        ).hexdigest()

    def _cache_server_identity(self):
        server = self._client._server_identity
        if server is None:
            return None
        scope, owner = server
        return f"{scope.hex()}:{owner.hex()}"

    def _version_token(self, info):
        """Best available identity for one version of a filesystem object."""
        # NFS numeric object IDs can coincide on different servers. Older
        # adapters and other backends keep their existing version keys.
        server = self._cache_server_identity()
        prefix = f"nfs:{server}:" if server is not None else ""
        change = info.get("change")
        if change is not None:
            return (
                f"{prefix}fs_id:{info.get('fs_id')}:change:{change}:"
                f"fileid:{info.get('fileid')}"
            )
        return (
            f"{prefix}fs_id:{info.get('fs_id')}:fileid:{info.get('fileid')}:"
            f"mtime_ns:{info.get('modified_ns')}:"
            f"ctime_ns:{info.get('created_ns')}:size:{info.get('size')}"
        )

    def checksum(self, path):
        # A stable file-version value. NFS FATTR4_CHANGE is preferred; the
        # nanosecond metadata fallback covers local/SMB backends.
        info = self.info(path)
        digest = hashlib.sha256(self._version_token(info).encode()).hexdigest()
        return int(digest, 16)

    # -- bulk read / write -------------------------------------------------

    def _cat_batch(
        self, paths, on_error, callback=DEFAULT_CALLBACK, start=None, end=None
    ):
        """Read path groups bounded by both item count and aggregate bytes."""
        if start is not None or end is not None:
            values = self.cat_ranges(
                paths, start, end, on_error="return", callback=callback
            )
            out = {}
            for path, value in zip(paths, values):
                if isinstance(value, Exception):
                    if on_error == "raise":
                        raise value
                    if on_error == "return":
                        out[path] = value
                else:
                    out[path] = value
            return out
        callback.set_size(len(paths))
        native = [self._native_path(path) for path in paths]
        data = [b""] * len(paths)
        reported = set()
        limit = self.read_all_max_total_bytes
        if (
            self.backend == "seaweedfs"
            and len(paths) <= self.batch_size
            and 0 < limit <= self.max_batch_bytes
        ):
            # SeaweedFS resolves each size and charges the aggregate limit
            # before fetching chunks. One native batch needs no size hints.
            failures = {}
            pending = deque((i, 0) for i in range(len(paths)))
        else:
            stats, stat_errors = self._client.stat_many(native)
            failures = {
                index: _oserror(code, paths[index], index=index)
                for index, code in stat_errors.items()
            }
            pending = deque(
                (i, stats[i].get("size", 0))
                for i in range(len(paths))
                if i not in failures
            )
        retained = 0

        def read_streamed(index, size, budget, *, growth_fallback=False):
            nonlocal retained
            # Callback setup/exit are application code, not per-file I/O errors.
            with _child_callback(callback, paths[index], _MEMORY_PATH) as child:
                if size is not None:
                    child.set_size(size)
                callback_error = None

                def progress(written):
                    nonlocal callback_error
                    try:
                        child.relative_update(written)
                    except OSError as error:
                        callback_error = error
                        raise

                try:
                    value = self._read_one_streamed(
                        paths[index],
                        on_progress=progress,
                        max_bytes=budget,
                        allocation_base=retained,
                        allocation_limit=limit,
                    )
                    if retained + len(value) > limit:
                        raise _allocation_error(
                            paths[index], retained + len(value), limit
                        )
                except OSError as exc:
                    if exc is callback_error:
                        raise
                    error = _oserror(exc, paths[index], index=index)
                    if growth_fallback and _is_transport_error(error):
                        raise error
                    failures[index] = error
                else:
                    if size != len(value):
                        child.set_size(len(value))
                    data[index] = value
                    retained += len(value)
            callback.relative_update()
            reported.add(index)

        while pending:
            remaining = limit - retained

            batch = []
            estimated = 0
            oversized = False
            byte_limit = min(self.max_batch_bytes, remaining)
            while pending and len(batch) < self.batch_size:
                index, size = pending[0]
                if batch and estimated + size > byte_limit:
                    break
                if not batch and (size > self.max_batch_bytes or size > remaining):
                    pending.popleft()
                    batch = [(index, size)]
                    oversized = True
                    break
                pending.popleft()
                batch.append((index, size))
                estimated += size
            if not batch:
                continue

            if oversized:
                index, size = batch[0]
                read_streamed(index, size, remaining)
                continue

            # Stat sizes are planning hints, not permission checks or EOF.
            # A zero remaining budget still permits the native bounded EOF
            # probe, so a formerly empty file cannot silently bypass the cap.
            try:
                dat, batch_errors = self._client.read_all_many(
                    [native[index] for index, _ in batch], byte_limit
                )
            except Exception as error:
                _rebase_error(
                    error,
                    [index for index, _ in batch],
                    [paths[index] for index, _ in batch],
                )
                raise
            grew = []
            for position, (index, _) in enumerate(batch):
                if position in batch_errors:
                    error = _oserror(batch_errors[position], paths[index], index=index)
                    if byte_limit < remaining and _errno(error) == errno.EFBIG:
                        grew.append(index)
                    else:
                        failures[index] = error
                    continue
                value = dat[position] or b""
                if retained + len(value) > limit:
                    failures[index] = _allocation_error(
                        paths[index], retained + len(value), limit
                    )
                    continue
                data[index] = value
                retained += len(value)
            # Reserve the admitted siblings before streaming files that
            # outgrew the per-batch estimate.
            del dat
            for index in grew:
                read_streamed(index, None, limit - retained, growth_fallback=True)

        out = {}
        for i, path in enumerate(paths):
            if i not in reported:
                if i in failures:
                    callback.relative_update()
                else:
                    _complete_child(callback, path, _MEMORY_PATH, len(data[i]))
            if i in failures:
                exc = failures[i]
                if on_error == "raise":
                    raise exc
                if on_error == "return":
                    out[path] = exc
                # "omit": skip the failed key
            else:
                out[path] = data[i]
        return out

    def _read_one_streamed(
        self,
        path,
        on_progress=None,
        max_bytes=None,
        allocation_base=0,
        allocation_limit=None,
    ):
        """Read one result incrementally within the public allocation cap."""
        output = io.BytesIO()
        self._copy_remote_to_fileobj(
            path,
            output,
            on_progress=on_progress,
            max_bytes=max_bytes,
            allocation_base=allocation_base,
            allocation_limit=allocation_limit,
        )
        return output.getvalue()

    def cat(
        self,
        path,
        recursive=False,
        on_error="raise",
        callback=DEFAULT_CALLBACK,
        **kwargs,
    ):
        path = _path_string(path)
        callback = Callback.as_callback(callback)
        scalar = isinstance(path, str)
        maxdepth = kwargs.get("maxdepth")
        if maxdepth is not None and maxdepth < 1:
            raise ValueError("maxdepth must be at least 1")
        strip = (
            self._checked_strip_protocol
            if kwargs.get("assume_literal")
            else self._strip_pattern
        )
        internals = [strip(path)] if scalar else [strip(entry) for entry in path]
        # Expand the whole selection together: an unmatched glob is not a
        # missing literal, and overlapping selections must consume the read
        # budget and report progress only once per canonical path.
        literal = kwargs.get("assume_literal", False) or not any(
            has_magic(entry) for entry in internals
        )
        # walk defaults to omitting inaccessible subtrees. A strict read
        # must propagate listing failures before returning incomplete data.
        traversal_error = "raise" if on_error == "raise" else "omit"
        if recursive and literal:
            # find already selects files from directory-entry metadata; do not
            # add a scalar stat per descendant just to exclude directories.
            paths = sorted(
                {
                    p
                    for entry in internals
                    for p in self.find(
                        entry, withdirs=False, on_error=traversal_error, **kwargs
                    )
                }
            )
            if scalar and not paths and not self.exists(internals[0]):
                raise FileNotFoundError(internals)
        elif literal:
            # Preserve caller order and the no-expansion fast path for literal
            # vectors while deduplicating canonical aliases.
            paths = internals if scalar else list(dict.fromkeys(internals))
        else:
            paths = (
                self.expand_path(
                    internals, recursive=recursive, on_error=traversal_error, **kwargs
                )
                if internals
                else []
            )
            if recursive:
                paths = [p for p in paths if not self.isdir(p)]
        if scalar and len(paths) == 1 and paths[0] == internals[0]:
            # Single literal path: cat_file semantics (raise on error).
            return self.cat_file(paths[0], callback=callback, **kwargs)
        return self._cat_batch(
            paths,
            on_error,
            callback=callback,
            start=kwargs.get("start"),
            end=kwargs.get("end"),
        )

    def read_block(self, fn, offset, length, delimiter=None):
        """Align blocks as in fsspec, keeping delimiter probes within the read limit."""
        limit = self.read_all_max_total_bytes
        if not delimiter or limit >= 1 << 16:
            return super().read_block(fn, offset, length, delimiter)
        with self.open(fn, "rb") as stream:
            end = stream.size if length is None else min(stream.size, offset + length)
            if offset >= stream.size or end == offset:
                return b""
            # A zero budget must still reject a nonempty read, not silently
            # interpret read(0) as EOF.
            probe = max(1, limit)
            stream.seek(offset)
            seek_delimiter(stream, delimiter, probe)
            start = stream.tell()
            stream.seek(end)
            seek_delimiter(stream, delimiter, probe)
            size = stream.tell() - start
            self._check_read_allocation(size, fn)
            stream.seek(start)
            return stream.read(size)

    def cat_file(self, path, start=None, end=None, callback=DEFAULT_CALLBACK, **kwargs):
        callback = Callback.as_callback(callback)
        internal = self._checked_strip_protocol(path)
        start, end = _range_indices(start, end)
        size = None
        if start < 0 or (end is not None and end < 0):
            size = _range_file_size(self.info(internal), internal)
        try:
            start, end = _normalize_range(start, end, size)
        except ValueError:
            # LocalFileSystem opens before validating the read length, so a
            # missing path or directory takes precedence over a bad range.
            info = self.info(internal)
            if info["type"] == "directory":
                raise IsADirectoryError(errno.EISDIR, "Is a directory", internal)
            raise
        if start == 0 and end is None:
            # Whole file: read_allv skips the size stat entirely.
            data, errors = self._client.read_all_many(
                [self._native_path(internal)], self.read_all_max_total_bytes
            )
            if errors:
                raise _oserror(errors[0], internal)
            result = data[0] or b""
            _complete_callback(callback, len(result))
            return result
        if end is None:
            if size is None:
                size = _range_file_size(self.info(internal), internal)
            # Freeze EOF at the checked size; a second native size query
            # could otherwise enlarge this allocation after concurrent growth.
            end = max(start, size)
        self._check_read_allocation(max(0, end - start), internal)
        _check_range_offsets(start, end)
        data, errors = self._client.read_many(
            [self._native_path(internal)], [start], [end]
        )
        if errors:
            raise _oserror(errors[0], internal)
        result = data[0] or b""
        _complete_callback(callback, len(result))
        return result

    def cat_ranges(
        self,
        paths,
        starts,
        ends,
        max_gap=None,
        on_error="return",
        callback=DEFAULT_CALLBACK,
        **kwargs,
    ):
        callback = Callback.as_callback(callback)
        if max_gap is not None:
            raise NotImplementedError("max_gap is not supported")
        if not isinstance(paths, list):
            raise TypeError("paths must be a list")
        if not isinstance(starts, list):
            starts = [starts] * len(paths)
        if not isinstance(ends, list):
            ends = [ends] * len(paths)
        if len(starts) != len(paths) or len(ends) != len(paths):
            raise ValueError("starts/ends must match paths")
        callback.set_size(len(paths))
        internals = [self._checked_strip_protocol(p) for p in paths]
        native = [self._native_path(p) for p in internals]
        errors = {}
        validation_errors = {}
        normalized = []
        return_errors = on_error == "return"
        sizes = [None] * len(paths)
        size_indices = []
        for index, (start, end) in enumerate(zip(starts, ends)):
            try:
                start, end = _range_indices(start, end)
            except (TypeError, ValueError, OverflowError) as error:
                validation_errors[index] = _oserror(
                    error, internals[index], index=index
                )
                normalized.append((0, 0))
                continue
            normalized.append((start, end))
            if start < 0 or end is None or end < 0 or end == start - 1:
                size_indices.append(index)
        if validation_errors and not return_errors:
            raise validation_errors[min(validation_errors)]
        if size_indices:
            # Explicit bounded ranges do not depend on metadata permissions.
            try:
                stats, stat_errors = self._client.stat_many(
                    [native[index] for index in size_indices]
                )
            except Exception as error:
                _rebase_error(
                    error, size_indices, [internals[index] for index in size_indices]
                )
                raise
            errors.update(
                (size_indices[position], error)
                for position, error in stat_errors.items()
            )
            for index, stat in zip(size_indices, stats):
                if index in errors:
                    continue
                try:
                    sizes[index] = _range_file_size(stat, internals[index])
                except OSError as error:
                    errors[index] = error
        for i, (start, end) in enumerate(normalized):
            if i in errors or i in validation_errors:
                continue
            try:
                start, end = _normalize_range(start, end, sizes[i])
                # Use the same EOF for budgeting and execution, including
                # fsspec's end=start-1 spelling of an open-ended read.
                end = max(start, sizes[i]) if end is None else end
                if return_errors:
                    _check_range_offsets(start, end)
                normalized[i] = (start, end)
            except OverflowError as exc:
                validation_errors[i] = _oserror(exc, internals[i], index=i)
            except ValueError as exc:
                try:
                    info = self.info(internals[i])
                    if info["type"] == "directory":
                        raise IsADirectoryError(
                            errno.EISDIR, "Is a directory", internals[i]
                        )
                except (OSError, ValueError) as path_error:
                    _rebase_error(path_error, [i], [internals[i]])
                    validation_errors[i] = path_error
                else:
                    validation_errors[i] = exc
        if validation_errors and not return_errors:
            raise validation_errors[min(validation_errors)]
        valid = [
            i
            for i in range(len(paths))
            if i not in errors and i not in validation_errors
        ]
        data = [None] * len(paths)
        lengths = [normalized[i][1] - normalized[i][0] for i in valid]
        self._check_read_allocation(
            sum(lengths), internals[valid[0]] if valid else None
        )
        if not return_errors:
            for i in valid:
                try:
                    _check_range_offsets(*normalized[i])
                except OverflowError as exc:
                    raise _oserror(exc, internals[i], index=i)
        for positions in _bounded_batches(
            lengths, self.batch_size, self.max_batch_bytes
        ):
            batch = [valid[position] for position in positions]
            try:
                valid_data, read_errors = self._client.read_many(
                    [native[i] for i in batch],
                    [normalized[i][0] for i in batch],
                    [normalized[i][1] for i in batch],
                )
            except Exception as error:
                _rebase_error(error, batch, [internals[index] for index in batch])
                raise
            for j, i in enumerate(batch):
                data[i] = valid_data[j]
                if j in read_errors:
                    errors[i] = read_errors[j]
        out = []
        for i, p in enumerate(internals):
            if i in validation_errors:
                out.append(validation_errors[i])
                callback.relative_update()
            elif i in errors:
                exc = _oserror(errors[i], p, index=i)
                if on_error == "return":
                    out.append(exc)
                    callback.relative_update()
                else:
                    callback.relative_update()
                    raise exc
            else:
                result = data[i] or b""
                out.append(result)
                _complete_child(callback, p, _MEMORY_PATH, len(result))
        return out

    def _write_batch(
        self,
        paths,
        values,
        mode="overwrite",
        callback=None,
        callback_pairs=None,
        input_indices=None,
        set_callback_size=True,
    ):
        _validate_write_mode(mode)
        native = [self._native_path(p) for p in paths]
        datas = [v if type(v) is bytes else bytes(memoryview(v)) for v in values]
        is_bulk = callback_pairs is not None
        if callback is not None and set_callback_size:
            callback.set_size(len(paths) if is_bulk else len(datas[0]))

        def report(index, action=None, *, complete=True):
            size = len(datas[index])
            if callback is None:
                if action is not None:
                    action(None)
                return
            if is_bulk:
                with _child_callback(callback, *callback_pairs[index]) as child:
                    child.set_size(size)
                    if action is None:
                        child.relative_update(size)
                    else:
                        action(child)
                if complete:
                    callback.relative_update()
            elif action is None:
                callback.relative_update(size)
            else:
                action(callback)

        # Callback setup can complete a transaction. Select staging afterward,
        # and keep cache invalidation around actual remote writes only.
        if self._intrans:
            transaction = self._transaction
            for index, path in enumerate(paths):
                opened = []

                def stage(child):
                    if not self._intrans or self._transaction is not transaction:
                        raise RuntimeError("transaction changed during write setup")
                    self._write_one_streamed(
                        path,
                        datas[index],
                        callback=child,
                        transaction_writers=opened,
                        mode="xb" if mode == "create" else "wb",
                        input_index=(
                            index if input_indices is None else input_indices[index]
                        ),
                    )

                with self._rollback_transaction_writers(opened=opened):
                    report(index, stage)
            return
        with self._cache_mutation(paths, namespace=True, follow_final=mode != "create"):
            if mode == "create":
                for index, path in enumerate(paths):
                    report(
                        index,
                        lambda child, i=index, p=path: self._write_one_exclusive(
                            p,
                            datas[i],
                            callback=child,
                            input_index=(
                                i if input_indices is None else input_indices[i]
                            ),
                        ),
                    )
                return
            for batch in _bounded_batches(
                [len(data) for data in datas], self.batch_size, self.max_batch_bytes
            ):
                if len(batch) == 1 and len(datas[batch[0]]) > self.max_batch_bytes:
                    index = batch[0]
                    report(
                        index,
                        lambda child, i=index: self._write_one_streamed(
                            paths[i],
                            datas[i],
                            callback=child,
                            input_index=(
                                i if input_indices is None else input_indices[i]
                            ),
                        ),
                    )
                    continue
                batch_native = [native[i] for i in batch]
                batch_datas = [datas[i] for i in batch]
                # Parent preflight errors use the same batch positions as WRITE.
                # Never replay writes, even for an indexed ENOENT.
                try:
                    if self.auto_mkdir:
                        self._ensure_file_parents([paths[i] for i in batch])
                    written = self._client.write_many(
                        batch_native, batch_datas, truncate=True
                    )
                    if len(written) != len(batch) or any(
                        type(n) is not int or not 0 <= n <= len(data)
                        for n, data in zip(written, batch_datas)
                    ):
                        error = OSError(errno.EIO, "invalid write_many result")
                        error.failure_state = "unknown"
                        raise error
                    for position, count in enumerate(written):
                        expected = len(batch_datas[position])
                        if count == expected:
                            continue
                        error = OSError(
                            errno.EIO,
                            f"short write: wrote {count} of {expected} bytes",
                            paths[batch[position]],
                        )
                        error.index = position
                        error.failure_state = "failed"
                        error.bytes_written = count
                        error._completed_writes = [
                            i for i, n in enumerate(written) if n == len(batch_datas[i])
                        ]
                        error._partial_writes = [
                            (i, n)
                            for i, n in enumerate(written)
                            if i != position and n != len(batch_datas[i])
                        ]
                        raise error
                except Exception as error:
                    failed_position = getattr(error, "index", None)
                    _rebase_error(
                        error,
                        (
                            batch
                            if input_indices is None
                            else [input_indices[index] for index in batch]
                        ),
                        [paths[index] for index in batch],
                    )
                    if callback is not None:
                        try:
                            for position in getattr(error, "_completed_writes", ()):
                                if type(position) is int and 0 <= position < len(batch):
                                    report(batch[position])
                            prefixes = [
                                *getattr(error, "_partial_writes", ()),
                                (failed_position, getattr(error, "bytes_written", 0)),
                            ]
                            for position, prefix in prefixes:
                                if (
                                    type(position) is int
                                    and 0 <= position < len(batch)
                                    and type(prefix) is int
                                    and 0 < prefix <= len(batch_datas[position])
                                ):
                                    report(
                                        batch[position],
                                        lambda child, n=prefix: child.relative_update(
                                            n
                                        ),
                                        complete=False,
                                    )
                        except BaseException as callback_error:
                            raise error from callback_error
                    raise
                for index in batch:
                    report(index)

    @contextmanager
    def _rollback_transaction_writers(self, *, transaction=None, opened=None):
        active = self._transaction if self._intrans else None
        transactions = [active] if active is not None else []
        if transaction is not None and transaction is not active:
            # Group entries may open through either the cache or its target.
            transactions.append(transaction)
        if opened is None:
            opened = []

        def open_tracked(opener, *args, **kwargs):
            if not transactions:
                return opener(*args, **kwargs)
            token = _OPERATION_WRITERS.set((self, opened))
            try:
                return opener(*args, **kwargs)
            finally:
                _OPERATION_WRITERS.reset(token)

        if not transactions:
            yield open_tracked
            return

        with ExitStack() as write_scope:
            for owner in transactions:
                if isinstance(owner, _VfsiTransaction):
                    write_scope.enter_context(owner._hold_managed_write())
            try:
                yield open_tracked
            except BaseException as primary:
                if opened:
                    rolled_back = {id(file) for file in opened}
                    for owner in transactions:
                        queue = owner.files
                        retained = [
                            file for file in queue if id(file) not in rolled_back
                        ]
                        queue.clear()
                        queue.extend(retained)
                try:
                    _DeferredWriteFile.discard_many(opened)
                    # A surrounding callback scope may share this ownership list.
                    opened.clear()
                except BaseException as cleanup:
                    raise primary from cleanup
                raise

    def _write_one_streamed(
        self,
        path,
        value,
        callback=None,
        mode="wb",
        *,
        input_index=None,
        transaction_writers=None,
    ):
        """Write one in-memory value through the existing scalar/deferred path."""
        view = memoryview(value)
        on_progress = callback.relative_update if callback is not None else None
        open_kwargs = {}
        if self.backend == "dummy" and mode == "wb":
            open_kwargs["_regular_file"] = True
        with (
            self._rollback_transaction_writers(
                opened=transaction_writers
            ) as open_tracked,
            ExitStack() as stack,
        ):
            if input_index is None:
                remote = _open_with_cleanup(
                    stack, open_tracked, self.open, path, mode, **open_kwargs
                )
            else:
                remote = _open_with_cleanup(
                    stack,
                    open_tracked,
                    self._open_transfer_file,
                    path,
                    mode,
                    input_index,
                    **open_kwargs,
                )
            for offset in range(0, len(view), self.transfer_chunk_size):
                _write_fully(
                    remote,
                    bytes(view[offset : offset + self.transfer_chunk_size]),
                    on_progress=on_progress,
                    path=path,
                    index=input_index,
                )

    def _write_one_exclusive(self, path, value, callback=None, *, input_index=None):
        """Atomically create one path with O_EXCL and bounded writes."""
        internal = self._checked_strip_protocol(path)
        parent = posixpath.dirname(internal)
        if self.auto_mkdir and parent not in ("", "/"):
            try:
                self._ensure_dirs([parent])
            except Exception as error:
                if input_index is not None:
                    _rebase_error(error, [input_index], [internal])
                raise

        def label(error):
            if input_index is None:
                return
            if _is_transport_error(error):
                _rebase_error(error, [input_index], [internal])
            else:
                _oserror(error, internal, index=input_index)
                if isinstance(error, OSError) and error.errno is not None:
                    error.filename = internal

        on_progress = callback.relative_update if callback is not None else None
        try:
            fd = self._client.open(self._native_path(internal), "xb")
        except (OSError, NotImplementedError) as error:
            label(error)
            raise
        write_error = None
        try:
            view = memoryview(value)
            offset = 0
            while offset < len(view):
                chunk = view[offset : offset + self.transfer_chunk_size]
                try:
                    written = self._client.pwrite(fd, bytes(chunk), offset)
                    if written <= 0:
                        raise OSError(errno.EIO, "short exclusive write", internal)
                except (OSError, NotImplementedError) as error:
                    label(error)
                    _report_write_error_progress(
                        error, len(chunk), on_progress, native=True
                    )
                    raise
                offset += written
                if on_progress is not None:
                    on_progress(written)
        except BaseException as exc:
            write_error = exc
            raise
        finally:
            try:
                self._client._close_live_token(fd)
            except BaseException as cleanup:
                # This helper has no file object to retain cleanup ownership.
                self._client.defer_close_many([fd])
                # Preserve the mutation error if both the write and CLOSE fail.
                if write_error is None:
                    if isinstance(cleanup, (OSError, NotImplementedError)):
                        label(cleanup)
                    raise
            # The path may now name another writer's file. Retain partial
            # output on failure rather than unlinking a name we no longer own.

    def _copy_remote_to_fileobj(
        self,
        path,
        output,
        on_progress=None,
        max_bytes=None,
        allocation_base=0,
        allocation_limit=None,
        *,
        source=None,
        input_index=None,
        output_path=None,
        output_index=None,
    ):
        """Stream one remote file into a writable local file object."""
        streamed = 0
        with ExitStack() as stack:
            remote = source
            if remote is None:
                if self.backend == "dummy" and not self._nonblocking_download:
                    kind = self.info(path)["type"]
                    if kind != "file":
                        code = errno.EISDIR if kind == "directory" else errno.EINVAL
                        raise _oserror(code, path)
                remote = _open_with_cleanup(
                    stack, self.open, path, "rb", cache_type="none", _regular_file=True
                )
            if max_bytes == 0 or (
                max_bytes is None and self.read_all_max_total_bytes == 0
            ):
                limit = (
                    self.read_all_max_total_bytes
                    if allocation_limit is None
                    else allocation_limit
                )
                _require_empty_read(remote, path, limit, allocation_base)
                return
            while True:
                request = self._stream_read_size()
                if max_bytes is not None:
                    request = min(request, max_bytes - streamed + 1)
                chunk = _read_transfer_chunk(remote, request, path, input_index)
                if not chunk:
                    break
                if max_bytes is not None and streamed + len(chunk) > max_bytes:
                    limit = max_bytes if allocation_limit is None else allocation_limit
                    raise _allocation_error(
                        path, allocation_base + streamed + len(chunk), limit
                    )
                _write_fully(
                    output,
                    chunk,
                    on_progress=on_progress,
                    none_is_full=True,
                    path=output_path,
                    index=output_index,
                )
                streamed += len(chunk)

    def pipe(self, path, value=None, callback=DEFAULT_CALLBACK, **kwargs):
        path = _path_string(path)
        callback = Callback.as_callback(callback)
        if isinstance(path, str):
            mode = kwargs.pop("mode", "overwrite")
            return self.pipe_file(
                path,
                value if value is not None else b"",
                mode=mode,
                callback=callback,
                **kwargs,
            )
        if not isinstance(path, dict):
            raise ValueError("path must be str or dict")
        paths = [self._checked_strip_protocol(k) for k in path]
        values = list(path.values())
        self._write_batch(
            paths,
            values,
            kwargs.get("mode", "overwrite"),
            callback=callback,
            callback_pairs=[(_MEMORY_PATH, path) for path in paths],
        )

    def pipe_file(
        self, path, value, mode="overwrite", callback=DEFAULT_CALLBACK, **kwargs
    ):
        callback = Callback.as_callback(callback)
        self._write_batch(
            [self._checked_strip_protocol(path)], [value], mode, callback=callback
        )

    # -- batched local <-> remote transfer --------------------------------

    def _open_transfer_file(self, path, mode, input_index, **open_kwargs):
        def open_native(path, native_mode, **kwargs):
            try:
                file = self.open(path, native_mode, _defer_cache=True, **kwargs)
            except Exception as error:
                if (
                    isinstance(error, OSError)
                    and getattr(error, "index", None) is None
                    and not _is_transport_error(error)
                ):
                    _oserror(error, path, index=input_index)
                else:
                    _rebase_error(error, [input_index], [path])
                raise
            # Configurable cache factories are application code, like codecs.
            if isinstance(file, VfsiFile):
                try:
                    file._initialize_read_cache()
                except BaseException as error:
                    _close_reader_on_exit(file, type(error), error, error.__traceback__)
                    raise
            return file

        # Codec construction is application code; only the bare OPEN is indexed.
        return _open_with_wrappers(self, open_native, path, mode, **open_kwargs)

    def _on_mounted_device(self, device):
        domain = self._mount_identity_domain
        return domain is not None and device == domain[0]

    def _local_transfer_identity(self, identity):
        if self.backend == "dummy":
            return identity
        domain = self._mount_identity_domain
        if domain is None:
            return None
        device, fs_id = domain
        if identity is None:
            # The file may be on the mount, but cannot be compared by inode.
            return device, None
        if identity[0] != fs_id:
            return None
        fileid = identity[1]
        if fileid <= 0xFFFFFFFF:
            return device, fileid
        # Linux can report a folded FILEID when enable_ino64 is disabled.
        # Retain the full value too for kernels without compat-width folding.
        try:
            with open(
                "/sys/module/nfs/parameters/enable_ino64", encoding="ascii"
            ) as flag:
                if flag.read(2).strip() == "Y":
                    return device, fileid
        except OSError:
            # A container may have the NFS mount without its module sysfs.
            pass
        folded = (fileid & 0xFFFFFFFF) ^ (fileid >> 32)
        return frozenset(((device, fileid), (device, folded)))

    def _download_file_streamed(
        self,
        internal,
        lpath,
        callback,
        *,
        outfile=None,
        input_index=None,
        source_size=None,
        buffer_limit=None,
        **open_kwargs,
    ):
        from fsspec.implementations.local import LocalFileSystem

        open_kwargs.setdefault("cache_type", "none")
        open_kwargs["_regular_file"] = True
        with ExitStack() as stack:
            if input_index is None:
                remote = _open_with_cleanup(
                    stack, self.open, internal, "rb", **open_kwargs
                )
            else:
                remote = _open_with_cleanup(
                    stack,
                    self._open_transfer_file,
                    internal,
                    "rb",
                    input_index,
                    **open_kwargs,
                )
            identity = self._local_transfer_identity(
                getattr(getattr(remote, "_raw", None), "_identity", None)
            )
            transfer_source = None if identity is None else (internal, identity)
            if (
                outfile is not None
                and transfer_source is not None
                and (
                    not isinstance(outfile, tempfile.SpooledTemporaryFile)
                    or outfile._rolled
                )
            ):
                try:
                    attrs = os.fstat(outfile.fileno())
                except (
                    AttributeError,
                    NotImplementedError,
                    OSError,
                    TypeError,
                    ValueError,
                ):
                    # In-memory and custom sinks need not expose a descriptor.
                    pass
                else:
                    _check_transfer_destination(
                        transfer_source,
                        getattr(outfile, "name", "outfile"),
                        (attrs.st_dev, attrs.st_ino),
                        input_index,
                    )
            if source_size is None:
                source_size = getattr(remote, "size", None)
            # A user-supplied cache or codec may raise its own read errors.
            index = (
                input_index
                if isinstance(remote, VfsiFile)
                and (buffer_limit is not None or not remote._has_read_cache())
                else None
            )
            if buffer_limit is None:
                callback.set_size(source_size)
            empty_budget = self.read_all_max_total_bytes == 0
            if empty_budget:
                _require_empty_read(remote, internal, 0)
            buffered = None
            tail = b""
            if (
                buffer_limit is not None
                and not empty_budget
                and source_size is not None
                and source_size <= buffer_limit
            ):
                # Probe past the pinned size so growth cannot look like EOF.
                first = min(source_size + 1, buffer_limit)
                buffered = _read_transfer_chunk(remote, first, internal, index)
                if len(buffered) == first and first < buffer_limit:
                    buffered += _read_transfer_chunk(
                        remote, buffer_limit - first, internal, index
                    )
                if len(buffered) == buffer_limit:
                    tail = _read_transfer_chunk(remote, 1, internal, index)
            if buffer_limit is not None:
                callback.set_size(
                    len(buffered) if buffered is not None and not tail else source_size
                )
            output_index = input_index if outfile is None else None
            output_path = lpath if output_index is not None else None
            if outfile is None:
                local = LocalFileSystem(auto_mkdir=True)
                _make_local_transfer_directory(local, local._parent(lpath), input_index)
                outfile, _ = stack.enter_context(
                    _open_local_transfer(
                        lpath, "wb", input_index, transfer_source=transfer_source
                    )
                )
            if buffered is not None:
                _write_fully(
                    outfile,
                    buffered,
                    on_progress=callback.relative_update,
                    path=output_path,
                    index=output_index,
                )
                if not tail:
                    return
                del buffered
                _write_fully(
                    outfile,
                    tail,
                    on_progress=callback.relative_update,
                    path=output_path,
                    index=output_index,
                )
            if not empty_budget:
                self._copy_remote_to_fileobj(
                    internal,
                    outfile,
                    on_progress=callback.relative_update,
                    source=remote,
                    input_index=index,
                    output_path=output_path,
                    output_index=output_index,
                )

    def get_file(
        self, rpath, lpath=None, callback=DEFAULT_CALLBACK, outfile=None, **kwargs
    ):
        """Download with bounded reads, complete writes, and owned cleanup."""
        from fsspec.utils import isfilelike

        internal = self._checked_strip_protocol(rpath)
        callback = Callback.as_callback(callback)
        if outfile is None and isfilelike(lpath):
            outfile = lpath
        info = self.info(internal)
        if info["type"] != "file":
            if info["type"] == "directory":
                if outfile is not None:
                    raise _oserror(errno.EISDIR, internal)
                os.makedirs(lpath, exist_ok=True)
                return
            raise _oserror(errno.EINVAL, internal)
        self._download_file_streamed(
            internal, lpath, callback, outfile=outfile, **kwargs
        )

    def get(
        self,
        rpath,
        lpath,
        recursive=False,
        callback=DEFAULT_CALLBACK,
        maxdepth=None,
        **kwargs,
    ):
        """Batch plain downloads; stream files with explicit open options."""
        callback = Callback.as_callback(callback)
        if kwargs:
            for option in (
                "compression",
                "block_size",
                "cache_type",
                "cache_options",
                "write_buffering",
                "size",
            ):
                if kwargs.get(option, True) is None:
                    kwargs.pop(option)
        from fsspec.implementations.local import (
            LocalFileSystem,
            make_path_posix,
            trailing_sep,
        )
        from fsspec.utils import other_paths

        lpath, rpath = _path_string(lpath), _path_string(rpath)
        pre_stats = None
        if not isinstance(lpath, str) and not isinstance(rpath, str):
            lpath, rpath = list(lpath), list(rpath)
            if len(rpath) != len(lpath):
                raise ValueError("rpath and lpath must have equal length")
            rpaths = rpath
            lpaths = lpath
        else:
            source_is_str = isinstance(rpath, str)
            rpaths = self.expand_path(
                rpath, recursive=recursive, maxdepth=maxdepth, **kwargs
            )
            if source_is_str and (not recursive or maxdepth is not None):
                candidates = [p for p in rpaths if not trailing_sep(p)]
                if not candidates:
                    return
                cstats, cerrs = self._client.stat_many(
                    [
                        self._native_path(self._checked_strip_protocol(p))
                        for p in candidates
                    ]
                )
                if cerrs:
                    i = min(cerrs)
                    raise _oserror(cerrs[i], candidates[i])
                pre_stats = {p: s for p, s in zip(candidates, cstats) if s is not None}
                rpaths = [
                    p
                    for p, s in zip(candidates, cstats)
                    if s is not None and s["type"] != "directory"
                ]
                if not rpaths:
                    return
            if isinstance(lpath, str):
                lpath = make_path_posix(lpath)
            source_is_file = len(rpaths) == 1
            dest_is_dir = isinstance(lpath, str) and (
                trailing_sep(lpath) or LocalFileSystem().isdir(lpath)
            )
            source_is_glob = (
                source_is_str
                and not kwargs.get("assume_literal")
                and has_magic(self._checked_strip_protocol(rpath))
            )
            exists = source_is_str and (
                source_is_file
                if source_is_glob
                else dest_is_dir and not self._directory_operand(rpath)
            )
            lpaths = other_paths(
                rpaths,
                lpath,
                exists=exists,
                flatten=not source_is_str,
            )

        # Expansion has consumed these traversal controls; none configure OPEN.
        for option in ("assume_literal", "on_error", "refresh", "topdown"):
            kwargs.pop(option, None)
        callback.set_size(len(lpaths))
        local = LocalFileSystem(auto_mkdir=True)
        if pre_stats is not None:
            stats = [pre_stats.get(r) for r in rpaths]
        else:
            # Classify directories with one stat_many batch.
            native_all = [
                self._native_path(self._checked_strip_protocol(r)) for r in rpaths
            ]
            stats, _stat_errors = self._client.stat_many(native_all)
        pairs = []
        for i, (remote_path, local_path) in enumerate(zip(rpaths, lpaths)):
            if stats[i] is not None and stats[i]["type"] == "directory":
                _make_local_transfer_directory(local, local_path, i)
                callback.relative_update()
            else:
                if stats[i] is not None and stats[i]["type"] != "file":
                    raise _oserror(errno.EINVAL, remote_path, index=i)
                pairs.append(
                    (
                        remote_path,
                        local_path,
                        stats[i].get("size", 0) if stats[i] else 0,
                        i,
                    )
                )
        if not pairs:
            return
        if kwargs or self._mount_identity_domain is not None:
            # With a kernel mount, source metadata from before a path read
            # cannot identify the object actually read. Pin it before opening
            # any local destination that might alias it.
            buffer_limit = (
                None
                if kwargs
                else min(self.max_batch_bytes, self.read_all_max_total_bytes)
            )
            for remote_path, local_path, _, public_index in pairs:
                with _child_callback(callback, remote_path, local_path) as child:
                    self._download_file_streamed(
                        self._checked_strip_protocol(remote_path),
                        local_path,
                        child,
                        input_index=public_index,
                        buffer_limit=buffer_limit,
                        **kwargs,
                    )
                callback.relative_update()
            return
        read_batch_bytes = min(self.max_batch_bytes, self.read_all_max_total_bytes)
        for batch in _bounded_batches(
            [size for _, _, size, _ in pairs], self.batch_size, read_batch_bytes
        ):
            if len(batch) == 1 and pairs[batch[0]][2] > read_batch_bytes:
                remote_path, local_path, size, public_index = pairs[batch[0]]
                with _child_callback(callback, remote_path, local_path) as child:
                    self._download_file_streamed(
                        self._checked_strip_protocol(remote_path),
                        local_path,
                        child,
                        input_index=public_index,
                        source_size=size,
                    )
                callback.relative_update()
                continue
            selected = [pairs[i] for i in batch]
            native = [
                self._native_path(self._checked_strip_protocol(remote_path))
                for remote_path, _, _, _ in selected
            ]
            try:
                data, errors = self._client.read_all_many(native, read_batch_bytes)
            except Exception as error:
                _rebase_error(
                    error,
                    [public_index for _, _, _, public_index in selected],
                    [remote_path for remote_path, _, _, _ in selected],
                )
                raise
            for i, ((remote_path, local_path, _, public_index), buf) in enumerate(
                zip(selected, data)
            ):
                with _child_callback(callback, remote_path, local_path) as child:
                    if buf is None:
                        error = _oserror(errors[i], remote_path, index=public_index)
                        if _errno(error) != errno.EFBIG or read_batch_bytes == 0:
                            raise error
                        # The source outgrew the batching threshold. Stream
                        # this input without replaying buffered siblings.
                        self._download_file_streamed(
                            self._checked_strip_protocol(remote_path),
                            local_path,
                            child,
                            input_index=public_index,
                        )
                    else:
                        child.set_size(len(buf))
                        _make_local_transfer_directory(
                            local, local._parent(local_path), public_index
                        )
                        transfer_source = None
                        attrs = stats[public_index]
                        if attrs is not None:
                            identity = self._local_transfer_identity(
                                _handle_identity(attrs)
                            )
                            if identity is not None:
                                transfer_source = (remote_path, identity)
                        with _open_local_transfer(
                            local_path,
                            "wb",
                            public_index,
                            transfer_source=transfer_source,
                        ) as (out, _):
                            _write_fully(
                                out,
                                buf,
                                on_progress=child.relative_update,
                                path=local_path,
                                index=public_index,
                            )
                del buf
                callback.relative_update()
            # The next batch should not coexist with this batch's payloads.
            del data

    def _upload_file_streamed(
        self,
        local_path,
        remote_path,
        mode,
        callback,
        *,
        source_size=None,
        buffer_limit=None,
        create_parents=False,
        input_index=None,
        transaction_writers=None,
        **open_kwargs,
    ):
        """Own upload endpoints and finish each chunk without unsafe replay."""
        _validate_write_mode(mode)
        on_progress = callback.relative_update if callback is not None else None
        internal = self._checked_strip_protocol(remote_path)
        with (
            self._rollback_transaction_writers(
                opened=transaction_writers
            ) as open_tracked,
            ExitStack() as stack,
        ):
            source, attrs = stack.enter_context(
                _open_local_transfer(local_path, "rb", input_index)
            )
            size = attrs.st_size if source_size is None else source_size
            buffered = (
                _read_transfer_chunk(source, buffer_limit + 1, local_path, input_index)
                if buffer_limit is not None and attrs.st_size <= buffer_limit
                else None
            )
            if buffered is not None and len(buffered) <= buffer_limit:
                size = len(buffered)
            callback.set_size(size)
            if mode == "overwrite" and (
                self.backend == "dummy" or self._on_mounted_device(attrs.st_dev)
            ):
                open_kwargs["_regular_file"] = True
                open_kwargs["_transfer_source"] = (
                    local_path,
                    (attrs.st_dev, attrs.st_ino),
                )
            if create_parents:
                open_kwargs["_create_parents"] = True
            native_mode = "xb" if mode == "create" else "wb"
            if input_index is None:
                remote = _open_with_cleanup(
                    stack, open_tracked, self.open, internal, native_mode, **open_kwargs
                )
            else:
                remote = _open_with_cleanup(
                    stack,
                    open_tracked,
                    self._open_transfer_file,
                    internal,
                    native_mode,
                    input_index,
                    **open_kwargs,
                )
            index = (
                input_index
                if isinstance(remote, (VfsiFile, _DeferredWriteFile))
                else None
            )
            if buffered is not None:
                _write_fully(
                    remote,
                    buffered,
                    on_progress=on_progress,
                    path=internal,
                    index=index,
                )
                if len(buffered) <= buffer_limit:
                    return
                del buffered

            while True:
                length = min(self.transfer_chunk_size, self.max_batch_bytes)
                chunk = _read_transfer_chunk(source, length, local_path, input_index)
                if not chunk:
                    break
                _write_fully(
                    remote, chunk, on_progress=on_progress, path=internal, index=index
                )

    def _upload_directory(self, path, mode):
        if self._intrans:
            raise NotImplementedError("transactional directory uploads are unsupported")
        if mode == "create":
            if path == "/" and not self._root:
                self._client.ensure_ready()
                raise FileExistsError(errno.EEXIST, "File exists", path)
            self._ensure_dirs([path], parents_only=True)
            self.mkdir(path, create_parents=False)
        else:
            self.makedirs(path, exist_ok=True)

    def put_file(
        self, lpath, rpath, callback=DEFAULT_CALLBACK, mode="overwrite", **kwargs
    ):
        """Upload one file with complete writes and atomic exclusive create."""
        _validate_write_mode(mode)
        internal = self._checked_strip_protocol(rpath)
        callback = Callback.as_callback(callback)
        if os.path.isdir(lpath):
            self._upload_directory(internal, mode)
            return
        self._upload_file_streamed(
            lpath, internal, mode, callback, create_parents=True, **kwargs
        )

    def put(
        self,
        lpath,
        rpath,
        recursive=False,
        callback=DEFAULT_CALLBACK,
        maxdepth=None,
        **kwargs,
    ):
        """Batch plain uploads; stream files with explicit open options."""
        mode = kwargs.pop("mode", "overwrite")
        if kwargs:
            for option in (
                "compression",
                "block_size",
                "cache_type",
                "cache_options",
                "write_buffering",
                "size",
            ):
                if kwargs.get(option, True) is None:
                    kwargs.pop(option)
        _validate_write_mode(mode)
        callback = Callback.as_callback(callback)
        from fsspec.implementations.local import (
            LocalFileSystem,
            make_path_posix,
            trailing_sep,
        )
        from fsspec.utils import other_paths

        lpath, rpath = _path_string(lpath), _path_string(rpath)
        shared_directory = None
        if not isinstance(lpath, str) and not isinstance(rpath, str):
            lpath, rpath = list(lpath), list(rpath)
            if len(lpath) != len(rpath):
                raise ValueError("lpath and rpath must have equal length")
            # Admit every destination before any directory or file mutation.
            # Keep the supplied spelling for callback and error reporting.
            for remote_path in rpath:
                self._checked_strip_protocol(remote_path)
            rpaths = rpath
            lpaths = lpath
        else:
            source_is_str = isinstance(lpath, str)
            if source_is_str:
                lpath = make_path_posix(lpath)
            local = LocalFileSystem()
            lpaths = _expand_paths(
                local, local._strip_protocol, lpath, recursive, maxdepth, **kwargs
            )
            if source_is_str and (not recursive or maxdepth is not None):
                lpaths = [p for p in lpaths if not (trailing_sep(p) or local.isdir(p))]
                if not lpaths:
                    return
            source_is_file = len(lpaths) == 1
            dest_is_dir = isinstance(rpath, str) and (
                self._directory_operand(rpath) or self.isdir(rpath)
            )
            rpath = (
                self._checked_strip_protocol(rpath)
                if isinstance(rpath, str)
                else [self._checked_strip_protocol(p) for p in rpath]
            )
            source_is_glob = (
                source_is_str and not kwargs.get("assume_literal") and has_magic(lpath)
            )
            exists = source_is_str and (
                source_is_file
                if source_is_glob
                else dest_is_dir and not trailing_sep(lpath)
            )
            rpaths = other_paths(
                lpaths,
                rpath,
                exists=exists,
                flatten=not source_is_str,
            )
            if (
                mode == "create"
                and source_is_str
                and trailing_sep(lpath)
                and isinstance(rpath, str)
                and lpaths[0] == lpath.rstrip("/")
                and rpaths[0] == rpath
                and self.isdir(rpath)
            ):
                shared_directory = rpath

        # Expansion has consumed these traversal controls; none configure OPEN.
        for option in ("assume_literal", "on_error", "refresh", "topdown"):
            kwargs.pop(option, None)
        callback.set_size(len(rpaths))
        pairs = []
        remote_dirs = []
        directory_indices = []
        for public_index, (local_path, remote_path) in enumerate(zip(lpaths, rpaths)):
            if os.path.isdir(local_path):
                remote_dirs.append(remote_path)
                directory_indices.append(public_index)
            else:
                pairs.append((local_path, remote_path, public_index))
        if remote_dirs:
            if self._intrans:
                raise NotImplementedError(
                    "transactional directory uploads are unsupported"
                )
            if mode == "create":
                directories = [
                    (index, self._checked_strip_protocol(path))
                    for index, path in zip(directory_indices, remote_dirs)
                ]
                # Claim explicit parents before children can create them
                # implicitly. Preserve input order among equally deep paths.
                for index, path in sorted(
                    directories, key=lambda item: _depth(item[1])
                ):
                    if index == 0 and path == shared_directory:
                        callback.relative_update()
                        continue
                    try:
                        self._upload_directory(path, mode)
                    except Exception as error:
                        _oserror(error, path, index=index)
                        raise
                    callback.relative_update()
            else:
                try:
                    self._makedirs_batched(remote_dirs, exist_ok=True)
                except Exception as error:
                    positions = {}
                    for index, directory in zip(directory_indices, remote_dirs):
                        positions.setdefault(
                            self._checked_strip_protocol(directory), index
                        )
                    _rebase_error(error, list(positions.values()), list(positions))
                    raise
                for _ in remote_dirs:
                    callback.relative_update()
        if not pairs:
            return
        sizes = [_local_transfer_size(path, index) for path, _, index in pairs]

        def upload_streamed(
            local_path, remote_path, size, public_index, *, buffer_limit=None
        ):
            opened = [] if self._intrans else None
            rollback = (
                self._rollback_transaction_writers(opened=opened)
                if opened is not None
                else nullcontext()
            )
            with rollback:
                with _child_callback(callback, local_path, remote_path) as child:
                    self._upload_file_streamed(
                        local_path,
                        remote_path,
                        mode,
                        child,
                        source_size=size,
                        buffer_limit=buffer_limit,
                        input_index=public_index,
                        transaction_writers=opened,
                        **kwargs,
                    )
                callback.relative_update()

        def upload_batched(items):
            if not items:
                return
            paths = [
                self._checked_strip_protocol(remote_path)
                for _, remote_path, _, _, _ in items
            ]
            same_file = None
            if self.backend == "dummy" and mode == "overwrite" and not self._intrans:
                try:
                    attrs, _ = self._client.stat_many(
                        [self._native_path(path) for path in paths]
                    )
                except Exception as error:
                    _rebase_error(error, [item[3] for item in items], paths)
                    raise
                if len(attrs) != len(items):
                    raise OSError(
                        errno.EIO, "invalid upload destination metadata count"
                    )
                # The staged sources were checked on their open descriptors.
                # The destination paths can still change before native WRITE.
                selected = []
                selected_paths = []
                for item, path, attr in zip(items, paths, attrs):
                    local_path, _, _, index, identity = item
                    try:
                        if attr is not None:
                            _check_transfer_destination(
                                (local_path, identity),
                                path,
                                self._local_transfer_identity(_handle_identity(attr)),
                                index,
                            )
                    except shutil.SameFileError as error:
                        same_file = same_file or error
                    else:
                        selected.append(item)
                        selected_paths.append(path)
                items, paths = selected, selected_paths
            if items:
                try:
                    self._write_batch(
                        paths,
                        [data for _, _, data, _, _ in items],
                        mode=mode,
                        callback=callback,
                        callback_pairs=[
                            (local_path, remote_path)
                            for local_path, remote_path, _, _, _ in items
                        ],
                        input_indices=[index for _, _, _, index, _ in items],
                        set_callback_size=False,
                    )
                except Exception as error:
                    index = getattr(error, "index", None)
                    if (
                        same_file is not None
                        and type(index) is int
                        and same_file.index < index
                        and not _is_uncertain_mutation(error)
                    ):
                        raise same_file from error
                    raise
            if same_file is not None:
                raise same_file

        if kwargs:
            for (local_path, remote_path, public_index), size in zip(pairs, sizes):
                upload_streamed(local_path, remote_path, size, public_index)
            return
        for batch in _bounded_batches(sizes, self.batch_size, self.max_batch_bytes):
            if len(batch) == 1 and sizes[batch[0]] > self.max_batch_bytes:
                i = batch[0]
                local_path, remote_path, public_index = pairs[i]
                upload_streamed(local_path, remote_path, sizes[i], public_index)
                continue
            staged = []
            staged_bytes = 0
            for i in batch:
                local_path, remote_path, public_index = pairs[i]
                remaining = self.max_batch_bytes - staged_bytes
                with _open_local_transfer(local_path, "rb", public_index) as (
                    fh,
                    attrs,
                ):
                    same_mount = (
                        mode == "overwrite"
                        and not self._intrans
                        and self._on_mounted_device(attrs.st_dev)
                    )
                    if not same_mount:
                        data = _read_transfer_chunk(
                            fh, remaining + 1, local_path, public_index
                        )
                if same_mount:
                    # Check the actual remote descriptor before truncating.
                    # A path-based write can reach a replacement hard link.
                    upload_batched(staged)
                    staged = []
                    staged_bytes = 0
                    upload_streamed(
                        local_path,
                        remote_path,
                        sizes[i],
                        public_index,
                        buffer_limit=self.max_batch_bytes,
                    )
                    continue
                if len(data) > remaining:
                    upload_batched(staged)
                    staged = []
                    staged_bytes = 0
                    if remaining < self.max_batch_bytes:
                        with _open_local_transfer(local_path, "rb", public_index) as (
                            fh,
                            attrs,
                        ):
                            if (
                                mode == "overwrite"
                                and not self._intrans
                                and self._on_mounted_device(attrs.st_dev)
                            ):
                                upload_streamed(
                                    local_path,
                                    remote_path,
                                    sizes[i],
                                    public_index,
                                    buffer_limit=self.max_batch_bytes,
                                )
                                continue
                            data = _read_transfer_chunk(
                                fh, self.max_batch_bytes + 1, local_path, public_index
                            )
                    if len(data) > self.max_batch_bytes:
                        upload_streamed(local_path, remote_path, sizes[i], public_index)
                        continue
                staged.append(
                    (
                        local_path,
                        remote_path,
                        data,
                        public_index,
                        (attrs.st_dev, attrs.st_ino),
                    )
                )
                staged_bytes += len(data)
            upload_batched(staged)

    # -- open / file objects ----------------------------------------------

    def _file_options(self, block_size, cache_type, cache_options, *, reading):
        if block_size is None:
            block_size = self.block_size
        elif block_size == "default":
            block_size = VfsiFile.DEFAULT_BLOCK_SIZE
        if isinstance(block_size, bool):
            raise ValueError("block_size must be a positive integer")
        try:
            block_size = operator.index(block_size)
        except TypeError:
            raise ValueError("block_size must be a positive integer") from None
        if block_size == 0:
            block_size = VfsiFile.DEFAULT_BLOCK_SIZE
        if block_size < 0:
            raise ValueError("block_size must be a positive integer")
        if cache_type is None:
            cache_type = self.cache_type
        if reading and cache_type not in caches:
            raise ValueError(f"unknown cache_type: {cache_type!r}")
        options = dict(
            (self.cache_options if cache_options is None else cache_options) or {}
        )
        if reading and cache_type not in (None, "none"):
            factory = _Nfs4MMapCache if cache_type == "mmap" else caches[cache_type]
            maxblocks = options.get("maxblocks")
            if (
                factory is BlockCache
                and maxblocks is not None
                and not isinstance(maxblocks, int)
            ):
                raise TypeError("blockcache maxblocks must be an integer or None")
            data = options.get("data")
            if factory is KnownPartsOfAFile and data is not None:
                if not isinstance(data, MutableMapping) or any(
                    not isinstance(bounds, tuple)
                    or len(bounds) != 2
                    or not all(isinstance(bound, int) for bound in bounds)
                    or not isinstance(value, bytes)
                    for bounds, value in data.items()
                ):
                    raise TypeError("parts cache data must map integer ranges to bytes")
            try:
                signature = inspect.signature(factory)
            except (TypeError, ValueError):
                # Some custom or extension cache factories expose no signature.
                pass
            else:
                signature.bind(block_size, None, 0, **options)
        return block_size, cache_type, options

    def _open_readers(self, paths, cache_type):
        if self._read_cache is not None and cache_type == "none":
            return self._client._open_read_many_with_attrs(paths, bypass=True)
        return self._client._open_read_many_with_attrs(paths)

    def _use_compound_open_attrs(self):
        return self.backend == "nfs" and getattr(
            self._client, "_native_has_open_attrs", False
        )

    def _open_descriptor(self, path, mode, *, regular=False, transfer_source=None):
        native = self._native_path(path)
        if regular and mode == "wb" and self._mount_identity_domain is not None:
            return self._client.open(native, mode, _defer_truncate=True)
        if regular and mode == "wb" and self.backend == "dummy":
            if self._nonblocking_upload:
                try:
                    return self._client.open(native, mode, _nonblocking=True)
                except OSError as error:
                    if error.errno == errno.ENXIO:
                        # A FIFO without a reader rejects a nonblocking writer.
                        raise _oserror(errno.EINVAL, path) from error
                    raise
            # Older adapters only support nonblocking readers. Reject an
            # existing nonregular destination before their ordinary OPEN.
            try:
                attrs = self._client.stat(native)
            except FileNotFoundError:
                pass
            else:
                kind = attrs["type"]
                if kind != "file":
                    code = errno.EISDIR if kind == "directory" else errno.EINVAL
                    raise _oserror(code, path)
                _check_transfer_destination(
                    transfer_source, path, _handle_identity(attrs)
                )
        if regular and mode != "wb" and self._nonblocking_download:
            # A local fixture path can turn into a FIFO after metadata
            # classification. Let OPEN return so fstat can vet the descriptor.
            return self._client.open(native, mode, _nonblocking=True)
        return self._client.open(native, mode)

    def _open(
        self,
        path,
        mode="rb",
        block_size=None,
        autocommit=True,
        cache_type=None,
        cache_options=None,
        write_buffering=None,
        size=None,
        _defer_cache=False,
        _create_parents=False,
        _input_floor=0,
        _regular_file=False,
        _transfer_source=None,
        **kwargs,
    ):
        internal = self._checked_strip_protocol(path)
        base_mode = _normalize_mode(mode)
        if not autocommit and "+" in base_mode:
            raise NotImplementedError("transactional update modes are unsupported")
        if not autocommit and any(c in mode for c in "wax"):
            # fsspec transactions: defer the write until commit()/discard().
            file = _DeferredWriteFile(
                self, internal, mode, create_parents=_create_parents
            )
            operation = _OPERATION_WRITERS.get()
            if operation is not None and operation[0] is self:
                operation[1].append(file)
            return file
        block_size, cache_type, cache_options = self._file_options(
            block_size, cache_type, cache_options, reading=base_mode == "r"
        )
        if (self.auto_mkdir or _create_parents) and any(c in mode for c in "wax"):
            parent = self._parent(path)
            if parent not in ("", "/") or (_create_parents and self._root):
                self._ensure_dirs([parent or "/"])
        fd = None
        identity = None
        try:
            if base_mode in ("r", "r+"):
                # A scalar open is the point at which Python promises a file
                # handle. Pin its native identity here; open_many() retains its
                # batched OPEN path for multi-file workloads.
                if (
                    base_mode == "r"
                    and internal != "/"
                    and self._use_compound_open_attrs()
                ):
                    fds, metadata = self._open_readers(
                        [self._native_path(internal)], cache_type
                    )
                    fd = fds[0]
                    attrs = metadata[0]
                else:
                    fd = self._open_descriptor(
                        internal,
                        "rb+" if base_mode == "r+" else "rb",
                        regular=_regular_file,
                    )
                    attrs = self._client.fstat(fd)
                if attrs["type"] == "directory":
                    raise IsADirectoryError(errno.EISDIR, "Is a directory", internal)
                if _regular_file and attrs["type"] != "file":
                    raise _oserror(errno.EINVAL, internal)
                identity = _handle_identity(attrs)
                if size is None:
                    size = _require_size(attrs, internal)
            file = VfsiFile(
                self,
                internal,
                mode,
                fd=fd,
                block_size=block_size,
                cache_type=cache_type,
                cache_options=cache_options,
                write_buffering=(
                    self.write_buffering
                    if write_buffering is None
                    else bool(write_buffering)
                ),
                size=size,
                defer_cache=_defer_cache,
                identity=identity,
                input_floor=_input_floor,
                regular=_regular_file,
                transfer_source=_transfer_source,
            )
            setup = _SCALAR_CACHE_SETUP.get()
            if (
                setup is not None
                and setup[0] is self
                and setup[1] == internal
                and base_mode == "r"
            ):
                setup[2](file)
            return file
        except BaseException:
            if fd is not None:
                try:
                    self._client._close_live_token(fd)
                except BaseException:
                    self._client.defer_close_many([fd])
            raise

    def _dependent_group_readers(self, paths, modes, writers, missing):
        """Identify missing reader targets that an earlier OPEN may create."""
        latest = max(missing)
        exclusive = [
            index for index in writers if index < latest and modes[index][0] == "x"
        ]
        unchecked_creator = None
        if exclusive:
            # Without LSTAT, the native binding follows the final component.
            # A dangling link can then look absent and still block exclusive OPEN.
            lstat_flag = getattr(self._native_module, "CAP_LSTAT", 0)
            capabilities = getattr(self._client, "capabilities", None)
            if not (lstat_flag and capabilities and capabilities() & lstat_flag):
                # A sole writer can rely on exclusive OPEN itself. A dangling
                # link collision cannot truncate or create an unrelated name.
                if len(writers) == 1:
                    unchecked_creator = exclusive[0]
                exclusive = []
        absent_exclusive = set()
        for batch in _bounded_batches(
            [len(os.fsencode(self._native_path(paths[index]))) for index in exclusive],
            self.batch_size,
            self.max_batch_bytes,
        ):
            native = [self._native_path(paths[exclusive[index]]) for index in batch]
            try:
                _, errors = self._client.lstat_many(native)
            except (OSError, NotImplementedError):
                continue
            absent_exclusive.update(
                exclusive[batch[slot]]
                for slot, code in errors.items()
                if _errno(code) == errno.ENOENT
            )
        creators = {}
        for index in writers:
            if index >= latest:
                break
            if modes[index][0] != "x" or index in absent_exclusive:
                creators.setdefault(paths[index], index)
        # A shared spelling can hide a dangling symlink that requires a
        # directory. Resolve it before an unrelated writer can truncate data.
        # A sole writer has no unrelated destination at risk.
        dependent = set()
        if len(writers) == 1:
            dependent.update(
                index for index in missing if creators.get(paths[index], index) < index
            )
        if unchecked_creator is not None:
            dependent.update(
                index
                for index in missing
                if unchecked_creator < index
                and paths[index] == paths[unchecked_creator]
            )
        unresolved = sorted(missing - dependent)
        if creators and unresolved:
            aliases, _ = self._canonical_namespace_paths(
                [*creators, *(paths[index] for index in unresolved)],
                follow_final=True,
            )
            first_creator = {}
            for path, index in creators.items():
                if path in aliases:
                    first_creator.setdefault(aliases[path], index)
            dependent.update(
                index
                for index in unresolved
                if paths[index] in aliases
                and first_creator.get(aliases[paths[index]], index) < index
            )
        return dependent

    def open_many(
        self,
        open_files,
        *,
        block_size=None,
        cache_type=None,
        cache_options=None,
        write_buffering=None,
        sizes=None,
    ):
        """Open a group of ``OpenFile`` objects using native vectors.

        Eager reads and mmap backing files are prepared before opening writers.
        Missing reader paths can open with an earlier writer that may create
        them. With multiple writers, an exclusive creator requires support for
        checking the final entry without following symlinks. A sole exclusive
        writer can create a file for a later reader using the same spelling.
        Use the same spelling for new SMB names
        because the share's case-equivalence policy may vary by directory.
        An empty file needs no backing map.
        Supplied sizes are nonnegative integer file sizes. An explicit mmap
        location can back one buffered reader.
        """
        paths = [self._checked_strip_protocol(f.path) for f in open_files]
        modes = [
            _normalize_mode(f.mode, compression=getattr(f, "compression", None)) + "b"
            for f in open_files
        ]
        effective_block_size, effective_cache_type, effective_cache_options = (
            self._file_options(
                block_size, cache_type, cache_options, reading="rb" in modes
            )
        )
        if (
            effective_cache_type == "mmap"
            and effective_cache_options.get("location") is not None
            and modes.count("rb") > 1
        ):
            raise ValueError("an mmap cache location can back only one grouped reader")
        if any(mode[0] in "wax" for mode in modes):
            for open_file in open_files:
                if "b" not in open_file.mode:
                    _validate_text_options(
                        {
                            "encoding": open_file.encoding,
                            "errors": open_file.errors,
                            "newline": open_file.newline,
                        }
                    )
        effective_write_buffering = (
            self.write_buffering if write_buffering is None else bool(write_buffering)
        )
        if sizes is None:
            discovered_sizes = [None] * len(paths)
        else:
            discovered_sizes = list(sizes)
            if len(discovered_sizes) != len(paths):
                raise ValueError("sizes must have one entry per open file")
            for index, size in enumerate(discovered_sizes):
                if size is not None:
                    size = operator.index(size)
                    if not 0 <= size <= (1 << 64) - 1:
                        raise ValueError(
                            f"sizes[{index}] must fit an unsigned 64-bit file size"
                        )
                    discovered_sizes[index] = size
        eager_readers = (
            "rb" in modes
            and caches[effective_cache_type] is AllBytes
            and effective_cache_options.get("data") is None
        )
        mmap_readers = effective_cache_type == "mmap"
        input_floors = [
            (
                _CODEC_INPUT_FLOOR
                if mode == "rb" and getattr(file, "compression", None) is not None
                else 0
            )
            for file, mode in zip(open_files, modes)
        ]
        if eager_readers:
            for path, mode, size, floor in zip(
                paths, modes, discovered_sizes, input_floors
            ):
                limit = max(self.read_all_max_total_bytes, floor)
                if mode == "rb" and size is not None and size > limit:
                    raise _allocation_error(path, size, limit)
        if self._intrans and any(_normalize_mode(mode) != "r" for mode in modes):
            if any("+" in _normalize_mode(mode) for mode in modes):
                raise NotImplementedError("transactional update modes are unsupported")
            # Scalar opens enroll their staged writers in the transaction.
            # Retain adapter text/codec budgets for each stock OpenFile.
            with self._rollback_transaction_writers() as open_tracked:
                return open_tracked(
                    _enter_individually,
                    open_files,
                    partial(_open_file_entry, self),
                    owner=self,
                )
        mutating_indices = [
            index for index, mode in enumerate(modes) if mode[0] in "wax"
        ]
        mutating_paths = [paths[index] for index in mutating_indices]
        fds = []
        opened_files = {}

        def group_fstat(indices, descriptors):
            try:
                attrs = self._client.fstat_many(descriptors)
            except Exception as error:
                _rebase_error(error, indices, [paths[index] for index in indices])
                raise
            if len(attrs) != len(indices):
                raise OSError(errno.EIO, "native fstat returned the wrong result count")
            return attrs

        def open_group(indices):
            selected_paths = [paths[index] for index in indices]
            overwrite = [paths[index] for index in indices if modes[index][0] in "wa"]
            exclusive = [paths[index] for index in indices if modes[index][0] == "x"]
            attrs = None
            native = [self._native_path(path) for path in selected_paths]
            try:
                if (
                    indices
                    and self._use_compound_open_attrs()
                    and all(modes[index] == "rb" for index in indices)
                ):
                    opened, attrs = self._open_readers(native, effective_cache_type)
                    fds.extend(opened)
                else:
                    with (
                        self._cache_mutation(overwrite, namespace=True),
                        self._cache_mutation(
                            exclusive, namespace=True, follow_final=False
                        ),
                    ):
                        opened = self._client.open_many(
                            native, [modes[index] for index in indices]
                        )
                        fds.extend(opened)
            except Exception as error:
                _rebase_error(error, indices, selected_paths)
                raise
            if len(opened) != len(indices):
                raise OSError(
                    errno.EIO, "native open returned the wrong descriptor count"
                )

            descriptors = dict(zip(indices, opened))
            metadata_indices = [
                index for index in indices if modes[index] in ("rb", "ab", "a+b")
            ]
            identities = {}
            if metadata_indices:
                if attrs is None:
                    attrs = group_fstat(
                        metadata_indices,
                        [descriptors[index] for index in metadata_indices],
                    )
                if len(attrs) != len(metadata_indices):
                    raise OSError(
                        errno.EIO, "native open returned the wrong attribute count"
                    )
                for index, attr in zip(metadata_indices, attrs):
                    if attr["type"] == "directory":
                        raise IsADirectoryError(
                            errno.EISDIR, "Is a directory", paths[index]
                        )
                    identities[index] = _handle_identity(attr)
                    # Append positions come from the opened handle because
                    # caller-supplied size hints may be stale.
                    if discovered_sizes[index] is None or modes[index] in ("ab", "a+b"):
                        discovered_sizes[index] = _require_size(
                            attr, paths[index], index=index
                        )
            for index, fd in descriptors.items():
                opened_files[index] = VfsiFile(
                    self,
                    paths[index],
                    modes[index],
                    fd=fd,
                    block_size=effective_block_size,
                    cache_type=effective_cache_type,
                    cache_options=effective_cache_options,
                    write_buffering=effective_write_buffering,
                    size=discovered_sizes[index],
                    defer_cache=True,
                    identity=identities.get(index),
                    input_floor=input_floors[index],
                )

        try:
            pending = range(len(paths))
            mmap_discovered = []
            if (eager_readers or mmap_readers) and mutating_paths:
                readers = []
                possible_creations = []
                emptied_paths = set()
                truncated_readers = set()
                earlier_creator = False
                for index, (path, mode) in enumerate(zip(paths, modes)):
                    if mode[0] in "wax":
                        earlier_creator = True
                        if mode[0] == "w":
                            emptied_paths.add(path)
                    elif mode == "rb":
                        size = discovered_sizes[index]
                        empty_mmap = mmap_readers and size in (None, 0)
                        if empty_mmap and path in emptied_paths:
                            if len(mutating_paths) == 1:
                                continue
                            truncated_readers.add(index)
                        if earlier_creator and (eager_readers or empty_mmap):
                            possible_creations.append(index)
                        readers.append(index)

                if possible_creations:
                    lookup = [paths[index] for index in possible_creations]
                    try:
                        attrs, errors = self._client.stat_many(
                            [self._native_path(path) for path in lookup]
                        )
                    except Exception as error:
                        _rebase_error(error, possible_creations, lookup)
                        raise
                    # A regular file opened for truncation needs no mmap.
                    # Missing aliases must still pass the creator check.
                    if truncated_readers:
                        existing = {
                            index
                            for index, attr in zip(possible_creations, attrs)
                            if index in truncated_readers
                            and attr is not None
                            and attr["type"] == "file"
                        }
                        readers = [index for index in readers if index not in existing]
                    # An earlier append or a writer reached through a dangling
                    # link can create the empty file in the original batch.
                    missing = {
                        index
                        for relative, index in enumerate(possible_creations)
                        if relative in errors
                        and _errno(errors[relative]) == errno.ENOENT
                    }
                    if missing:
                        dependent = self._dependent_group_readers(
                            paths, modes, mutating_indices, missing
                        )
                        readers = [index for index in readers if index not in dependent]

                if readers:
                    if mmap_readers:
                        mmap_discovered = [
                            index
                            for index in readers
                            if discovered_sizes[index] is None
                        ]
                    open_group(readers)
                    try:
                        _BufferGroup(self, [opened_files[index] for index in readers])
                    except Exception as error:
                        _rebase_error(
                            error, readers, [paths[index] for index in readers]
                        )
                        raise
                    pending = [index for index in pending if index not in opened_files]

            if self.auto_mkdir and mutating_paths:
                try:
                    self._ensure_file_parents(mutating_paths)
                except Exception as error:
                    _rebase_error(error, mutating_indices, mutating_paths)
                    raise
            open_group(pending)
            if mmap_discovered and any(
                modes[index][0] == "w" for index in mutating_indices
            ):
                # A differently named writer may have truncated the pinned
                # inode. Shorten its logical cache without remapping or
                # losing the earlier backing-file validation.
                attrs = group_fstat(
                    mmap_discovered,
                    [opened_files[index]._fd for index in mmap_discovered],
                )
                for index, attr in zip(mmap_discovered, attrs):
                    file = opened_files[index]
                    size = min(
                        file.size, _require_size(attr, paths[index], index=index)
                    )
                    file.size = size
                    file.cache.size = size
            files = [opened_files[index] for index in range(len(paths))]
            group = _BufferGroup(self, files)
        except BaseException as setup_error:
            # Constructors may release an original token. Cache setup may
            # also replace one while recovering, before a later stage fails.
            current = [file._fd for file in opened_files.values()]
            cleanup_error = self._client._close_setup_handles(
                fds + current, self.batch_size
            )
            local_error = _finish_group_files(opened_files.values())
            cleanup_error = cleanup_error or local_error
            if cleanup_error is not None:
                raise setup_error from cleanup_error
            raise
        group_exit = bool(files) and _stock_open_files(open_files, self)
        if any(f.compression is not None or "b" not in f.mode for f in open_files):
            wrapped = _WrappedFiles(files, open_files)
            try:
                opened = wrapped.wrap(group_exit=group_exit)
            except BaseException as error:
                try:
                    self.commit_many(wrapped)
                except BaseException as cleanup_error:
                    raise error from cleanup_error
                raise
        else:
            opened = files
            for open_file, file in zip(open_files, files):
                if "r" in open_file.mode:
                    open_file.fobjects = [file]
                elif group_exit:
                    open_file.fobjects = []
        if group_exit:
            group.retain_open_file_chains(open_files)
            # The context closes its returned cohort, even if another open
            # has reused the same entries and replaced their file objects.
            return _VectorOpenFiles(opened, group)
        return opened

    def commit_many(self, open_files):
        """Flush and close a list of files in one closev batch."""
        if isinstance(open_files, (_WrappedFiles, _VectorOpenFiles)):
            return open_files.group.finish()
        if isinstance(open_files, _OpenFileChains):
            return open_files.finish()
        error = None
        finalized_groups = set()
        for file in open_files:
            group = getattr(file, "_buffer_group", None)
            try:
                if group is None:
                    file.close()
                elif id(group) not in finalized_groups:
                    finalized_groups.add(id(group))
                    # Group finalization closes every owned handle, so flush
                    # every sibling and keep other groups on their own owner.
                    group.finish()
            except BaseException as exc:
                error = _prefer_group_write_error(error, exc)
        if error is not None:
            raise error

    # -- mutation ----------------------------------------------------------

    def mkdir(self, path, create_parents=True, **kwargs):
        internal = self._checked_strip_protocol(path)
        mode = kwargs.get("mode")
        mode = (self._default_dir_mode if mode is None else mode) & 0o7777
        if create_parents:
            if self.exists(internal):
                raise FileExistsError(errno.EEXIST, "File exists", internal)
            if mode == self._default_dir_mode:
                self._ensure_dirs([internal], verify_existing=True)
                return
            self._ensure_dirs([posixpath.dirname(internal) or "/"])
        with self._cache_mutation([internal], namespace=True, follow_final=False):
            self._client.mkdir(self._native_path(internal), mode)

    def makedirs(self, path, exist_ok=False):
        self._makedirs_batched([path], exist_ok)

    def _remove_checked(self, paths, *, directories):
        if self._native_has_typed_remove:
            self._client._remove_many_typed(paths, directories)
        else:
            self._client.remove_many(paths)

    def _mutation_path(self, path, index=None):
        # An empty spelling normalizes to "/", which may select an entire
        # configured prefix. Keep explicit "/" distinct.
        path = _path_string(path)
        if path == "":
            raise _oserror(errno.EINVAL, path, index=index)
        return self._checked_strip_protocol(path)

    def rmdir(self, path):
        internal = self._mutation_path(path)
        # Use the same capability-aware metadata path as rm and makedirs:
        # NFS/local retain no-follow semantics; SMB has no LSTAT capability.
        stats, errors = self._client.lstat_many([self._native_path(internal)])
        attrs = stats[0]
        if attrs is None:
            raise _oserror(errors.get(0, errno.EIO), internal)
        if attrs["type"] != "directory":
            raise NotADirectoryError(errno.ENOTDIR, "Not a directory", internal)
        with self._cache_mutation([internal], namespace=True, follow_final=False):
            self._remove_checked([self._native_path(internal)], directories=True)

    def rm_file(self, path):
        """Remove one non-directory path using the native vector primitive."""
        self.rm(path, recursive=False)

    def rm(self, path, recursive=False, maxdepth=None):
        if maxdepth is not None and maxdepth < 1:
            raise ValueError("maxdepth must be at least 1")
        if isinstance(path, (str, os.PathLike)):
            paths = [self._mutation_path(path)]
        else:
            paths = [self._mutation_path(p, i) for i, p in enumerate(path)]
        if recursive:
            for index, internal in enumerate(paths):
                if posixpath.normpath(self._native_path(internal)) == "/":
                    raise _oserror(
                        errno.EBUSY, internal, index=index if len(paths) > 1 else None
                    )
        with self._cache_mutation(paths, namespace=True, follow_final=False):
            if recursive:
                self._rm_recursive(paths, maxdepth=maxdepth)
            else:
                # Like LocalFileSystem, non-recursive rm must not remove
                # directories (lstat so symlinks-to-directories are removed as
                # links, matching os.remove).
                stats, errors = self._client.lstat_many(
                    [self._native_path(p) for p in paths]
                )
                first_error = None
                for i, s in enumerate(stats):
                    if i in errors or s is None:
                        if first_error is None:
                            first_error = (i, errors.get(i, errno.EIO))
                    elif s["type"] == "directory":
                        raise ValueError("Cannot delete directory, set recursive=True")
                if first_error is None:
                    self._remove_checked(
                        [self._native_path(p) for p in paths], directories=False
                    )
                    return
                # A failed classification cannot authorize removal of that
                # input, but validated siblings retain independent execution.
                active = [
                    i for i, s in enumerate(stats) if s is not None and i not in errors
                ]
                try:
                    if active:
                        self._remove_checked(
                            [self._native_path(paths[i]) for i in active],
                            directories=False,
                        )
                except Exception as error:
                    position = getattr(error, "index", None)
                    if (
                        not isinstance(position, int)
                        or isinstance(position, bool)
                        or not 0 <= position < len(active)
                    ):
                        raise
                    index = active[position]
                    # A lost REMOVE reply leaves mutation state uncertain.
                    if _is_uncertain_mutation(error) or index < first_error[0]:
                        _oserror(error, paths[index], index=index)
                        raise
                index, error = first_error
                raise _oserror(error, paths[index], index=index)

    def _rm_recursive(self, paths, maxdepth=None):
        """Recursively remove paths in child-first batches."""
        # Resolve parent aliases once per requested root. A final symlink
        # is an entry to remove, and distinct hard links are distinct names.
        canonical = {}
        if len(paths) > 1 and self.backend != "smb":
            canonical, _ = self._canonical_namespace_paths(paths)
        native_paths = [self._native_path(p) for p in paths]
        resolved_paths = [self._native_path(canonical.get(p, p)) for p in paths]
        lstats, lerrs = self._client.lstat_many(resolved_paths)
        if lerrs:
            i = min(lerrs)
            error = _oserror(lerrs[i], paths[i])
            if (
                native_paths[i] != resolved_paths[i]
                and isinstance(error, OSError)
                and error.errno is not None
            ):
                error.filename = paths[i]
            raise error

        def walk_for_removal(resolved, original, index, **kwargs):
            try:
                return self._client.walk(resolved, **kwargs)
            except OSError as error:
                if len(paths) > 1:
                    error.index = index
                    if error.errno is not None:
                        error.filename = self._internalize(original)
                raise

        remove_files = {}
        remove_dirs = {}
        for index, (root, native, resolved, attrs) in enumerate(
            zip(paths, native_paths, resolved_paths, lstats)
        ):
            if attrs is None:
                continue
            if attrs["type"] != "directory":
                remove_files.setdefault(resolved, (native, index))
                continue
            remove_dirs.setdefault(resolved, (native, index))
            if maxdepth is None:
                tree = walk_for_removal(resolved, native, index)
            else:
                tree = walk_for_removal(
                    resolved,
                    native,
                    index,
                    sort=True,
                    max_depth=min(self.walk_max_depth, maxdepth - 1),
                )
            root_depth = _depth(resolved)
            for _, entries in tree:
                for entry in entries:
                    name = entry["name"]
                    directory = entry["type"] == "directory"
                    if maxdepth is not None:
                        depth = _depth(name) - root_depth
                        if (
                            directory
                            and maxdepth > self.walk_max_depth + 1
                            and depth > self.walk_max_depth
                        ):
                            raise _oserror(errno.EFBIG, root)
                        if depth > maxdepth:
                            continue
                    original = (
                        name
                        if resolved == native
                        else posixpath.join(native, posixpath.relpath(name, resolved))
                    )
                    removals = remove_dirs if directory else remove_files
                    removals.setdefault(name, (original, index))

        if len(paths) > 1 and self._native_has_casefold_probe:
            fold_name = partial(_casefold_copy_name, linux=self.backend == "dummy")

            def fold_path(path):
                return tuple(map(fold_name, filter(None, path.split("/"))))

            folded_roots = sorted(map(fold_path, resolved_paths))
            if any(
                parent == child[: len(parent)]
                for parent, child in zip(folded_roots, folded_roots[1:])
            ):
                self._deduplicate_casefold_removals(remove_files, fold_path)
                self._deduplicate_casefold_removals(remove_dirs, fold_path)

        def remove_batch(batch, origins, *, directories):
            selected = list(batch)
            if not selected:
                return
            try:
                self._remove_checked(selected, directories=directories)
            except Exception as error:
                position = getattr(error, "index", None)
                if (
                    len(paths) > 1
                    and type(position) is int
                    and 0 <= position < len(selected)
                ):
                    original, index = origins[selected[position]]
                    error.index = index
                    if isinstance(error, OSError) and error.errno is not None:
                        error.filename = self._internalize(original)
                raise

        # A selected symlink may get unlinked before directories are removed.
        # Canonical dispatch keeps each selected descendant reachable.
        remove_batch(remove_files, remove_files, directories=False)
        ordered = sorted(remove_dirs, key=_depth, reverse=True)
        if maxdepth is not None:
            for directory in ordered:
                original, index = remove_dirs[directory]
                tree = walk_for_removal(
                    directory, original, index, sort=True, max_depth=0
                )
                if tree and not tree[0][1]:
                    remove_batch([directory], remove_dirs, directories=True)
        else:
            # Backends may run vector entries independently, so each wave has
            # only directories at the same depth.
            for _, directories in groupby(ordered, key=_depth):
                remove_batch(directories, remove_dirs, directories=True)

    def _deduplicate_casefold_removals(self, removals, fold_path):
        # READDIR preserves the requested root spelling. Entries discovered
        # from overlapping roots can name the same directory entry differently.
        potential = {}
        for path in removals:
            potential.setdefault(fold_path(path), []).append(path)
        candidates = {
            self._internalize(path): path
            for paths in potential.values()
            if len(paths) > 1 and len({removals[path][1] for path in paths}) > 1
            for path in paths
        }
        if not candidates:
            return

        def ignores_case(parent, path):
            try:
                return self._client._directory_ignores_case(self._native_path(parent))
            except NotImplementedError:
                return False
            except OSError as error:
                if error.errno in (errno.ENOTTY, errno.EOPNOTSUPP):
                    return False
                original, index = removals[candidates[path]]
                error.index = index
                if error.errno is not None:
                    error.filename = self._internalize(original)
                raise

        keys = self._canonical_entry_keys(candidates, ignores_case=ignores_case)
        if keys is None:
            return
        seen = set()
        for path, native in candidates.items():
            key = keys[path]
            if key in seen:
                del removals[native]
            else:
                seen.add(key)

    def mv(self, path1, path2, recursive=False, maxdepth=None, **kwargs):
        if isinstance(path1, list) or isinstance(path2, list):
            if not (
                isinstance(path1, list)
                and isinstance(path2, list)
                and len(path1) == len(path2)
            ):
                raise ValueError("path1 and path2 must both be lists of equal length")
            pairs = [
                (self._mutation_path(a, i), self._mutation_path(b, i))
                for i, (a, b) in enumerate(zip(path1, path2))
            ]
        else:
            src = self._mutation_path(path1)
            dst = self._mutation_path(path2)
            # Same-path moves still reach rename so a missing source cannot
            # report success. Do not reinterpret that directory as its child.
            if src != dst and self.isdir(dst):
                # Like shutil.move / base copy+rm: moving onto an existing
                # directory moves the source inside it.
                dst = posixpath.join(dst, posixpath.basename(src))
                entries, errors = self._client.lstat_many([self._native_path(dst)])
                if entries[0] is not None:
                    raise shutil.Error(f"Destination path {dst!r} already exists")
                if 0 in errors and _errno(errors[0]) != errno.ENOENT:
                    raise _oserror(errors[0], dst)
            pairs = [(src, dst)]
        with self._cache_mutation(
            [path for pair in pairs for path in pair],
            namespace=True,
            follow_final=False,
        ):
            self._client.rename_many(
                [(self._native_path(a), self._native_path(b)) for a, b in pairs]
            )

    def _copy_recursive(
        self, src, dst, symlinks=False, callback=DEFAULT_CALLBACK, on_error="raise"
    ):
        """Copy a directory tree with batched walk/mkdir/copy calls."""
        native_src = self._native_path(src)
        src = src.rstrip("/") or "/"
        dst = dst.rstrip("/") or "/"
        tree = self._client.walk(native_src)

        dest_dirs = {dst}
        pairs = []
        symlink_pairs = []
        followed_pairs = []
        unclassified_pairs = []
        for dir_native, entries in tree:
            dir_int = self._internalize(dir_native)
            rel = posixpath.relpath(dir_int, src)
            dest_dir = posixpath.join(dst, rel) if rel != "." else dst
            dest_dirs.add(dest_dir)
            for e in entries:
                child_int = self._internalize(e["name"])
                rel_child = posixpath.relpath(child_int, src)
                dest = posixpath.join(dst, rel_child) if rel_child != "." else dst
                if e["type"] == "directory":
                    dest_dirs.add(dest)
                elif e["type"] == "symlink" and symlinks:
                    symlink_pairs.append((child_int, dest))
                elif e["type"] == "symlink":
                    followed_pairs.append((child_int, dest))
                elif e["type"] == "file":
                    pairs.append((child_int, dest))
                else:
                    unclassified_pairs.append((child_int, dest))

        if followed_pairs:
            stats, _ = self._client.stat_many(
                [self._native_path(src) for src, _ in followed_pairs]
            )
            for pair, info in zip(followed_pairs, stats):
                if info is not None and info["type"] not in ("file", "directory"):
                    unclassified_pairs.append(pair)
                else:
                    # Retain native COPY's path errors and keep ordinary
                    # followed file links in the same batch as other files.
                    pairs.append(pair)

        callback.set_size(len(pairs) + len(symlink_pairs) + len(unclassified_pairs))
        self._ensure_dirs(list(dest_dirs))
        if self._copy_has_casefold_collision(dst for _, dst in pairs):
            # The new tree can inherit casefolding from its parent. Use the
            # paired planner only when destination spellings might coincide.
            self._copy_ordered_pairs(
                pairs,
                on_error,
                callback,
                symlinks=False,
                classify=False,
                set_callback_size=False,
            )
        else:
            self._copy_pairs(
                pairs,
                on_error,
                callback=callback,
                callback_is_parent=True,
                set_callback_size=False,
            )
        self._copy_symlink_pairs(symlink_pairs, on_error, callback)
        self._copy_classified_pairs(
            unclassified_pairs,
            on_error,
            callback,
            symlinks=symlinks,
            set_callback_size=False,
        )

    def cp_file(self, path1, path2, callback=DEFAULT_CALLBACK, **kwargs):
        """Copy a single file (or create a directory) between two paths."""
        callback = Callback.as_callback(callback)
        src = self._checked_strip_protocol(path1)
        dst = self._checked_strip_protocol(path2)
        info = self.info(src)
        if info["type"] == "directory":
            dst_stats, dst_errors = self._client.stat_many([self._native_path(dst)])
            if 0 in dst_errors and _errno(dst_errors[0]) != errno.ENOENT:
                raise _oserror(dst_errors[0], dst) from None
            if dst_stats[0] is not None and dst_stats[0]["type"] != "directory":
                raise FileExistsError(errno.EEXIST, "File exists", dst)
            self._ensure_dirs([dst])
            _complete_callback(callback, 0)
            return
        if info["type"] != "file":
            raise FileNotFoundError(src)
        parent = self._parent(dst)
        if self.auto_mkdir and parent not in ("", "/"):
            self._ensure_dirs([parent])
        self._copy_pairs([(src, dst)], "raise", callback=callback)

    def copy(
        self,
        path1,
        path2,
        recursive=False,
        maxdepth=None,
        on_error=None,
        callback=DEFAULT_CALLBACK,
        **kwargs,
    ):
        callback = Callback.as_callback(callback)
        preserve_links = kwargs.get("symlinks", False)
        # Convert scalar paths before checking their shape, retaining separators
        # used by fsspec to distinguish directory contents from the directory.
        path1 = _path_string(path1)
        path2 = _path_string(path2)
        if on_error is None:
            on_error = "ignore" if recursive else "raise"
        if not isinstance(path1, str) and not isinstance(path2, str):
            # Paired inputs must stay paired: expand_path sorts and deduplicates
            # source collections, which would change their destination mapping.
            path1, path2 = list(path1), list(path2)
            if len(path1) != len(path2):
                raise ValueError("path1 and path2 must be sequences of equal length")
            pairs = [
                (self._checked_strip_protocol(a), self._checked_strip_protocol(b))
                for a, b in zip(path1, path2)
            ]
            self._copy_ordered_pairs(
                pairs,
                on_error,
                callback,
                symlinks=preserve_links,
                classify=preserve_links,
            )
            return
        source_is_str = isinstance(path1, str)
        source_is_glob = (
            source_is_str
            and not kwargs.get("assume_literal")
            and has_magic(self._checked_strip_protocol(path1))
        )
        # Batched tree copy for the plain "directory -> new name" case.
        if (
            source_is_str
            and isinstance(path2, str)
            and not source_is_glob
            and recursive
            and maxdepth is None
            and not self._directory_operand(path1)
            and not self._directory_operand(path2)
        ):
            src = self._checked_strip_protocol(path1)
            dst = self._checked_strip_protocol(path2)
            metadata = (
                self._client.lstat_many if preserve_links else self._client.stat_many
            )
            stats, errors = metadata([self._native_path(src), self._native_path(dst)])
            if (
                preserve_links
                and stats[1] is not None
                and stats[1]["type"] == "symlink"
            ):
                # Source links must remain links, while a destination link to a
                # directory still has the ordinary copy-into-directory meaning.
                followed, follow_errors = self._client.stat_many(
                    [self._native_path(dst)]
                )
                stats[1] = followed[0]
                errors.pop(1, None)
                if 0 in follow_errors:
                    errors[1] = follow_errors[0]
            src_is_dir = stats[0] is not None and stats[0]["type"] == "directory"
            dst_is_dir = stats[1] is not None and stats[1]["type"] == "directory"
            if errors:
                i = min(errors)
                if _errno(errors[i]) != errno.ENOENT:
                    raise _oserror(errors[i], (src, dst)[i])
            if src_is_dir and stats[1] is not None and not dst_is_dir:
                raise FileExistsError(errno.EEXIST, "File exists", dst)
            if src_is_dir and not dst_is_dir:
                self._copy_recursive(
                    src,
                    dst,
                    preserve_links,
                    callback=callback,
                    on_error=on_error,
                )
                return
        # Resolve globs and trailing-slash/maxdepth cases like fsspec's base
        # implementation, then retain vectorized stat/copy operations and a
        # single parent callback for the complete transfer.
        from fsspec.implementations.local import trailing_sep
        from fsspec.utils import other_paths

        paths1 = self.expand_path(
            path1, recursive=recursive, maxdepth=maxdepth, **kwargs
        )
        if source_is_str and (not recursive or maxdepth is not None):
            if preserve_links:
                candidates = [p for p in paths1 if not trailing_sep(p)]
                stats, _ = self._client.lstat_many(
                    [
                        self._native_path(self._checked_strip_protocol(p))
                        for p in candidates
                    ]
                )
                paths1 = [
                    p
                    for p, info in zip(candidates, stats)
                    if info is None or info["type"] != "directory"
                ]
            else:
                paths1 = [p for p in paths1 if not (trailing_sep(p) or self.isdir(p))]
            if not paths1:
                callback.set_size(0)
                return
        source_is_file = len(paths1) == 1
        dest_is_dir = isinstance(path2, str) and (
            self._directory_operand(path2) or self.isdir(path2)
        )
        exists = source_is_str and (
            source_is_file
            if source_is_glob
            else dest_is_dir and not self._directory_operand(path1)
        )
        # Decode the destination before appending literal source names.
        # Otherwise a basename such as %61 would turn into a different file.
        if isinstance(path2, str):
            path2 = self._checked_strip_protocol(path2)
        paths2 = other_paths(paths1, path2, exists=exists, flatten=not source_is_str)
        pairs = [
            (self._checked_strip_protocol(a), self._checked_strip_protocol(b))
            for a, b in zip(paths1, paths2)
        ]
        self._copy_ordered_pairs(
            pairs, on_error, callback, symlinks=preserve_links, classify=True
        )

    def _copy_has_casefold_collision(self, paths):
        if not self._native_has_casefold_probe:
            return False
        fold_name = partial(_casefold_copy_name, linux=self.backend == "dummy")
        seen = set()
        for path in paths:
            # An opaque byte name does not affect a descendant's matching.
            key = tuple(map(fold_name, path.split("/")))
            if key in seen:
                return True
            seen.add(key)
        return False

    def _copy_ordered_pairs(
        self, pairs, on_error, callback, *, symlinks, classify, set_callback_size=True
    ):
        if set_callback_size:
            callback.set_size(len(pairs))
        if not pairs:
            return
        copy_errors = []
        destinations = [dst for _, dst in pairs]
        no_ids = [None] * len(pairs)
        for start, end in self._copy_batches(destinations, no_ids):
            stop = end
            while start < end:
                start += self._copy_lexical_batch(
                    pairs[start:stop],
                    start,
                    on_error,
                    callback,
                    symlinks,
                    classify,
                    copy_errors,
                )
                if symlinks and start < end:
                    stop = self._copy_prefix_after_link(pairs, start, end)
        if copy_errors:
            raise min(copy_errors, key=lambda error: error.index)

    def _copy_prefix_after_link(self, pairs, start, end):
        # Read classifications in bounded windows after a created link.
        # Keep the ordinary prefix and its adjacent link copies together.
        saw_link = False
        for offset in range(start, end, self.batch_size):
            stop = min(end, offset + self.batch_size)
            attrs, errors = self._copy_metadata(
                [source for source, _ in pairs[offset:stop]],
                range(offset, stop),
                symlinks=True,
            )
            for index, preserved in enumerate(
                self._preserved_copy_links(attrs, errors)
            ):
                if preserved:
                    saw_link = True
                elif saw_link:
                    return offset + index
        return end

    @staticmethod
    def _preserved_copy_links(attrs, errors):
        return (
            index not in errors and attr is not None and attr["type"] == "symlink"
            for index, attr in enumerate(attrs)
        )

    def _copy_lexical_batch(
        self, pairs, offset, on_error, callback, symlinks, classify, copy_errors
    ):
        sources, destinations = zip(*pairs)
        positions = list(range(offset, offset + len(pairs)))
        skipped_sources = set()
        if len(pairs) > 1:
            dest_indices = self._copy_destination_probe_indices(destinations)
            paths = sources + tuple(destinations[index] for index in dest_indices)
            input_positions = positions + [positions[index] for index in dest_indices]
            # SMB has no lstat adapter for ordinary copies. Real metadata
            # already follows names on that backend.
            preserve_metadata_links = symlinks or self.backend != "smb"
            attrs, errors = self._copy_metadata(
                paths, input_positions, symlinks=preserve_metadata_links
            )
            # Follow all destination links and the sources of ordinary copies.
            # Non-link paths keep their existing attrs from the same vector.
            links = [
                index
                for index, attr in enumerate(attrs)
                if (not symlinks or index >= len(pairs))
                and attr is not None
                and attr["type"] == "symlink"
            ]
            if links:
                followed, follow_errors = self._copy_metadata(
                    [paths[index] for index in links],
                    [input_positions[index] for index in links],
                )
                for slot, (index, attr) in enumerate(zip(links, followed)):
                    attrs[index] = attr
                    if slot in follow_errors:
                        errors[index] = follow_errors[slot]
            source_attrs = attrs[: len(pairs)]
            dest_attrs = [None] * len(pairs)
            for index, attr in zip(dest_indices, attrs[len(pairs) :]):
                dest_attrs[index] = attr
            creates_alias_parents = (
                classify
                and self._copy_has_casefold_collision(destinations)
                and any(
                    attr is not None and attr["type"] == "directory"
                    for attr in source_attrs
                )
            )
            skipped_sources = {
                index
                for index, error in errors.items()
                if index < len(pairs) and _errno(error) in (errno.ENOENT, errno.ENOTDIR)
            }
            skipped_sources.update(
                index
                for index, attr in enumerate(source_attrs)
                if attr is not None
                and not _is_copyable_source(
                    attr["type"], symlinks=symlinks, directories=classify
                )
            )
            dangling = any(
                index >= len(pairs)
                and dest_indices[index - len(pairs)] not in skipped_sources
                and attrs[index] is None
                for index in links
            )
            dest_ids = self._copy_destination_ids(
                destinations,
                dest_attrs,
                positions,
                dangling=dangling,
                creates_alias_parents=creates_alias_parents,
                skipped_sources=skipped_sources,
            )
        else:
            source_attrs, errors = self._copy_metadata(
                sources, positions, symlinks=symlinks
            )
            dest_ids = [None]

        for start, end in self._copy_batches(destinations, dest_ids):
            if start == 0:
                stats = source_attrs[:end]
                source_errors = {i: error for i, error in errors.items() if i < end}
            else:
                # Earlier copies can create or change a later source.
                stats, source_errors = self._copy_metadata(
                    sources[start:end],
                    range(offset + start, offset + end),
                    symlinks=symlinks,
                )
                if any(
                    index in skipped_sources
                    and attr is not None
                    and _is_copyable_source(
                        attr["type"], symlinks=symlinks, directories=classify
                    )
                    for index, attr in enumerate(stats, start)
                ):
                    # An earlier wave made a skipped source viable. It was
                    # excluded from alias planning. Replan the remaining inputs.
                    return start
            link_end = None
            if symlinks:
                for index, preserved in enumerate(
                    self._preserved_copy_links(stats, source_errors)
                ):
                    if preserved:
                        link_end = index + 1
                    elif link_end is not None:
                        break
                if link_end is not None:
                    # Complete consecutive links in order before moving on
                    # to files or directories that may resolve through them.
                    end = start + link_end
                    stats = stats[:link_end]
                    source_errors = {
                        index: error
                        for index, error in source_errors.items()
                        if index < link_end
                    }
            batch = pairs[start:end]
            alias_parents = {}
            if self.auto_mkdir:
                # A sibling may create an absent source. Its original ENOENT
                # must not turn into a destination-parent retry with new data.
                alias_parents.update(
                    (offset + start + index, None)
                    for index, error in source_errors.items()
                    if _errno(error) == errno.ENOENT
                )
                if len(batch) > 1:
                    current_dest_attrs = dest_attrs[start:end]
                    if start:
                        current_dest_attrs, _ = self._copy_metadata(
                            destinations[start:end], range(offset + start, offset + end)
                        )
                    alias_parents.update(
                        self._copy_alias_parents(
                            batch, stats, current_dest_attrs, offset + start
                        )
                    )
            if classify:
                self._copy_classified_pairs(
                    batch,
                    on_error,
                    callback,
                    symlinks=symlinks,
                    set_callback_size=False,
                    start=offset + start,
                    metadata=(stats, source_errors),
                    alias_parents=alias_parents,
                    copy_errors=copy_errors,
                )
            else:
                self._copy_paired_batch(
                    batch,
                    offset + start,
                    on_error,
                    callback,
                    stats,
                    alias_parents,
                    copy_errors,
                )

            if link_end is not None and end < len(pairs):
                # Resolve the remaining pairs after the new link is visible.
                return end
        return len(pairs)

    @staticmethod
    def _copy_alias_parents(pairs, sources, destinations, start):
        """Identify sources another file in the same batch may overwrite."""
        writer_paths = {}
        writer_ids = {}
        for index, ((source, dest), src, dst) in enumerate(
            zip(pairs, sources, destinations)
        ):
            if src is None or src["type"] != "file" or source == dest:
                continue
            source_id, dest_id = _copy_file_identity(src), _copy_file_identity(dst)
            if dest_id is not None:
                if dest_id == source_id:
                    continue  # The native same-file check rejects this writer.
                writer_ids[dest_id] = index
            writer_paths[dest] = index

        protected = {}
        for index, ((source, dest), src, dst) in enumerate(
            zip(pairs, sources, destinations)
        ):
            if src is None or src["type"] != "file":
                continue
            writers = (
                writer_paths.get(source),
                writer_ids.get(_copy_file_identity(src)),
            )
            if any(writer is not None and writer != index for writer in writers):
                protected[start + index] = (
                    posixpath.dirname(dest) if dst is None else None
                )
        return protected

    def _copy_destination_probe_indices(self, destinations):
        selected = range(len(destinations))
        if not self._native_has_empty_dir_probe or len(destinations) < 3:
            return selected
        parent = posixpath.dirname(destinations[0])
        if any(posixpath.dirname(path) != parent for path in destinations[1:]):
            return selected
        # A missing LOOKUP stops an NFS compound. One small READDIR can
        # prove an empty parent without probing every missing name.
        try:
            empty = self._client._directory_is_empty(self._native_path(parent))
        except NotImplementedError:
            return selected
        except OSError as error:
            if _is_transport_error(error) or error.errno is None:
                raise
            return selected
        return range(0) if empty else selected

    def _copy_destination_ids(
        self,
        destinations,
        attrs,
        positions,
        *,
        dangling,
        creates_alias_parents,
        skipped_sources,
    ):
        # A rejected source cannot write through an existing destination.
        identities = [
            None if index in skipped_sources else _copy_file_identity(attr)
            for index, attr in enumerate(attrs)
        ]
        directory_casefold = {}
        fold_name = partial(_casefold_copy_name, linux=self.backend == "dummy")

        def ignores_case(parent, index, path):
            # Ask only when differently spelled names might alias. A false
            # split can change the source snapshot of a case-sensitive batch.
            if not self._native_has_casefold_probe:
                return False
            if parent not in directory_casefold:
                try:
                    insensitive = self._client._directory_ignores_case(
                        self._native_path(parent)
                    )
                except (OSError, NotImplementedError) as error:
                    if (
                        self.backend == "nfs"
                        or _is_transport_error(error)
                        or (isinstance(error, OSError) and error.errno is None)
                    ):
                        raise _oserror(error, path, index=positions[index])
                    insensitive = False
                directory_casefold[parent] = insensitive
            return directory_casefold[parent]

        def assign_canonical(candidates, *, follow_final=False):
            if not candidates:
                return
            path_indices = {}
            for index in candidates:
                path_indices.setdefault(destinations[index], index)
            keys = self._canonical_entry_keys(
                path_indices,
                follow_final=follow_final,
                ignores_case=lambda parent, path: ignores_case(
                    parent, path_indices[path], path
                ),
            )
            for index in candidates:
                path = destinations[index]
                if keys is None:
                    name = None if follow_final else posixpath.basename(path)
                    identities[index] = (None, name)
                else:
                    identities[index] = keys[path]

        if dangling:
            assign_canonical(
                [
                    index
                    for index, attr in enumerate(attrs)
                    if attr is None and index not in skipped_sources
                ],
                follow_final=True,
            )
            return identities
        missing = {}
        for index, (path, attr) in enumerate(zip(destinations, attrs)):
            if attr is None and index not in skipped_sources:
                name = posixpath.basename(path)
                key = fold_name(name) if self._native_has_casefold_probe else name
                missing.setdefault(key, []).append(index)
        # New leaves have no inode. Repeated names and confirmed case-insensitive
        # spellings can identify one new file under an aliased parent.
        parents = {}
        potential_aliases = []
        for folded, indices in missing.items():
            if len(indices) < 2:
                continue
            names = {posixpath.basename(destinations[index]) for index in indices}
            for index in indices:
                parent, name = posixpath.split(destinations[index])
                parents.setdefault(parent, positions[index])
                potential_aliases.append(
                    (index, parent, name, folded if len(names) > 1 else None)
                )
        if parents:
            parent_paths = list(parents)
            parent_attrs, _ = self._copy_metadata(parent_paths, list(parents.values()))
            parent_ids = {
                path: _handle_identity(attr)
                for path, attr in zip(parent_paths, parent_attrs)
                if attr is not None and attr["type"] == "directory"
            }
            case_variants = {}
            for _, parent, name, folded in potential_aliases:
                parent_id = parent_ids.get(parent)
                if parent_id is not None and folded is not None:
                    case_variants.setdefault((parent_id, folded), set()).add(name)

            unresolved = []
            for index, parent, name, folded in potential_aliases:
                parent_id = parent_ids.get(parent)
                if parent_id is not None:
                    if (
                        folded is not None
                        and len(case_variants[parent_id, folded]) > 1
                        and ignores_case(parent, index, destinations[index])
                    ):
                        name = folded
                    identities[index] = (parent_id, (name,))
                elif self.auto_mkdir or creates_alias_parents:
                    # Expanded tree copies create their classified directory
                    # pairs even when auto_mkdir is disabled.
                    unresolved.append(index)
            assign_canonical(unresolved)
        return identities

    def _copy_metadata(self, paths, positions, *, symlinks=False):
        metadata = self._client.lstat_many if symlinks else self._client.stat_many
        try:
            return metadata([self._native_path(path) for path in paths])
        except Exception as error:
            _rebase_error(error, positions, paths)
            raise

    @staticmethod
    def _copy_batches(destinations, identities):
        start = 0
        seen = set()
        for index, (dst, identity) in enumerate(zip(destinations, identities)):
            # The vector backend can write buffered and streamed copies in
            # different orders. Separate writes to the same path or object.
            if dst in seen or (identity is not None and identity in seen):
                yield start, index
                start = index
                seen.clear()
            seen.add(dst)
            if identity is not None:
                seen.add(identity)
        yield start, len(destinations)

    def _copy_paired_batch(
        self, pairs, start, on_error, callback, stats, alias_parents, copy_errors
    ):
        # Check special sources before native COPY can open a FIFO.
        # Native COPY retains its existing per-item path errors.
        pending = []
        positions = []
        first_special = None
        for index, (pair, info) in enumerate(zip(pairs, stats), start):
            if info is not None and not _is_copyable_source(info["type"]):
                callback.relative_update()
                if first_special is None:
                    first_special = FileNotFoundError(pair[0])
                    first_special.index = index
            else:
                pending.append(pair)
                positions.append(index)
        prior_errors = len(copy_errors)
        self._copy_pairs(
            pending,
            on_error,
            callback=callback,
            callback_is_parent=True,
            set_callback_size=False,
            positions=positions,
            alias_parents=alias_parents,
            copy_errors=copy_errors,
        )
        if (
            first_special is not None
            and on_error == "raise"
            and len(copy_errors) == prior_errors
        ):
            copy_errors.append(first_special)

    def _copy_classified_pairs(
        self,
        pairs,
        on_error,
        callback,
        symlinks=False,
        *,
        set_callback_size=True,
        start=0,
        metadata=None,
        alias_parents=None,
        copy_errors=None,
    ):
        if set_callback_size:
            callback.set_size(len(pairs))
        if not pairs:
            return
        if metadata is None:
            metadata = self._copy_metadata(
                [src for src, _ in pairs],
                range(start, start + len(pairs)),
                symlinks=symlinks,
            )
        stats, errors = metadata
        file_pairs = []
        file_indices = []
        dir_pairs = []
        dir_indices = []
        symlink_pairs = []
        symlink_indices = []
        first_error = None
        for i, ((src, dst), stat) in enumerate(zip(pairs, stats)):
            if i in errors:
                callback.relative_update()
                if on_error == "raise" and first_error is None:
                    first_error = _oserror(errors[i], src, index=start + i)
            elif stat is not None and stat["type"] == "directory":
                dir_pairs.append((src, dst))
                dir_indices.append(start + i)
            elif stat is not None and stat["type"] == "file":
                file_pairs.append((src, dst))
                file_indices.append(start + i)
            elif symlinks and stat is not None and stat["type"] == "symlink":
                symlink_pairs.append((src, dst))
                symlink_indices.append(start + i)
            else:
                callback.relative_update()
                if on_error == "raise" and first_error is None:
                    first_error = FileNotFoundError(src)
                    first_error.index = start + i
        if dir_pairs:
            try:
                self._makedirs_batched([dst for _, dst in dir_pairs], exist_ok=True)
            except Exception as error:
                positions = {}
                for index, (_, destination) in zip(dir_indices, dir_pairs):
                    positions.setdefault(destination, index)
                _rebase_error(error, list(positions.values()), list(positions))
                raise
            for src, dst in dir_pairs:
                _complete_child(callback, src, dst, 0)
        self._copy_pairs(
            file_pairs,
            on_error,
            callback=callback,
            callback_is_parent=True,
            set_callback_size=False,
            positions=file_indices,
            alias_parents=alias_parents,
            copy_errors=copy_errors,
        )
        self._copy_symlink_pairs(
            symlink_pairs, on_error, callback, positions=symlink_indices
        )
        if first_error is not None:
            if copy_errors is None:
                raise first_error
            copy_errors.append(first_error)

    def _copy_symlink_pairs(self, pairs, on_error, callback, *, positions=None):
        """Copy stored targets without following links or adding the root twice."""
        if not pairs:
            return
        # Like shutil.copyfile, reject identical objects even when preserving
        # the source link. Batch the followed identity probes across all pairs.
        try:
            stats, _ = self._client.stat_many(
                [self._native_path(path) for pair in pairs for path in pair]
            )
        except Exception as error:
            _rebase_error(
                error,
                [
                    index if positions is None else positions[index]
                    for index in range(len(pairs))
                    for _ in range(2)
                ],
                [path for pair in pairs for path in pair],
            )
            raise
        for index, (src, dst) in enumerate(pairs):
            try:
                source, destination = stats[2 * index : 2 * index + 2]
                if source is not None and destination is not None:
                    identity = _handle_identity(source)
                    if src == dst or (
                        identity is not None
                        and identity == _handle_identity(destination)
                    ):
                        raise shutil.SameFileError(
                            f"{src!r} and {dst!r} are the same file"
                        )
                target = self.readlink(src)
                parent = posixpath.dirname(dst)
                if self.auto_mkdir and parent not in ("", "/"):
                    self._ensure_dirs([parent])
                with self._cache_mutation([dst], namespace=True, follow_final=False):
                    self._client.symlink(target, self._native_path(dst))
            except (OSError, NotImplementedError, shutil.SameFileError) as error:
                _oserror(
                    error, dst, index=index if positions is None else positions[index]
                )
                # Never suppress or replay an ambiguous link creation.
                if _is_uncertain_mutation(error):
                    raise
                callback.relative_update()
                if on_error == "raise":
                    raise
            else:
                _complete_child(callback, src, dst, 0)

    cp = copy

    def _copy_pairs(
        self,
        pairs,
        on_error,
        callback=None,
        callback_is_parent=False,
        set_callback_size=True,
        positions=None,
        alias_parents=None,
        copy_errors=None,
    ):
        if callback is not None and set_callback_size and callback_is_parent:
            callback.set_size(len(pairs))
        if not pairs:
            return
        with self._cache_mutation([dst for _, dst in pairs], namespace=True):
            native_pairs = [
                (self._native_path(a), self._native_path(b)) for a, b in pairs
            ]

            copied = None
            errors = {}

            def copy_batch(batch, indices):
                try:
                    return self._client.copy_many(batch)
                except Exception as error:
                    _rebase_error(
                        error,
                        (
                            indices
                            if positions is None
                            else [positions[i] for i in indices]
                        ),
                        [pairs[i][0] for i in indices],
                    )
                    completed = [None] * len(pairs) if copied is None else copied
                    for slot, count in getattr(error, "_completed_copies", ()):
                        if (
                            type(slot) is int
                            and 0 <= slot < len(indices)
                            and type(count) is int
                            and count >= 0
                        ):
                            index = indices[slot]
                            completed[index] = count
                            errors.pop(index, None)
                    report_progress(completed, errors, error)
                    raise

            def report_progress(copied, errors, primary=None):
                if callback is None:
                    return
                try:
                    for i, (src, dst) in enumerate(pairs):
                        if i in errors or copied[i] is None:
                            if primary is None and callback_is_parent:
                                callback.relative_update()
                        elif callback_is_parent:
                            _complete_child(callback, src, dst, copied[i])
                        else:
                            _complete_callback(callback, copied[i])
                except BaseException as callback_error:
                    if primary is not None and primary is not callback_error:
                        raise primary from callback_error
                    raise

            def stop_on_uncertain_reply(copied, errors):
                index = min(
                    (i for i, error in errors.items() if _is_uncertain_mutation(error)),
                    default=None,
                )
                if index is not None:
                    error = _oserror(
                        errors[index],
                        pairs[index][0],
                        index=index if positions is None else positions[index],
                    )
                    report_progress(copied, errors, error)
                    raise error

            protected = set()
            setup_errors = {}
            if alias_parents:
                parent_errors = {}
                for index, position in enumerate(
                    range(len(pairs)) if positions is None else positions
                ):
                    if position not in alias_parents:
                        continue
                    protected.add(index)
                    parent = alias_parents[position]
                    if parent is None or (parent == "/" and not self._root):
                        continue
                    if parent not in parent_errors:
                        try:
                            self._ensure_dirs([parent])
                        except (OSError, NotImplementedError) as error:
                            if isinstance(error, OSError) and error.errno is None:
                                error.index = position
                                raise
                            if _is_uncertain_mutation(error):
                                _oserror(error, parent, index=position)
                                raise
                            parent_errors[parent] = _oserror(error, parent)
                        else:
                            parent_errors[parent] = None
                    if parent_errors[parent] is not None:
                        setup_errors[index] = parent_errors[parent]

            if setup_errors:
                selected = [
                    index for index in range(len(pairs)) if index not in setup_errors
                ]
                copied = [None] * len(pairs)
                errors = setup_errors
                if selected:
                    data, failures = copy_batch(
                        [native_pairs[index] for index in selected], selected
                    )
                    for index, result in zip(selected, data):
                        copied[index] = result
                    errors.update(
                        (selected[index], error) for index, error in failures.items()
                    )
            else:
                copied, errors = copy_batch(native_pairs, range(len(pairs)))
            stop_on_uncertain_reply(copied, errors)
            missing = []
            if self.auto_mkdir:
                missing = sorted(
                    index
                    for index, code in errors.items()
                    if index not in protected
                    and _errno(code) == errno.ENOENT
                    and not getattr(code, "bytes_written", 0)
                )
                if missing:
                    # ENOENT may have come from the source rather than the
                    # destination parent. Confirm only the failed sources.
                    try:
                        stats, _ = self._client.stat_many(
                            [native_pairs[index][0] for index in missing]
                        )
                    except Exception as error:
                        _rebase_error(
                            error,
                            (
                                missing
                                if positions is None
                                else [positions[i] for i in missing]
                            ),
                            [pairs[index][0] for index in missing],
                        )
                        report_progress(copied, errors, error)
                        raise
                    missing = [
                        index
                        for index, info in zip(missing, stats)
                        if info is not None and info["type"] in ("file", "directory")
                    ]
            if missing:
                # Retry only missing destination parents. Leave successes and
                # unrelated failures from the original batch alone.
                parents = {
                    posixpath.dirname(native_pairs[index][1]) for index in missing
                }
                internal_parents = [
                    self._internalize(parent)
                    for parent in sorted(parents)
                    if parent not in ("", "/")
                ]
                parent_errors = {}

                def fatal_parent_error(error, parents):
                    if (
                        isinstance(error, OSError)
                        and error.errno is not None
                        and not _is_uncertain_mutation(error)
                    ):
                        return False
                    destinations = [pairs[index][1] for index in missing]
                    self._rebase_directory_error(error, parents, destinations)
                    _rebase_error(
                        error,
                        (
                            missing
                            if positions is None
                            else [positions[index] for index in missing]
                        ),
                        destinations,
                    )
                    report_progress(copied, errors, error)
                    return True

                try:
                    self._ensure_dirs(internal_parents)
                except (OSError, NotImplementedError) as error:
                    if fatal_parent_error(error, internal_parents):
                        raise
                    # Only a semantic failure needs parent-by-parent recovery.
                    # A bad parent must not block independent successful copies
                    # or bypass the original per-item error policy.
                    for parent in internal_parents:
                        try:
                            self._ensure_dirs([parent])
                        except (OSError, NotImplementedError) as failure:
                            if fatal_parent_error(failure, [parent]):
                                raise
                            parent_errors[parent] = failure
                ready = []
                for index in missing:
                    parent = self._internalize(
                        posixpath.dirname(native_pairs[index][1])
                    )
                    if parent in parent_errors:
                        errors[index] = parent_errors[parent]
                    else:
                        ready.append(index)
                if ready:
                    retried, retry_errors = copy_batch(
                        [native_pairs[index] for index in ready], ready
                    )
                    for position, index in enumerate(ready):
                        copied[index] = retried[position]
                        errors.pop(index, None)
                    errors.update(
                        {
                            ready[position]: code
                            for position, code in retry_errors.items()
                        }
                    )
                    stop_on_uncertain_reply(copied, errors)
            report_progress(copied, errors)
            if errors:
                i = min(errors)
                index = i if positions is None else positions[i]
                if _errno(errors[i]) == _ERR_SAME_FILE:
                    src, dst = pairs[i]
                    exc = shutil.SameFileError(f"{src!r} and {dst!r} are the same file")
                    exc.index = index
                else:
                    exc = _oserror(errors[i], pairs[i][0], index=index)
                if on_error == "raise":
                    if copy_errors is None:
                        raise exc
                    copy_errors.append(exc)

    def touch(self, path, truncate=True, **kwargs):
        internal = self._checked_strip_protocol(path)
        if truncate:
            self._write_batch([internal], [b""])
            return
        stage_create = False
        with self._cache_mutation([internal], namespace=True):
            native = self._native_path(internal)
            try:
                self._client.touch(native)
            except FileNotFoundError:
                if self._intrans:
                    stage_create = True
                else:
                    if self.auto_mkdir:
                        self._ensure_dirs([posixpath.dirname(internal)])
                    # The name may now exist. Empty nontruncating writes also
                    # preserve the target of a symlink installed by another writer.
                    self._client.write_many([native], [b""], truncate=False)
                    self._client.touch(native)

        # Existing staged content already creates this name. Enroll an
        # exclusive create only after the native touch and its cache guard.
        if stage_create:
            # Parent aliases cannot change the leaf name. Avoid probing
            # every staged parent on each distinct touch in a transaction.
            def leaf_key(path):
                name = posixpath.basename(path)
                if self._native_has_casefold_probe:
                    return _casefold_copy_name(name, linux=self.backend == "dummy")
                return name

            leaf = leaf_key(internal)
            pending = set()
            for file in self.transaction.files:
                if not file._pending_publication:
                    continue
                if file.path == internal:
                    return
                if leaf_key(file.path) == leaf:
                    pending.add(file.path)
            if pending:
                keys = self._transaction_entry_keys([internal, *pending])
                if any(keys[path] == keys[internal] for path in pending):
                    return
            self._write_batch([internal], [b""], mode="create")

    def symlink(self, target, path, **kwargs):
        target = _path_string(target)
        protocols = type(self).protocol
        if isinstance(protocols, str):
            protocols = (protocols,)
        scheme, _, suffix = target.partition(":")
        if target.startswith("/") or (
            scheme.lower() in protocols and suffix.startswith("/")
        ):
            # Registered URL targets and absolute names use the configured
            # root. Relative names (including ordinary colon names) stay literal.
            self._check_authority(target)
            target = self._decode_path(target)
            # A parent can traverse a symlink before climbing. Folding it
            # lexically would change the referent, and prefixing a configured
            # root could let the stored target climb above that root.
            if ".." in target.split("/"):
                raise ValueError("absolute symlink target contains '..'")
            target = self._native_path(target)
        internal = self._checked_strip_protocol(path)
        with self._cache_mutation([internal], namespace=True, follow_final=False):
            self._client.symlink(target, self._native_path(internal))

    def readlink(self, path):
        return self._client.readlink(
            self._native_path(self._checked_strip_protocol(path))
        )

    def hardlink(self, src, dst):
        # LINK updates the source inode, including the symlink inode when
        # the source is a symlink.
        with self._cache_mutation([src, dst], namespace=True, follow_final=False):
            self._client.hardlink(
                self._native_path(self._checked_strip_protocol(src)),
                self._native_path(self._checked_strip_protocol(dst)),
            )

    # -- traversal ---------------------------------------------------------

    def _walk_entries(self, infos):
        dirs = {}
        files = {}
        for info in infos:
            path = self._checked_strip_protocol(info["name"])
            name = posixpath.basename(path.rstrip("/"))
            entries = dirs if info["type"] == "directory" else files
            entries[name] = dict(info)
        return dirs, files

    def walk(self, path, maxdepth=None, topdown=True, on_error="omit", **kwargs):
        if maxdepth is not None and maxdepth < 1:
            raise ValueError("maxdepth must be at least 1")
        detail = kwargs.pop("detail", False)
        refresh = kwargs.pop("refresh", False)
        internal = self._checked_strip_protocol(path)
        tree = (
            None if refresh or topdown else self._cached_walk_tree(internal, maxdepth)
        )
        if tree is None:
            if not topdown or refresh:
                self.invalidate_cache(internal)
            if topdown:
                # Fetch each directory only after its parent has been yielded.
                # This lets callers prune the mutable dirs collection before
                # an inaccessible or expensive child is listed.
                root_depth = _depth(internal)
                requested_depth = None if maxdepth is None else maxdepth - 1
                descend_limit = (
                    self.walk_max_depth
                    if requested_depth is None
                    else min(self.walk_max_depth, requested_depth)
                )
                hard_limit = (
                    requested_depth is None or requested_depth > self.walk_max_depth
                )
                pending = [internal]
                budget = _WalkBudget(self, internal)
                while pending:
                    directory = pending.pop()
                    budget.sync()
                    prepaid = directory in budget.prefetched
                    try:
                        if prepaid:
                            infos = self.ls(directory, detail=True, _walk_budget=budget)
                        elif (
                            directory == internal
                            and self._cached_listing(directory) is None
                        ):
                            try:
                                root_tree = self._native_walk_tree(
                                    internal,
                                    self._dircache_epoch_snapshot(),
                                    maxdepth=1,
                                )
                            except OSError as error:
                                if getattr(error, "errno", None) == errno.EFBIG:
                                    raise
                                infos = self.ls(
                                    directory, detail=True, _walk_budget=budget
                                )
                            else:
                                infos = (
                                    root_tree[0][1]
                                    if root_tree
                                    else self.ls(
                                        directory, detail=True, _walk_budget=budget
                                    )
                                )
                        else:
                            infos = self.ls(directory, detail=True, _walk_budget=budget)
                    except OSError as error:
                        if getattr(error, "errno", None) == errno.EFBIG:
                            raise
                        if on_error == "raise":
                            raise
                        if callable(on_error):
                            on_error(error)
                        continue
                    if not prepaid:
                        budget.account(infos)
                    if (
                        directory == internal
                        and len(infos) == 1
                        and infos[0]["type"] != "directory"
                        and self._checked_strip_protocol(infos[0]["name"]) == internal
                    ):
                        file_info = dict(infos[0])
                        files = {"": file_info} if detail else [""]
                        yield internal, {} if detail else [], files
                        return
                    dirs, files = self._walk_entries(infos)
                    children_by_name = {
                        name: posixpath.join(directory, name) for name in dirs
                    }
                    yielded_dirs = dirs if detail else list(dirs)
                    yielded_files = files if detail else list(files)
                    yield directory, yielded_dirs, yielded_files
                    children = [
                        children_by_name[name]
                        for name in yielded_dirs
                        if name in children_by_name
                    ]
                    if _depth(directory) - root_depth >= descend_limit:
                        if hard_limit and children:
                            raise _oserror(errno.EFBIG, self._fullpath(internal))
                        if not hard_limit:
                            continue
                    self._prefetch_walk_children(children, on_error, budget)
                    pending.extend(reversed(children))
                return
            # Bottom-up order requires discovering all descendants before the
            # first result can be yielded, so retain the native bulk traversal.
            fill_epoch = self._dircache_epoch_snapshot()
            try:
                tree = self._native_walk_tree(internal, fill_epoch, maxdepth=maxdepth)
            except OSError as error:
                if getattr(error, "errno", None) == errno.EFBIG:
                    raise
                try:
                    info = self._info_of_type(internal, "file")
                except OSError as probe_error:
                    if getattr(probe_error, "errno", None) == errno.EFBIG:
                        raise
                    if on_error == "raise":
                        raise
                    if callable(on_error):
                        on_error(probe_error)
                    tree = []
                else:
                    if info is not None:
                        _WalkBudget(self, internal).account([info])
                        files = {"": info} if detail else [""]
                        yield internal, {} if detail else [], files
                        return
                    elif on_error == "raise":
                        raise
                    else:
                        tree = self._best_effort_walk_tree(internal, maxdepth, on_error)
        by_dir = {}
        for directory, infos in tree:
            by_dir[directory] = self._walk_entries(infos)
        root_depth = _depth(internal)
        depth_limit = None if maxdepth is None else root_depth + maxdepth - 1
        visible = {
            directory
            for directory in by_dir
            if depth_limit is None or _depth(directory) <= depth_limit
        }
        order = []
        pending = [(internal, False)]
        while pending:
            directory, visited = pending.pop()
            if directory not in visible:
                continue
            if visited:
                order.append(directory)
                continue
            pending.append((directory, True))
            children = [
                child
                for info in by_dir[directory][0].values()
                if (child := self._checked_strip_protocol(info["name"])) in visible
            ]
            pending.extend((child, False) for child in reversed(children))
        for directory in order:
            dirs, files = by_dir[directory]
            if not detail:
                dirs = list(dirs)
                files = list(files)
            yield directory, dirs, files

    def find(self, path, maxdepth=None, withdirs=False, detail=False, **kwargs):
        internal = self._checked_strip_protocol(path)
        root_depth = _depth(internal)
        out = {}
        if withdirs and internal != "":
            info = self._info_of_type(internal, "directory", "file")
            if info is not None:
                out[internal] = info
        for _, dirs, files in self.walk(
            internal, maxdepth=maxdepth, detail=True, **kwargs
        ):
            for info in chain(files.values(), dirs.values() if withdirs else ()):
                full = self._checked_strip_protocol(info["name"])
                if maxdepth is not None and _depth(full) > root_depth + maxdepth:
                    continue
                out[full] = dict(info)
        if (
            not out
            and not withdirs
            and (info := self._info_of_type(internal, "file")) is not None
        ):
            out[internal] = info
        names = sorted(out)
        if not detail:
            return names
        return {n: out[n] for n in names}

    def du(self, path, total=True, maxdepth=None, withdirs=False, **kwargs):
        internal = self._checked_strip_protocol(path)
        root_depth = _depth(internal)
        max_entry_depth = None if maxdepth is None else root_depth + maxdepth
        sizes = {}
        if withdirs:
            info = self._info_of_type(internal, "directory", "file")
            if info is not None:
                sizes[info["name"]] = info.get("size") or 0
        for _, dirs, files in self.walk(
            internal, maxdepth=maxdepth, detail=True, **kwargs
        ):
            for info in chain(files.values(), dirs.values() if withdirs else ()):
                entry = self._checked_strip_protocol(info["name"])
                if max_entry_depth is None or _depth(entry) <= max_entry_depth:
                    sizes[info["name"]] = info.get("size") or 0
        if (
            not sizes
            and not withdirs
            and (info := self._info_of_type(internal, "file")) is not None
        ):
            sizes[info["name"]] = info.get("size") or 0
        if total:
            return sum(sizes.values())
        return sizes
