# nfs4fs

`nfs4fs` is a Linux `fsspec` implementation backed by
[VFSI](https://github.com/vmingchen/vnfs)'s vectorized NFSv4 client. Bulk
`fsspec` operations are translated into NFS compounds, reducing round trips
for workloads with many small files.

## Install

```sh
python -m pip install nfs4fs
```

Published wheels support standard CPython 3.9 and newer on Linux x86-64 and
AArch64 with glibc 2.28 or newer. A separate wheel supports free-threaded
CPython 3.14 on Linux x86-64 with the same glibc minimum.

The package installs `fsspec.specs` entry points for both `nfs4` and `vfsi`, so
normal use does not require `import nfs4fs` before calling `fsspec`.

## NFSv4

Pass the server as an option or as the URL authority:

```python
import fsspec

fs = fsspec.filesystem(
    "nfs4",
    host="nfs.example",
    root="exports/project",
    auth="auth_sys",
    auto_mkdir=False,
)

fs.pipe({"/file-1": b"hello", "/file-2": b"world"})
files = fs.cat(["/file-1", "/file-2"])

pattern = "nfs4://nfs.example/exports/project/file-*"
with fsspec.open_files(pattern, auth="auth_sys") as handles:
    for f in handles:
        print(f.read(5))
```

Use `fs.cat(paths)` to read whole files into memory. For file objects, pass a
glob or a list of URLs to `fsspec.open_files()` and enter the group together.
The example reads up to five bytes per match. The URL creates its own
filesystem, so pass authentication options again.

For IPv6, pass the address as `host` when constructing the filesystem.
Bracketed IPv6 URLs work on that instance. Use expanded IPv6 addresses in
`fsspec.open_files()` URLs because fsspec treats `::` as a protocol chain separator.

The `pipe()` call gives both writes to VFSI at once. For these two small files,
it encodes both independent write chains in one NFSv4 COMPOUND and completes
them in one network round trip when negotiated limits permit. The following
`cat()` batches size discovery, then uses batched OPEN, READ, and CLOSE to
retain each file's identity through EOF.


### Append and concurrent writers

Append mode writes at the file size observed by the client before its WRITE.
That sequence is not atomic across independent NFS sessions or clients.
Use one writer for each append file, or coordinate writers with an external
lock. This includes writers opened through different filesystem instances,
processes, or pooled sessions; a successful append call does not guarantee
that another client's bytes were preserved.

The client negotiates NFSv4.2 and falls back to NFSv4.1. Set
`minor_version=1` or `minor_version=2` to require a specific version. Select
`auth="auth_sys"` explicitly to use AUTH_SYS. For Kerberos-backed RPCSEC_GSS,
obtain a ticket in the
process credential cache and select `auth="krb5"` or `auth="krb5i"`; the latter
integrity-protects RPC payloads. Selecting either mode is explicit and fails
closed if Kerberos authentication cannot be established; the client does not
downgrade to AUTH_SYS. An optional `service_principal` overrides the default
`nfs@<host>` principal.

```sh
kinit user@EXAMPLE.COM
```

```python
fs = fsspec.filesystem(
    "nfs4",
    host="nfs.example.com",
    root="exports/project",
    auth="krb5i",
)
```

### Connect from an existing mount

If the directory is already mounted on Linux, infer the connection instead:

```python
fs = fsspec.filesystem("nfs4", mount="/mnt/data/git/some/tree")
fs.pipe({"/file-1": b"hello", "/file-2": b"world"})
files = fs.cat(["/file-1", "/file-2"])
```

`mount` must be an absolute path to an existing directory inside the mount.
Relative paths are rejected to avoid working-directory-dependent instance
caching. If `server:/export` is mounted at `/mnt/data`, this example uses
`/export/git/some/tree` as its
remote root. Discovery supports NFSv4.1/4.2 TCP `sec=sys` mounts and infers
AUTH_SYS from that explicit mount configuration. Read-only mounts remain
read-only through the direct client. Unsupported security modes, bind-root
mappings, and directories containing nested mounts fail with a descriptive
error. Do not combine `mount` with `host`, `root`, `auth`, `minor_version`, or
other explicit connection settings; tuning such as timeouts and pool size
remains available.

**Kerberos mounts are not supported by mount discovery yet.** A mount using
RPCSEC_GSS (`sec=krb5`, `sec=krb5i`, or `sec=krb5p`) is rejected; `mount=`
never silently falls back to AUTH_SYS. To use Kerberos, configure the server
and remote root explicitly with `auth="krb5"` or `auth="krb5i"`, as shown
above. This establishes an independent GSS context using the process's
Kerberos credentials, not the kernel mount's context. RPCSEC_GSS privacy
(`krb5p`) is not currently supported by nfs4fs.

Discovery happens during construction. All operations, pooled connections,
and reconnects use the same pinned remote configuration. `fs.mount` exposes
the resolved local directory and `fs.read_only` reports its write restriction.
The client uses direct NFS for all operations, with its own caches and open
state. It does not share or invalidate the mounted kernel client's caches.

`root` is a client-side path prefix, not a security boundary. A relative
symlink inside it can resolve elsewhere in the same NFS export. Configure a
server export rooted at the intended directory when callers must be confined
to that directory.

When creating a symlink, absolute paths and registered URL targets preserve
a trailing slash or final `/.` so the target must resolve to a directory.
The shared adapter rejects `..` components in absolute targets because
normalizing them can change the referent. Relative targets stay literal.

`compound_size_limit` caps the request-byte budget for each compound, including
reserved RPC/authentication overhead, rather than just file data. It defaults to
1 MiB and cannot exceed the server's negotiated request maximum. Response bytes
and operation counts have separate negotiated limits; lowering this setting
does not lower the read-response budget:

```python
fs = fsspec.filesystem(
    "nfs4", host="nfs.example", auth="auth_sys", compound_size_limit=256 * 1024
)
```

Connection setup and individual NFS RPCs are independently bounded. Defaults
are 10 seconds and 5 seconds, respectively:

```python
fs = fsspec.filesystem(
    "nfs4",
    host="nfs.example",
    auth="auth_sys",
    connect_timeout=5.0,
    request_timeout=15.0,
)
```

## Operations that vectorize

The largest benefit comes from giving `fsspec` multiple paths at once:

- `cat`, `cat_ranges`, and `open_files` batch reads;
- `pipe` and `put` batch writes;
- recursive `get`, `put`, `cp`, `rm`, and tree walks use vector metadata and
  mutation operations;
- `cp_file`/`copy` retain the low-round-trip vector path for bounded small-file
  batches. Files beyond the read allocation budget use NFSv4.2 server-side
  copy when available, in bounded 16 MiB extents, with a streaming client-side
  fallback.

`minor_version()`, `capabilities()`, `server_copy_enabled()`,
`compound_stats()`, and `rpc_stats()` are available on the native client for
feature inspection and diagnostics.

## When batching helps

In a local NFSv4.2 trial, the candidate read 16 small files in four RPCs.
The median was 2.56 ms with `fs.cat(paths)` and 11.73 ms with a loop over
kernel-mounted files. The mount won for a single sequential read (1.10 ms
versus 1.85 ms) and four ranges in one file. These are warm lab results
from a development candidate built in release mode. They do not predict
performance on another export.

See the [four-client comparison](https://github.com/vmingchen/vnfs/blob/main/adapters/nfs4fs/docs/production/comparison.md)
for the released wheel, fsspec on the mount, added latency and reproduction
steps. The [application guide](https://github.com/vmingchen/vnfs/blob/main/adapters/nfs4fs/docs/production/applications.md)
covers pandas, PyArrow, PyTorch and Dask.

## File buffering

The default read buffers use Python's fsspec caches. For the published
`nfs4fs` 0.3.25 and `vfsi-fsspec` 0.1.24 packages, omit `cache_engine`.

**Development builds.** [Build both adapters from this checkout](#local-development)
to compare the Python and Rust engines on direct NFS on Linux. Change only
`cache_engine` from `"python"` to `"native"`. Both work without a disk
cache directory. The default
1 MiB block size matches the VFSI range-I/O path and can be changed per
filesystem or per direct `fs.open()` call:

```python
fs = fsspec.filesystem(
    "nfs4",
    host="nfs.example",
    auth="auth_sys",
    block_size=256 * 1024,
    cache_type="readahead",
    cache_engine="native",
)

with fs.open("/large.parquet", "rb", cache_type="blockcache") as file:
    header = file.read(4096)
    file.seek(-8192, 2)
    footer = file.read()
```

Native buffering requires matching nfs4fs and vfsi-fsspec builds. Use
`cache_engine="auto"` to prefer native support where available and fall
back to Python elsewhere. The optional disk cache below is independent
of this choice.

| Setting | Native behavior |
| --- | --- |
| `cache_type="readahead"` | One window per open. Sequential reads grow the window and a seek resets growth. |
| `cache_type="adaptive"` | After sequential reads, one worker fetches the next window while Rust retains completed data. Requires fsspec with adaptive cache support. |
| `cache_type="first"` | Reuse the first block. An incomplete header raises an I/O error. |
| `cache_type="bytes"` | Extend a contiguous range in either direction. Set `cache_options={"trim": False}` to allow growth up to the shared memory limit. |
| `cache_type="all"` | Load a snapshot on open, batching grouped readers. Supplying `cache_options={"data": payload}` skips the read. |
| `cache_type="parts"` | Read caller-supplied nonoverlapping byte ranges. A read must start in a known region. Missing bytes after that are zero-filled unless `strict=True` in `cache_options`. |
| `cache_type="blockcache"` | Each open keeps its most recently used blocks. Set `cache_options={"maxblocks": 16}` to keep up to 16. |
| `cache_type="background"` | Rust retains completed blocks. The Python worker still runs asynchronous reads. |
| `cache_type="mmap"` | Rust plans missing ranges and sibling reads for the fsspec memory map. |
| Persistent `blockcache` wrapper | Rust opens and fills sparse files and atomically replaces the JSON index. Python validates source identities and manages the fsspec metadata schema. |
| `use_listings_cache=True` | Rust retains directory listings and enforces expiry and path capacity. |

For adaptive reads, `max_prefetch_size` caps speculation (default 1 MiB).
A positive `concurrency` allows one outstanding speculative read per open.
Set it to zero to disable the worker. A failed speculative read is retried
only when requested. Other registered caches and custom factories continue
to use fsspec.
Use `cache_memory_bytes` to bound native read windows, retained blocks
and sibling prefetch together (64 MiB per filesystem by default). Listings,
memory maps, explicit whole-file snapshots, caller-supplied regions,
in-flight reads and returned data are separate. Eager reads still obey
the per-file read limit. Under pressure
reads still proceed and the cache can decline to retain the result.
`fs.buffer_stats()` reports retained bytes, hits, misses, sibling hits,
cumulative prefetched bytes and rejected allocations (`pressure`).
It returns an empty dictionary with the Python engine.

All cache types registered by fsspec are accepted. Use `cache_type="none"`
for unbuffered reads, especially when another client can modify an already
open file. Buffered data belongs to one open handle and is discarded on close.
Blocks already fetched by that handle remain cached, but fsspec does not
revalidate the source while the handle is open, so uncached blocks may reflect
a concurrent writer. If truncation leaves a gap in a fixed block or between
cached ranges, the read can raise `EIO` without advancing the cursor. Reopen
the file to refresh its size and cached contents.

fsspec also provides a persistent sparse-file wrapper under the same
`blockcache` name:

```python
import fsspec
import nfs4fs  # Register the adapter and its cache support before construction.

cached = fsspec.filesystem(
    "blockcache",
    target_protocol="nfs4",
    target_options={
        "host": "nfs.example",
        "auth": "auth_sys",
        "cache_engine": "native",
    },
    cache_storage="/var/tmp/nfs4fs-cache",
    check_files=True,
)
```

The engine setting belongs on the target filesystem. You can switch between
`"python"` and `"native"` across opens without rebuilding the wrapper's cache
directory. Both engines use the same JSON index and sparse files. The native
engine uses positional I/O for partial hits, validates the backing length on
open and rejects symlinks and multiply linked writable files. A short local
read fails without advancing the cursor. Keep storage private and discard a
damaged cache after stopping all users. Atomic index replacement protects
readers from partial JSON, but does not guarantee durability after a crash.

With `check_files=True`, each open compares the saved source identity with
nfs4fs's `ukey()` and starts a fresh local cache generation when it changes.
NFS keys include the negotiated server identity, `FATTR4_CHANGE`, and the
file ID. The dummy backend uses file ID, nanosecond timestamps, and size.
Metadata validation happens at open. With fsspec's default
`check_files=False`, persistent entries can remain stale until `expiry_time`.
Use immutable or versioned paths when external clients may write. Both modes
require the cache record and current adapter to agree on NFS server identity.
A record is fetched again if only one side has an identity or the identities
differ. Older adapters can still reuse unmarked records.
Use a separate `cache_storage` directory for each server, export root, and
access identity. The cache stores local copies keyed by path within that target.
Mutations made through the same nfs4fs target invalidate registered persistent
block-cache generations automatically, including renamed or recursively
deleted subtrees. Already-open handles retain their per-handle cached blocks;
new persistent generations use separate backing files so refreshes cannot
truncate an active mmap. Retired files are unlinked, with their storage released
when existing handles close.
`cache_check` controls how often local cache metadata is reloaded and does not
validate the server. `invalidate_cache()` controls directory listings; use
`pop_from_cache()` to evict persistent file data explicitly. Persistent cache
metadata must be JSON. If your cache contains legacy metadata, recreate the
cache in a fresh directory. Import `nfs4fs` before constructing a cache by
`target_protocol` so the adapter's metadata loader is active on the first open
of the cache directory.

Files opened together with `fsspec.open_files()` share a coordinator. A cache
miss reads the same aligned range from a bounded group of sibling descriptors
through one VFSI vector operation. A requested whole-file read keeps its fast
path for the default read-ahead cache; `cache_type="blockcache"` fills its
bounded LRU block-by-block. Speculative siblings are capped to one block (which
may contain a whole small file). Retained group prefetch is also bounded by
the smaller of `max_batch_bytes` and `read_all_max_total_bytes`; older speculative
entries are evicted when necessary. Set `vectorized_buffering=False` to disable
this adaptive fan-out. The persistent `blockcache` wrapper participates in the
same coordinator: it validates source identities in a metadata batch, serves
complete hits locally, and fills sparse misses with vector reads.

Scalar `fs.open()` pins a native descriptor immediately so its handle remains
bound to the opened file after a rename or pathname replacement. Path-based
`cat()` and grouped `open_files()` retain their batched read paths.

Writes remain write-through by default. Set `write_buffering=True` to delay
small writes until `flush()` or `close()`; an `open_files()` write group drains
one block from each file per vector operation. Explicit `flush()` always sends
that file's staged data to the server. Update modes containing `+` retain the
unbuffered seekable implementation, and fsspec transactions retain their
existing disk-spooled commit behavior.

A failed buffered flush makes the writer unusable, including semantic errors
such as a full server. Close it to release its descriptor; `close()` reports the
failed writer without replaying any bytes that might already have been written.

## Reuse data across opens

With [both packages built from this checkout](#local-development), use a Linux disk cache for
repeated positional reads. Leave it disabled for one-pass scans.

```python
import fsspec

with fsspec.filesystem(
    "nfs4", host="nfs.example.com", auth="auth_sys",
    cache_dir="/var/cache/my-app/nfs",
    cache_max_bytes=10 * 1024**3,
    cache_block_size=4096,
    cache_consistency="close_to_open",
) as fs:
    for _ in range(2):
        with fs.open("/data/records", "rb") as f:
            f.seek(8192)
            print(len(f.read(4096)))
    print(fs.data_cache_stats())
```

With native read-ahead, small reads can fill aligned disk blocks even
when the requested range starts inside a block. A partial hit reads the
missing ranges and combines them with local bytes in request order.

Use a private local disk directory (0700). Sessions in the same pool share
entries. Each new open checks access and validates the server's persistent
filehandle, change ID and size. A file may change during a read. Reopen
for a fresh version. Volatile handles bypass the store. The store starts
cold after restart and trusts local storage without checksums or synchronous
flushes. A second owner bypasses a busy directory.

For repeated scans, compare `data_cache_stats()["stored_bytes"]` (cumulative
bytes written) with `disk_bytes` (current disk charge). `objects` counts
backing files. When a sequential fill would displace resident data,
`scan_bypasses` increases and the client still serves cached ranges.

Use `cache_type="none"` on a direct read open to bypass both file buffering
and the native data cache. Whole-file bulk calls keep their direct path.
Use `fs.clear_data_cache(path)` to evict an object or omit the path to
clear all entries. This is independent of listing invalidation and bytes
already buffered in an open Python file. Choose either the native disk store or a
persistent fsspec cache wrapper for each filesystem.

## Directory listing cache

Directory listing caching is disabled by default so that NFS namespaces
modified by other clients remain immediately visible. Enable a
bounded-staleness cache with the standard fsspec options:

```python
fs = fsspec.filesystem(
    "nfs4",
    host="nfs.example",
    root="exports/project",
    auth="auth_sys",
    use_listings_cache=True,
    listings_expiry_time=1.0,
    max_paths=1024,
)
```

`listings_expiry_time` is the TTL in seconds and `max_paths` bounds the number
of directory paths tracked by the selected engine. A single directory can
still contain many entries. `ls(..., refresh=True)` bypasses the cached
listing. Native vectorized walks populate the cache for the complete subtree,
so repeated `walk`, `find`, `glob`, and `du` operations can reuse it without
turning a miss into one request per directory.

nfs4fs invalidates affected listings after its own writes and namespace
mutations, including uncertain failures. Changes made by another client become
visible when the TTL expires or when the caller requests a refresh. Use
`use_listings_cache=False` when any period of staleness is unacceptable.

## Production notes

See the [production guide](https://github.com/vmingchen/vnfs/blob/main/adapters/nfs4fs/docs/production/README.md)
for cache consistency, write guarantees and recovery after a lost reply.

See the [Python support policy](https://github.com/vmingchen/vnfs/blob/main/adapters/nfs4fs/docs/production/support.md)
and [release decisions](https://github.com/vmingchen/vnfs/blob/main/adapters/nfs4fs/docs/production/releases.md) before upgrading.

Use [the operations guide](https://github.com/vmingchen/vnfs/blob/main/adapters/nfs4fs/docs/production/operations.md)
for the read-only doctor, optional `metrics=True` counters, pool diagnostics
and resource budgets.

- One filesystem instance owns `connection_pool_size` native sessions (one by
  default), each protected by its own mutex. Operations on one session are
  serialized, while a larger pool permits concurrent independent requests.
  Use separate instances with `skip_instance_cache=True` when independent
  filesystem lifetimes or configuration are required.
- Native calls release the CPython interpreter lock while waiting for storage.
  The extension also declares free-threaded CPython support; each filesystem's
  native-session mutex still serializes operations assigned to that session.
- On a transport failure, safe idempotent path reads and positional reads in
  `read_stream_pipelined()` reconnect their affected session and retry once by
  default. Mutations are never replayed automatically because the server may
  already have completed an ambiguously failed request. Set
  `auto_reconnect=False` to disable automatic read recovery in both the Python
  and native layers. This requires a native adapter with recovery control;
  an older adapter raises `ImportError` with upgrade instructions before
  connecting. Upgrade `nfs4fs` and `vfsi-fsspec` together. If native recovery
  cannot complete a read on an update-mode
  handle (`rb+`, `wb+`, `ab+`, or `xb+`), the handle becomes unusable and must be
  closed; Python never reopens it with potentially destructive creation flags.
- NFS removals select entries by parent directory and name. A concurrent
  replacement can occur between a type check and removal, including within an
  NFS compound. See the protocol rules for
  [REMOVE](https://www.rfc-editor.org/rfc/rfc8881.html#section-18.25.1) and
  [COMPOUND](https://www.rfc-editor.org/rfc/rfc8881.html#section-2.3).
- A process fork is detected before the next operation and creates a fresh
  native session in the child without sending protocol teardown over the
  parent's inherited connection. Do not fork while an operation is in flight
  or share an already-open `Nfs4File` across a fork. Once application or RPC
  helper threads exist, use multiprocessing's `spawn` method. Prefer creating
  filesystem instances after worker processes start.
- Call `close()` or use `with fsspec.filesystem(...) as fs:` to release the
  native session deterministically. Closing also removes the instance from
  fsspec's instance cache.
- `exists`, `isfile`, and `isdir` return `False` for missing paths but propagate
  authentication and connectivity failures. This prevents outages from being
  mistaken for absent data.
- `auto_mkdir` is `False` by default. Enable it only when write operations are
  allowed to create missing parents.
- `root` rejects `.` and `..` components. Use it to keep all paths under an
  export-relative prefix; it is not a substitute for server-side
  authorization.
- Vector batches are bounded by both `batch_size` (128 items) and
  `max_batch_bytes` (64 MiB). Files larger than that byte threshold stream in
  `transfer_chunk_size` chunks (8 MiB). Tune these per server and workload;
  every value must be positive.
- One native session preserves maximum batching by default. For thread-pool
  workloads, set `connection_pool_size` above one; independent path operations
  are distributed across sessions while every open descriptor remains pinned
  to its owning session. Each additional session consumes one server client
  identity and connection, so size the pool deliberately.
- APIs that materialize complete remote results have independent safety
  limits. `read_all_max_total_bytes` bounds every bytes-returning read,
  including whole-file reads, buffered `read(-1)`, binary `readline`,
  `readuntil`, `readlines`, `cat`, and `cat_ranges` (16 MiB); `directory_max_entries` (100,000), `directory_max_path_bytes` (16
  MiB), and `walk_max_depth` (128) bound listings and recursive walks. These
  limits are configurable per filesystem instance and survive reconnects.
- `with fs.transaction:` stages scalar and grouped write/append/exclusive
  opens, `pipe`, and file uploads through `put` and `put_file`, independently
  of file size. `put_file` creates missing parents during commit preparation.
  Nested transaction starts on the same filesystem raise `RuntimeError`.
  A transactional append requires a single staged writer for its destination.
  A manually prepared writer accepts no further writes. If another writer
  attempted to publish the same entry after an append captured its contents,
  committing that stale append raises `ValueError`, even if the publication
  reply was lost.
  If other destinations are staged in the same transaction, their parent
  aliases must resolve before publication. Update modes containing `+` and directory uploads are rejected within
  a transaction before mutation. Other namespace operations such as `mkdir`
  and `rm` are not transactional. Remote staging files are created privately
  with mode `0600`; replacement preserves the destination's ordinary permission
  bits before publication. New transactional files remain private. Replacement
  creates a new inode; ownership and ACL preservation are not provided.
  Transaction writes require a native adapter with private-create support;
  an older adapter raises an upgrade error before allocating a write spool.
  Ordinary reads and writes remain available with otherwise compatible adapters.
- Transaction writes use a disk-backed spool after
  `transaction_spool_threshold` (8 MiB), upload to unpredictable temporary
  names in each destination directory, then expose the batch with a vectorized
  rename. This prevents partial file contents from becoming visible. Like
  fsspec transactions generally, a multi-file commit is staged rather than a
  server-wide atomic transaction: a server failure during the final rename
  batch can expose some destinations, including entries after the failure. Transactional `xb` writes and
  `touch(truncate=False)` of missing files publish through an atomic hard link
  from the staging file, so a concurrent creator causes `FileExistsError`
  instead of being overwritten. Backends without hard
  links reject that publication; they do not fall back to overwriting rename.
- `pipe_file(..., mode="create")` and create-mode `put` use an exclusive server
  create, so concurrent creators cannot silently overwrite one another.
  Outside a transaction, a later write or callback failure can leave an empty
  or partially written file. Cleanup closes the descriptor but does not unlink
  the destination, which may have been replaced by another writer.
- For compressed text, use UTF-8 or specify the same byte order on both
  write and read (for example, `encoding="utf-16-le"` or `"utf-32-be"`).
  On nonseekable compression streams such as bzip2 and xz, Python's text
  wrapper can omit the byte-order mark that the generic `utf-16` and
  `utf-32` readers require.
- ZIP append is unsupported. When `fs.open` or `fs.open_many` resolves ZIP
  compression, append mode raises `NotImplementedError` before opening writers.
  Write a new ZIP archive to a separate path to replace its contents.
- `fs.open(..., compression=...)` uses the adapter's codec handling and
  decoded read limit. The shared engine also applies those limits to
  `fsspec.open()` and `fsspec.core.OpenFile` for the `nfs4` and `vfsi` protocols,
  including direct `blockcache` wrappers. Use `fs.open(..., compression=...)`
  to enforce the decoded limit if the installed shared engine does not apply
  it to fsspec entry points. These paths and `fs.open_many` reject compressed
  update modes such as `r+b` before opening any files.
- A file handle rejects further writes after a write error that reports a
  committed prefix or uncertain completion. Close the handle and check the
  file's contents before reopening it.

## Build from source

A source build additionally requires Rust, CMake, a C compiler, Clang,
`pkg-config`, Kerberos/GSS development headers, and userspace-RCU development
headers. Source and editable builds compile the pinned ntirpc source packaged
in `libntirpc-sys` into a position-independent static archive. A system
libntirpc is not required at build or runtime.

Release wheels statically include the pinned ntirpc source revision.
`auditwheel` copies the Kerberos libraries into `nfs4fs.libs/` and rewrites
RPATH so the package can locate them. It also bundles userspace RCU there when
the build links to it dynamically. CI checks that the wheel includes the
declared Kerberos GSS and userspace-RCU shared libraries and rejects any wheel
that dynamically links or bundles a second libntirpc.

## Local development

From the repository root on Ubuntu or Debian, install the build tools and
both Python packages into a development environment.

```sh
sudo apt-get install build-essential cmake clang libclang-dev pkg-config \
  libkrb5-dev liburcu-dev
python -m venv .venv
.venv/bin/pip install hypothesis maturin fsspec pytest
.venv/bin/pip install -e adapters/vfsi-fsspec
VIRTUAL_ENV="$PWD/.venv" .venv/bin/maturin develop --locked \
  --manifest-path adapters/nfs4fs/Cargo.toml
.venv/bin/python -m pytest adapters/nfs4fs/tests
```

Tests use the local dummy backend unless NFS integration variables are
provided. CI runs the same suite against NFSv4.1, NFSv4.2, and patched
server-side COPY. Samba coverage lives with the `vsmbfs` adapter.

The default suite includes a deterministic Hypothesis state machine that runs
randomized filesystem histories against both nfs4fs's dummy backend and
fsspec's `LocalFileSystem` oracle. It compares public results, exception
classes, directory trees, and file contents after every step. Increase its
budget for a longer local fuzz run:

```sh
NFS4FS_FUZZ_EXAMPLES=1000 NFS4FS_FUZZ_STEPS=100 \
  ../../.venv/bin/python -m pytest tests/test_fuzz_parity.py
```
