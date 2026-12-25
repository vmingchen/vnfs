"""NFS-specific facade over the shared VFSI fsspec engine."""

import errno
import inspect
import operator
import os
from collections import deque
from concurrent.futures import CancelledError, ThreadPoolExecutor
from contextlib import ExitStack
from threading import Lock

from vfsi_fsspec import VfsiFile
from vfsi_fsspec import VfsiFileSystem as _VfsiFileSystem
from vfsi_fsspec._fs import (
    _can_reconnect,
    _close_reader_on_exit,
    _handle_identity,
    _RawVfsiFile,
    _stale_handle_error,
)

from . import _native
from ._metrics import Metrics, snapshot

try:
    from vfsi_fsspec._fs import _prepend_read_prefix
except ImportError:
    # Retain compatibility with the released minimum shared engine.
    def _prepend_read_prefix(error, prefix, offset):
        error.read_prefix = bytes(prefix) + getattr(error, "read_prefix", b"")
        error.read_offset = offset
        if not hasattr(error, "read_eof"):
            error.read_eof = False
        if getattr(error, "failure_state", None) == "not_attempted":
            error.failure_state = "failed"


try:
    from vfsi_fsspec._fs import _same_host
except ImportError:
    # Earlier shared engines compared host spellings by case alone.
    def _same_host(first, second):
        return first.casefold() == second.casefold()


def _positive_index(value, name):
    if not isinstance(value, bool):
        try:
            index = operator.index(value)
        except TypeError:
            pass
        else:
            if index > 0:
                return index
    raise ValueError(f"{name} must be a positive integer")


class _LegacyLocalPipelineReader(_RawVfsiFile):
    """Preflight reopens for shared engines without nonblocking OPEN."""

    def _ensure_open(self):
        if not self.closed:
            client = self.fs._client
            client.ensure_ready()
            if self._fd is None or not client.descriptor_valid(self._fd):
                if self._identity is None:
                    raise _stale_handle_error(self.path)
                try:
                    attrs = client.stat(self.fs._native_path(self.path))
                except FileNotFoundError:
                    raise _stale_handle_error(self.path) from None
                if attrs["type"] != "file" or _handle_identity(attrs) != self._identity:
                    raise _stale_handle_error(self.path)
        return super()._ensure_open()


class Nfs4FileSystem(_VfsiFileSystem):
    """Vectorized NFSv4 filesystem, with a local dummy backend for testing."""

    protocol = "nfs4"
    _native_module = _native
    _supported_backends = frozenset({"nfs", "dummy"})

    @classmethod
    def _get_kwargs_from_urls(cls, urlpath):
        options = super()._get_kwargs_from_urls(urlpath)
        if not hasattr(_VfsiFileSystem, "_url_authority"):
            # Released shared engines use the host option to check paths.
            return options
        # fsspec merges URL and explicit options before calling the adapter
        # and compares duplicate values case-sensitively.
        host = options.get("host")
        return {"_url_host": host} if host is not None else {}

    def __init__(self, *args, mount=None, metrics=False, **kwargs):
        """Optionally infer a direct NFS connection from a Linux mounted directory.

        The directory becomes this instance's remote root. Discovery is pinned
        for pooled connections and reconnects; it does not share kernel caches.
        """
        if "_mount_config" in kwargs:
            raise ValueError("_mount_config is internal; use mount= instead")
        url_host = kwargs.pop("_url_host", None)
        if url_host is not None:
            host = args[0] if args else kwargs.setdefault("host", url_host)
            if not isinstance(host, str) or not _same_host(host, url_host):
                raise ValueError(
                    f"URL authority {url_host!r} does not match filesystem host {host!r}"
                )
        if (
            "cache_engine" in kwargs or "cache_memory_bytes" in kwargs
        ) and "cache_engine" not in inspect.signature(
            _VfsiFileSystem.__init__
        ).parameters:
            raise ImportError("cache_engine requires matching vfsi-fsspec support")
        if ("cache_dir" in kwargs or "cache_max_bytes" in kwargs) and (
            "cache_dir" not in inspect.signature(_VfsiFileSystem.__init__).parameters
        ):
            raise ImportError(
                "native data caching requires matching vfsi-fsspec support"
            )
        self.mount = None
        self.read_only = False
        if mount is not None:
            mount = os.fspath(mount)
            if not os.path.isabs(mount):
                raise ValueError("mount= must be an absolute path")
            if (
                "_mount_config"
                not in inspect.signature(_VfsiFileSystem.__init__).parameters
            ):
                raise ImportError(
                    "mount= requires a vfsi-fsspec build with mount configuration support; upgrade vfsi-fsspec alongside nfs4fs"
                )
            conflicts = {
                "host",
                "root",
                "auth",
                "minor_version",
                "service_principal",
                "dummy_root",
                "backend",
                "share",
                "username",
                "password",
                "domain",
            }
            supplied = sorted(conflicts.intersection(kwargs))
            if args or supplied:
                raise ValueError(
                    "mount= cannot be combined with explicit connection options"
                    + (": " + ", ".join(supplied) if supplied else "")
                )
            config = self._native_module.discover_mount(mount)
            self.mount = os.fspath(config.local_path)
            self.read_only = config.read_only
            kwargs.update(
                host=config.host,
                root="",
                auth="auth_sys",
                minor_version=config.minor_version,
                _mount_config=config,
            )
        if type(metrics) is not bool:
            raise TypeError("metrics must be a bool")
        self._metrics = None
        if metrics:
            if not hasattr(_VfsiFileSystem, "_observer_factory"):
                raise ImportError("metrics require upgrading vfsi-fsspec with nfs4fs")
            self._metrics = Metrics()
            self._observer_factory = self._metrics.add_slot
        super().__init__(*args, **kwargs)

    def _reset_cache_locks(self):
        super()._reset_cache_locks()
        if self._metrics is not None:
            self._metrics.reset()

    def _cached_listing(self, internal):
        listing = super()._cached_listing(internal)
        if self._metrics is not None and self.dircache.use_listings_cache:
            self._metrics.listing(listing is not None)
        return listing

    def stats(self):
        """Read cumulative instance counters and current pool gauges without I/O.

        Enable counters with metrics=True. Snapshots never clear counters.
        Sessions in the same pool slot accumulate across reconnects.
        """
        return snapshot(self, detailed=False)

    def diagnostics(self):
        """Include redacted per-slot counters, capabilities and pressure signals."""
        return snapshot(self, detailed=True)

    def read_stream_pipelined(
        self,
        path,
        on_chunk,
        *,
        workers=None,
        chunk_size=1 << 20,
        max_in_flight=8,
        max_buffered_bytes=16 << 20,
    ):
        """Deliver a large file in order while overlapping positional reads.

        The callback receives ``(offset, bytes)``. Its return value is ignored;
        exceptions normally propagate after outstanding reads are drained. If
        that wait is interrupted, running reads retain their cleanup ownership.
        A read error after a partial chunk exposes its undelivered bytes and start
        through the exception's ``read_prefix`` and ``read_offset`` attributes.
        At most ``min(max_in_flight, workers) * chunk_size`` bytes are requested at a
        time, with only one request in flight per worker-owned descriptor.
        Worker handles must pin the same filesystem object. In-place
        concurrent changes can still produce mixed data; this is not a content
        snapshot. Use stable files or check application-level version metadata.
        Only workers with an in-flight slot open a descriptor.
        By default, use up to three sessions from ``connection_pool_size``.
        """
        if self.closed:
            raise ValueError("filesystem is closed")
        if not callable(on_chunk):
            raise TypeError("on_chunk must be callable")
        if workers is None:
            workers = min(3, self.connection_pool_size)
        workers = _positive_index(workers, "workers")
        chunk_size = _positive_index(chunk_size, "chunk_size")
        max_in_flight = _positive_index(max_in_flight, "max_in_flight")
        max_buffered_bytes = _positive_index(max_buffered_bytes, "max_buffered_bytes")
        if workers > self.connection_pool_size:
            raise ValueError("workers must be between 1 and connection_pool_size")
        if chunk_size > 1 << 20:
            raise ValueError("chunk_size must be positive and at most 1 MiB")
        if chunk_size > self.read_all_max_total_bytes:
            raise ValueError(
                f"chunk_size exceeds read_all_max_total_bytes ({self.read_all_max_total_bytes})"
            )
        workers = min(max_in_flight, workers)
        if workers * chunk_size > max_buffered_bytes:
            raise ValueError("read-ahead exceeds max_buffered_bytes")

        internal = self._checked_strip_protocol(path)
        native_path = self._native_path(internal)
        nonblocking = getattr(self, "_nonblocking_download", False) and getattr(
            type(self._client), "_supports_nonblocking_open_many", False
        )
        open_options = {"nonblocking": True} if nonblocking else {}
        reader_options = {"regular": True} if hasattr(self, "_open_descriptor") else {}

        def check_file(attrs):
            if attrs["type"] == "directory":
                raise IsADirectoryError(errno.EISDIR, "Is a directory", internal)
            if attrs["type"] != "file":
                raise OSError(
                    errno.EINVAL, "pipelined read requires a regular file", internal
                )

        reader_type = _RawVfsiFile
        if self.backend == "dummy" and not nonblocking:
            check_file(self._client.stat(native_path))
            if not reader_options:
                reader_type = _LegacyLocalPipelineReader
        total = 0
        lifecycle = Lock()
        running = set()
        closing = set()

        fds = []
        readers = [None] * workers

        def close_readers(_exc_type, primary, _traceback):
            cleanup_error = None
            for index in reversed(range(len(fds))):
                fd = fds[index]
                reader = readers[index] if index < len(readers) else None
                try:
                    if reader is not None:
                        with lifecycle:
                            closing.add(reader)
                            if reader in running:
                                continue
                        _close_reader_on_exit(reader, None, None, None)
                    elif self._client.descriptor_valid(fd):
                        try:
                            self._client.close(fd)
                        except BaseException:
                            self._client.defer_close_many([fd])
                            raise
                except BaseException as error:
                    if cleanup_error is None:
                        cleanup_error = error
            if cleanup_error is not None:
                if primary is not None and primary is not cleanup_error:
                    raise primary from cleanup_error
                raise cleanup_error

        with ExitStack() as stack:
            # One callback owns the whole batch before any OPEN succeeds.
            stack.push(close_readers)
            fds = self._client.open_many_independent(
                [native_path] * workers, ["rb"] * workers, **open_options
            )
            if len(fds) != workers:
                raise OSError(errno.EIO, "invalid pipelined reader count", internal)
            for index, fd in enumerate(fds):
                readers[index] = reader_type(
                    self, internal, "rb", fd=fd, **reader_options
                )
            for reader in readers:
                fd = reader._ensure_open()
                try:
                    attrs = self._client.fstat(fd)
                except OSError as error:
                    if not self.auto_reconnect or not _can_reconnect(error):
                        raise
                    try:
                        # A dropped reply may leave the original descriptor usable.
                        # Retry metadata on that descriptor before deciding that
                        # its identity cannot be recovered.
                        attrs = self._client.fstat(fd)
                    except OSError as error:
                        if not _can_reconnect(error):
                            raise
                        self._client.reconnect_descriptor(fd)
                        # OPEN pinned an object before metadata failed. Since its
                        # identity still could not be captured, reopening by path
                        # could switch to a replacement file.
                        raise _stale_handle_error(internal)
                check_file(attrs)
                reader._last_attrs = attrs
                reader._identity = _handle_identity(attrs)
                reader._identity_required = True
            identity = readers[0]._identity
            if len(readers) > 1 and (
                identity is None
                or any(reader._identity != identity for reader in readers[1:])
            ):
                raise _stale_handle_error(internal)
            size = readers[0]._last_attrs.get("size")
            if type(size) is not int or not 0 <= size < 1 << 64:
                raise OSError(
                    errno.EIO,
                    "pipelined read requires valid file size metadata",
                    internal,
                )
            if size == 0:
                return 0

            def read_exact(reader, offset, length):
                # Restore this worker's own pinned handle first. Then ensure
                # independent OPENs did not switch objects between workers.
                reader._ensure_open()
                if len(readers) > 1 and (
                    identity is None or reader._identity != identity
                ):
                    raise _stale_handle_error(internal)
                chunk = reader._pread_at(offset, length)
                if len(chunk) == length:
                    # Native reads already return immutable bytes. Reuse a
                    # complete chunk without another buffer and two copies.
                    return bytes(chunk)
                data = bytearray(length)
                filled = 0
                while filled < length:
                    if not chunk or len(chunk) > length - filled:
                        problem = "oversized" if chunk else "short"
                        error = OSError(
                            errno.EIO,
                            f"{problem} pipelined read at offset {offset}",
                            internal,
                        )
                        error.read_eof = not chunk
                        _prepend_read_prefix(error, memoryview(data)[:filled], offset)
                        raise error
                    data[filled : filled + len(chunk)] = chunk
                    filled += len(chunk)
                    if filled < length:
                        try:
                            chunk = reader._pread_at(offset + filled, length - filled)
                        except (OSError, NotImplementedError, ValueError) as error:
                            _prepend_read_prefix(
                                error, memoryview(data)[:filled], offset
                            )
                            raise
                return bytes(data)

            def read_owned(reader, offset, length):
                with lifecycle:
                    if reader in closing:
                        raise CancelledError()
                    running.add(reader)
                try:
                    return read_exact(reader, offset, length)
                finally:
                    with lifecycle:
                        running.remove(reader)
                        close_pending = reader in closing
                    if close_pending:
                        _close_reader_on_exit(reader, None, None, None)

            pending = deque()
            next_offset = 0
            with ThreadPoolExecutor(max_workers=workers) as executor:
                while next_offset < size or pending:
                    # Consecutive chunks rotate over the readers. A window no
                    # larger than the reader count keeps each mutable descriptor
                    # exclusive to one task, including during reconnect.
                    while next_offset < size and len(pending) < workers:
                        offset = next_offset
                        length = min(chunk_size, size - offset)
                        reader = readers[(offset // chunk_size) % workers]
                        pending.append(
                            (
                                offset,
                                executor.submit(read_owned, reader, offset, length),
                            )
                        )
                        next_offset += length
                    offset, future = pending.popleft()
                    data = future.result()
                    on_chunk(offset, data)
                    total += len(data)
                    # Both the future and its result retain the completed
                    # chunk. Release them before scheduling another wave.
                    del data, future
        return total


class VfsiFileSystem(Nfs4FileSystem):
    """Compatibility alias for the NFS-focused VFSI distribution."""

    protocol = "vfsi"


Nfs4File = VfsiFile

__all__ = ["Nfs4File", "Nfs4FileSystem", "VfsiFileSystem"]
