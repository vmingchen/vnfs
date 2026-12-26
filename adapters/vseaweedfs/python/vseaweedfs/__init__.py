"""Direct SeaweedFS access for fsspec on Linux."""

import errno
import os
import uuid

import fsspec
from vfsi_fsspec import VfsiFileSystem, install_fsspec_blockcache_compat

from . import _native


class _Options(dict):
    """Avoid locks inherited from a parent process during pooled reconnects."""

    def __init__(self, settings):
        super().__init__(settings)
        self._collectors = {}

    def __getitem__(self, name):
        if name == "metrics":
            pid = os.getpid()
            if pid not in self._collectors:
                self._collectors.setdefault(pid, _native.SeaweedMetrics())
            return self._collectors[pid]
        return super().__getitem__(name)


class _StagedWrite:
    max_bytes = 64 << 20

    def __init__(self, fs, path, mode):
        self.client = fs._client
        self.path = fs._native_path(path)
        self.snapshot, self.prefix = self.client.seaweed_snapshot(
            self.path, "x" in mode, "a" in mode
        )

    def prepare(self, spool):
        self.size = spool.seek(0, os.SEEK_END)
        if self.size > self.max_bytes:
            raise OSError(errno.EFBIG, "transactional file exceeds 64 MiB", self.path)

    def publish(self, spool):
        spool.seek(0)
        data = spool.read(self.size)
        if len(data) != self.size:
            raise OSError(errno.EIO, "short local spool read", self.path)
        self.client.seaweed_publish(self.path, self.snapshot, data)


class SeaweedFileSystem(VfsiFileSystem):
    """Connect to a filer gRPC endpoint with a native client. Read-only by default.

    Set ca_file for TLS. Specify both cert_file and key_file for mutual TLS.
    Use token_file to load a scoped filer token when connecting.
    For writes, pass writable=True, mutual TLS credentials, a scoped writer
    token file and an explicit list of trusted volume endpoints. Use one
    authoritative filer without read caches.
    """

    protocol = "vseaweedfs"
    _native_module = _native
    _supported_backends = frozenset({"seaweedfs"})
    cachable = False

    def _stage_snapshot_write(self, path, mode):
        return _StagedWrite(self, path, mode)

    def _transaction_entry_keys(self, paths):
        # Paths are already normalized. This backend never follows links and
        # rejects writes to hard-linked entries.
        return {path: path for path in paths}

    def _cache_server_identity(self):
        # No stable authenticated cluster ID. Isolate blockcache generations
        # even when endpoints are reused or credentials rotate in place.
        return f"seaweedfs:{os.getpid()}:{self._cache_scope}"

    def write_metrics(self):
        """Report upload, cleanup and publication counters across this client's pool.

        Upload receipts do not imply publication. After a lost response,
        inspect the destination before taking further action.
        """
        counts = self._backend_options["metrics"].snapshot()
        return {
            key: value
            for key, value in counts.items()
            if key.startswith(("upload_", "discard_", "publication"))
        }

    def read_metrics(self):
        """Return process-local counts across pooled sessions and reconnects.

        Values are cumulative except cache_bytes, which reports current usage.
        A new filesystem or child process starts with independent counters.
        """
        counts = self._backend_options["metrics"].snapshot()
        return {
            key: value
            for key, value in counts.items()
            if not key.startswith(("upload_", "discard_", "publication"))
        }

    def __init__(
        self,
        host="127.0.0.1:18888",
        root="/",
        *,
        writable=False,
        ca_file=None,
        cert_file=None,
        key_file=None,
        token_file=None,
        volume_endpoints=None,
        fallback_filers=(),
        cache_bytes=0,
        cache_ttl=0.0,
        watch_metadata=False,
        request_timeout=30,
        concurrency=16,
        max_refreshes=1,
        **kwargs,
    ):
        if not hasattr(VfsiFileSystem, "_backend_options") or (
            writable and not hasattr(VfsiFileSystem, "_stage_snapshot_write")
        ):
            raise ImportError("install vfsi-fsspec from the same source checkout")
        allowed = {
            "transaction_spool_threshold",
            "batch_size",
            "max_batch_bytes",
            "transfer_chunk_size",
            "block_size",
            "cache_type",
            "cache_options",
            "vectorized_buffering",
            "use_listings_cache",
            "listings_expiry_time",
            "max_paths",
            "read_all_max_total_bytes",
            "directory_max_entries",
            "directory_max_path_bytes",
            "walk_max_depth",
            "connection_pool_size",
        }
        for name in kwargs:
            if name not in allowed:
                raise ValueError(f"SeaweedFS does not accept {name}")
        if isinstance(fallback_filers, (str, bytes)) or isinstance(
            volume_endpoints, (str, bytes)
        ):
            raise TypeError("use a sequence of endpoints")

        def path(value):
            return os.path.abspath(os.fspath(value)) if value is not None else None

        if not isinstance(root, str):
            raise TypeError("root must be a string")
        if (
            not isinstance(watch_metadata, bool)
            or isinstance(cache_bytes, bool)
            or isinstance(cache_ttl, bool)
        ):
            raise TypeError("invalid SeaweedFS cache options")
        if type(writable) is not bool:
            raise TypeError("writable must be a boolean")
        if writable:
            if not all((ca_file, cert_file, key_file, token_file, volume_endpoints)):
                raise ValueError(
                    "writes require mutual TLS, a scoped token file and volume endpoints"
                )
            if (
                fallback_filers
                or cache_bytes
                or cache_ttl
                or watch_metadata
                or kwargs.get("use_listings_cache")
            ):
                raise ValueError("writes require one filer and disabled shared caches")
            kwargs["use_listings_cache"] = False
        self._cache_scope = uuid.uuid4().hex
        if type(concurrency) is not int or not 1 <= concurrency <= 64:
            raise ValueError("concurrency must be an integer between 1 and 64")
        if type(max_refreshes) is not int or not 0 <= max_refreshes <= 4:
            raise ValueError("max_refreshes must be an integer between 0 and 4")
        self._backend_options = _Options(
            {
                "writable": writable,
                "concurrency": concurrency,
                "max_refreshes": max_refreshes,
                "root": root or "/",
                "ca_file": path(ca_file),
                "cert_file": path(cert_file),
                "key_file": path(key_file),
                "token_file": path(token_file),
                "volume_endpoints": (
                    None if volume_endpoints is None else list(volume_endpoints)
                ),
                "fallback_filers": list(fallback_filers),
                "cache_bytes": cache_bytes,
                "cache_ttl": cache_ttl,
                "watch_metadata": watch_metadata,
            }
        )
        super().__init__(
            host=host,
            root="",
            backend="seaweedfs",
            request_timeout=request_timeout,
            **kwargs,
        )


fsspec.register_implementation("vseaweedfs", SeaweedFileSystem)
install_fsspec_blockcache_compat(SeaweedFileSystem)
