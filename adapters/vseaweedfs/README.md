# vseaweedfs

Read SeaweedFS directly from Python on Linux. The adapter uses fsspec's
file interface and the Rust client's batched lookups and concurrent
volume reads. No kernel mount is required.

```python
import fsspec
from vseaweedfs import SeaweedFileSystem

with SeaweedFileSystem("localhost:18888",root="/dataset") as fs:
    files = fs.cat(["/index", "/labels"])
    windows = fs.cat_ranges(["/data", "/data"], [0, 8192], [4096, 12288])
    files_in_tree = fs.find("/")

with fsspec.open_files("vseaweedfs://localhost:18888/dataset/*.csv", mode="rb") as files:
    headers = [file.read(128) for file in files]
```

## Try from source

Install the shared engine and native extension from the same checkout in
a Python environment with Rust, a C compiler, CMake and maturin available.

```sh
python -m pip install ./adapters/vfsi-fsspec
python -m pip install ./adapters/vseaweedfs
```

## Read-only pilot

Prefer spawned worker processes. After a fork create a new client, avoid
forking during I/O and never share open files across processes. Reconnected
child sessions bypass the parent process's bulk worker pool.

Use the filer gRPC port. The default transport is plaintext for trusted test
clusters. For TLS set `ca_file`. For mutual TLS set `cert_file` and `key_file`
as well. Use `token_file` for a scoped filer bearer and `volume_endpoints`
for an explicit list of allowed volume addresses. Pass paths to credentials
as constructor options. Keep credentials out of URLs. Recreate clients after
rotating credentials. Enforce the read-only grant on the server.

Use `fallback_filers=["backup:18888"]` only for peers sharing a metadata store.
Set both `cache_bytes` and `cache_ttl` (seconds) for optional native caching.
With caching enabled `watch_metadata=True` subscribes to changes. Stale reads
remain possible until expiry. Independent fsspec buffers can also retain
data for an open file. See the [Rust backend](../../crates/vfsi-seaweedfs)
for the supported storage layouts and consistency limits.

For whole-file reads, `fs.cat(paths)` skips a separate size lookup when
the paths fit `batch_size` and the positive `read_all_max_total_bytes` limit
fits `max_batch_bytes`. The native reader checks sizes before fetching
chunks. Use `on_error="return"` to retain successful files alongside
missing-file or size-limit errors.

Use `concurrency=16` to limit simultaneous volume reads per batch on
memory-constrained workers. The default is 16, with a maximum of 64.
Set `max_refreshes` from 0 to 4 to bound extra route lookups per failed
file read. The default is one. Zero still allows alternate known replicas. Sample `fs.read_metrics()`
before and after a batch to track filer and volume calls, retries, failovers,
returned bytes and cache hits. Counters include all sessions in the filesystem
pool and restart in child processes. `cache_bytes` is current usage.

Use separate, private disk cache directories per filer, root and credential
scope. The adapter isolates fsspec blockcache generations by process and
client instance because it cannot verify a durable cluster identity.
Reopening a client therefore also starts a new blockcache generation.
Other fsspec wrappers can reuse files by path alone. Avoid disk caches
when grants can change or plaintext cannot be stored locally.
