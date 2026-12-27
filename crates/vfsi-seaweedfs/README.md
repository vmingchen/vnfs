# vfsi-seaweedfs

Read a batch of SeaweedFS files directly from Rust without mounting FUSE.
The client looks up many paths in one filer RPC, then fetches data from
volume servers concurrently. Results preserve input order, including duplicates.

Add this experimental Linux backend with `cargo add vfsi-seaweedfs@0.1.1`.
Reads use existing SeaweedFS APIs without an NFS gateway or server patch.
Before enabling writes, check the [server requirements](#experimental-authenticated-writes).

```rust
use vfsi_seaweedfs::{SeaweedFs, VfsiExt};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let fs = SeaweedFs::builder("127.0.0.1:18888")
        .root("/datasets")
        .read_only()
        .connect()?;
    let files = fs.vread(&["train/a", "train/b"])?;
    println!("Read {} files", files.len());
    Ok(())
}
```

Use the **filer gRPC port** (normally HTTP port + 10000). The root must
already exist. Both absolute and relative names start there. Use UTF-8
paths without parent components, trailing slashes or a final `/.`.
The root itself accepts `/`. Use a dedicated OS thread from async programs.

On Linux the workspace also provides these types under `vnfs::seaweedfs`.
Enable the `seaweedfs` feature and import `vnfs::VfsiExt`. You can disable
default features to omit NFS and its native build dependencies.

## Read-only pilot

Follow the [migration and qualification guide](PILOT.md) before deployment.
For Python, use the [fsspec adapter](https://github.com/vmingchen/vnfs/tree/main/adapters/vseaweedfs).

Start with an immutable sample on a trusted network. Use a **server-side
read-only identity or export** where available. The client guard applies to
this connection and its clones. It rejects write opens and mutations locally.
Connections remain writable by default. Keep the cache off for the first run.

Compare existing files with independent, trusted local copies. Both roots
must contain the same relative names. This example checks sizes and every
byte, fails on the first discrepancy and never creates fixtures. Keep the
selected batch within 64 MiB.

```sh
cargo run --locked -p vfsi-seaweedfs --example verify_reads -- \
  --plaintext 127.0.0.1:18888 /datasets /mnt/reference train/a train/b
```

Include empty, inline, sparse and multi-chunk files. Repeat across filer
and volume restarts in staging. Check tail latency, resident memory and
per-file errors under the intended concurrency. Stop on any unexplained
mismatch. A batch is not a snapshot. Repeat with the proposed cache TTL
only when the workload tolerates stale reads. Do not run the fixture
tests or benchmark seed command against production.

For dedicated Linux readers that retain memory after reconnects, see
[controlling resident memory](QUALIFICATION.md#controlling-resident-memory).
The same launcher works for Rust applications and Python workers.
For Rust workers, the guide also covers an optional jemalloc configuration
to release unused pages between reads.

## What works

| Task | Behavior |
| --- | --- |
| `vattrs`, `vread`, `vread_each` | Up to 256 exact lookup keys per RPC, with shared volume routes. Sorted sibling attributes can use one directory scan. Whole-file and positioned batches adapt concurrency to the requested sizes. |
| `vattrs_nofollow`, `vread_link` | Inspect symlink metadata and read the stored targets in batches. Targets are returned literally, including absolute paths and `..` components. The client never traverses them. |
| `tree` | Uncached read-only clients can collect an entire subtree with `ListEntriesRecursive` (up to 512 entries per call) and a root check. Filers without a recursive index, remote mounts, tokens denied recursive RPCs and custom traversal options use ordinary directory pages. |
| `vlist`, `walk`, paged `tree` | Fetch sibling pages concurrently (up to the configured concurrency, capped at 32). Fetch up to 1,024 entries plus a lookahead row per RPC and return at most 512 per page. The cursor resumes after the last name. Concurrent edits can change later pages. |
| `vopen`, `vread_ops`, `vwrite_ops`, `vclose` | Client-local handles, offsets and append. Cursor-dependent operations run in order. |
| `vwrite`, `copy` | Upload new 4 MiB chunks and publish through CreateEntry. Offset writes reuse untouched chunks and preserve sparse holes. Copies transfer bytes through the client. |
| `tree_builder`, rename, recursive removal | Default strict merge, skip, replace, fresh trees and no-replace rename. Directory publication inherits the filer's storage and transaction guarantees. |

A filer can report that its entire store lacks recursive listing support.
The client remembers that answer until reconnect. A refusal for one subtree
does not disable recursive listings elsewhere.

Import `VfsiExt` for application batches, `Vfsi` for low-level operations
and `ScalarExt` for single paths. Use `cargo doc -p vfsi-seaweedfs --open`
to browse the API. All clients report LSTAT. Writable clients also
report RENAME_NOREPLACE.

### Build a directory tree

On a writable test cluster, combine files, generated output and copies
under one root. The builder creates missing subdirectories. Call
`build()` to finish and check the result. A stream or writer can run
as soon as you add it.

```rust
use vfsi_seaweedfs::{SeaweedFs, VfsiExt};

fn report() -> Result<(), Box<dyn std::error::Error>> {
    let fs = SeaweedFs::connect("127.0.0.1:18888")?;
    fs.tree_builder("report")
        .add_file("docs/title", b"Summary")
        .add_copy("docs/data", "input")
        .add_writer("index", |out| out.write_all(b"docs/title"))
        .add_symlink("latest", "docs/data")
        .build()?;
    Ok(())
}
```

| Build mode | SeaweedFS behavior |
| --- | --- |
| `MergeStrict` (default) | Reuse directories and reject existing files. |
| `MergeSkip` | Skip known regular files before consuming producers. |
| `MergeReplace` | Stage each file and rename it over the destination. |
| `MergeOverwrite` | Truncate and write in place. A failure can leave partial bytes. |
| `Fresh` | Create a new root under an existing parent and write directly. |
| `Atomic` | Stage a sibling and use one no-replace directory rename. |
| `Replace` | Clear the destination first. SeaweedFS has no exchange operation. |

Use `Atomic` only when the filer store guarantees a transaction covering
the entire move. The client cannot detect that property. Other stores
can expose partial moves. Use a stable namespace and coordinate writers.
New symbolic links store up to 4,095 bytes of literal UTF-8 text. This client never follows them,
but a different mount can. The backend rejects hard links.
See [metadata limits](#conditional-publication-and-metadata) for explicit attributes. The write limits below also apply to streamed files.

### Encrypted transport

Require TLS on every filer and volume request.
For standard SeaweedFS gRPC servers use a CA bundle and client identity.
The certificate must also be accepted by the volume servers.

```rust
use std::fs::read;
use vfsi_seaweedfs::{SeaweedFs, Tls};

let tls = Tls::mutual(read("ca.pem")?, read("client.pem")?, read("client.key")?)?;
let fs = SeaweedFs::builder("filer.example.org:18888")
    .read_only()
    .tls(tls)
    .connect()?;
# Ok::<(), std::io::Error>(())
```

Use `Tls::new(ca)` only with endpoints that permit server-only TLS.
The client validates the names or IPs used to reach each filer and
each advertised volume. Configure those certificate subject alternative
names before deployment. Each endpoint must accept the same trust bundle.
A TLS failure never triggers plaintext fallback. Reconnect to load new
credentials. TLS clients require explicit write opt-in.

For a filer requiring a scoped JWT, pass
`tls.with_filer_token(token.trim())?` to `Builder::tls`. Provide a raw
token with a read grant for your root. Keep signing keys on the server.
Each configured filer receives this token. Volume requests use the
separate per-file read tokens returned by the filer. Reconnect before
expiry to rotate credentials and discard previously cached data.

Use `tls.with_volume_endpoints(["volume-a.example.org:8080"])?` to
restrict HTTPS requests to a fixed set of advertised addresses. Include
each replica. The check matches exact host and port strings before
connecting. An empty set denies every volume. By default the client
trusts the filer to select endpoints. Limit network egress separately
and use trusted DNS. Addresses must be host:port pairs, with brackets
around IPv6 literals. Use decimal ports from 1 to 65535 without leading
zeros. Filer and volume tokens are limited to 8192 visible ASCII bytes.

### Conditional publication and metadata

To stage a file locally, capture its destination before producing the bytes.
Use the same client for both calls and keep the snapshot private.

```rust
use std::path::Path;
use vfsi_seaweedfs::SeaweedFs;

fn publish() -> Result<(), Box<dyn std::error::Error>> {
    // Take ownership of a fresh, unshared test connection.
    let client = SeaweedFs::connect("127.0.0.1:18888")?;
    let mut fs = client.into_inner().map_err(|_| "shared client")?;
    let path = Path::new("report.csv");
    let guard = fs.snapshot_for_write(path, false)?;
    fs.publish_snapshot(path, guard, b"name,score\nAda,42\n")?;
    Ok(())
}
```

Pass `true` to require a new file. Publication consumes the snapshot and
checks the entry again at the filer. New files start with mode 0600.
For a staged append, use `snapshot_for_append(path)` to obtain the guard and
the original bytes together. Append to those bytes and pass the combined
data to `publish_snapshot`. A separate read by name could return another
writer's contents. The limit is 64 MiB. Changes that restore an identical entry may go
undetected. Reconcile an unknown outcome before starting another write.

Use attribute operations to set permissions, numeric owner and group,
or access and modification times on files and directories. Truncating a
regular file clips overlapping chunks and extending it creates a sparse
tail. An open file needs write access to change its length. Symlink
updates require no-follow and support only ownership and timestamps.
Hard-linked entries are unsupported. Stored permissions do not enforce
access control on the filer.

### Experimental authenticated writes

For a disposable write test, configure `Tls::mutual` with a separate
write-scoped filer token and an explicit volume allowlist, then call
`tls.with_write_access()?` before passing it to the builder. Omit
`.read_only()` only for this writer. Use a single filer that enforces `require_no_ttl` on
both `AssignVolume` and `CreateEntry`, with
`rename-noreplace`, enforced scoped RPCs and signed volume uploads
(`jwt.signing.key`). Each upload needs both a volume token and an
assignment proof. The server must enforce permissions for metadata
operations too. The client cannot verify the scope of its own token.

Uploads and best-effort orphan cleanup use HTTPS without redirects.
Use `replace` for atomic publication. A normal `write` may create or
truncate a file before the first upload fails. See the mutation limits
below before testing ambiguous failures. Keep read-only pilot credentials separate
from writer credentials in both Rust and [Python](../../adapters/vseaweedfs/README.md#write-to-a-disposable-cluster).

### Enforcing read-only access

On a compatible cluster configure `jwt.filer_signing.grpc_key` and
`grpc_require_token = true` on every filer. Issue short-lived tokens with
`read_prefixes` limited to the dataset and no `allowed_prefixes`.
Configure `jwt.signing.read` for volume reads. Use a separate
`jwt.signing.key` for volume writes or block direct write access at the
network boundary. Apply separate controls to the filer HTTP and S3 APIs.
Test internal clients and subscriptions before rollout. Requiring tokens
also affects services that previously relied only on mutual TLS.

Verify authorization in staging using a disposable dataset. Check a
successful read, denied out-of-scope reads and denied creates and deletes
with a native client using the same credentials. The Rust read-only guard
rejects mutations locally and cannot establish server enforcement.
Keep caches disabled if authorization must be rechecked for each lookup.
Discard open handles and cached data when revoking a grant.

### Encrypted storage

With TLS the client can read SeaweedFS files written with
`-filer.encryptVolumeData`. Writers check the filer's encryption setting at
connection time. When enabled, each uploaded chunk uses a fresh AES-256-GCM
key and random nonce. The volume receives encrypted data and the filer
stores the key in the chunk metadata. Protect that metadata and backups.
Reopen clients after changing cluster settings. Existing chunks reused by a
partial write keep their original format. A range read fetches and authenticates the entire
encrypted chunk before decompressing or returning bytes. A failed
authentication never returns partial data. Encrypted input buffers share a process-wide budget
sized for two maximum-size chunks. The 64 MiB data and 1 MiB manifest
limits apply before and after decompression, excluding nonce and tag.
The optional read cache holds plaintext in memory. Disable it when that
is inappropriate. S3 server-side encryption requires separate credentials
and is unsupported.

### Read-only failover

Use `SeaweedFs::builder(primary).read_only().fallback_filer(backup).connect()?`
to retry failed metadata reads on another filer. Add up to seven backups.
Connection checks all endpoints, so configure them while healthy. The
filers must share a nonzero metadata store signature, master set, cluster
ID when supplied, filer group, bucket root, collection, cipher and digest
settings. Keep endpoint assignments stable. These checks detect configuration
mistakes and assume trusted servers.

The per-peer deadline divides the smaller of the metadata timeout and
the remaining read budget by the number of configured filers
plus one, leaving time for retries within manifest expansion. A timeout
or unavailable transport retries a lookup or an entire page
on the next verified peer. The first successful backup becomes preferred.
A missing path and denied access remain errors. No mutation is retried.
The client does not provide snapshot isolation across pages.

### Read budgets

Use `Builder::read_policy` to bound work for each file and metadata request.
The defaults allow 90 seconds for one data read including refresh, 30 seconds
per metadata operation (including setup per endpoint), one refresh after 20 ms, up to 16 concurrent data
requests per batch and 64 MiB per read. A file timeout starts after its
initial lookup when the read starts executing. Queuing and later batches
take additional time. The limits do not bound the sum of all returned bytes.
Use `api::ReadOptions::with_max_total_bytes` with `vread_with` for that.

```rust
use std::time::Duration;
use vfsi_seaweedfs::{ReadPolicy, SeaweedFs};

let reader = SeaweedFs::builder("filer:18888").read_only().read_policy(ReadPolicy {
    timeout: Duration::from_secs(10),
    concurrency: 8,
    max_refreshes: 0,
    ..Default::default()
});
```

### Replica and credential refresh

The reader tries the advertised replicas in order. Each attempt gets a
share of the remaining deadline so a stalled server leaves time for peers.
Subsequent chunks in the same transfer prefer responsive servers. If they fail with a missing
chunk, denied request, transport failure, timeout or temporary overload,
by default it repeats the exact filer lookup once to obtain current volume locations
and read tokens. Top-level volumes are checked with the master.
For children inside manifests the separate LookupVolume RPC can still
return a stale route from the filer's cache. The entire read restarts only if the complete file entry
is unchanged. A replacement, deletion or even a metadata-only change
returns a stale-handle error. The retry applies to this read only.
An invalid payload never supplies bytes to the cache.

### Uncached access

The client resolves paths in groups of up to 256 with at most four
groups in flight. For groups of at least eight sorted sibling paths,
attribute requests start with a bounded scan at the first name. A
mismatch stops the scan and triggers exact lookups for that group.
Results preserve input order even across groups and local errors.

For per-item batch APIs, an exhausted read lookup fails only the
positions in that request group. Other groups, valid open handles,
cache hits and local validation errors keep their positions. A failed
batch RPC cannot establish a path miss. Writable open and removal preflight still
abort on a lookup RPC failure before starting mutations.

Listings and attribute lookups report FIFOs, sockets and device types.
Opening these for file I/O is unsupported. Link size counts UTF-8 bytes.
Non-directory link counts use the stored hard-link count or one. Directory
link counts are unavailable. When change time is absent it defaults to
modification time. Access time reflects the filer value, without local
mount updates.

Listings treat a nonempty filer stream as evidence of a directory, as
the native client does. An empty first page triggers a separate lookup
to distinguish an empty directory, a missing path and a regular file.
Use this backend on consistent filer namespaces. Orphaned children may
be visible when their parent entry is missing.

Transport connections are reused independently of the optional cache.
The synchronous client can move between OS threads. Small requests run
on the calling thread. A batch defaults to 16 concurrent requests. Raise
`ReadPolicy::concurrency` for high-latency links after measuring memory
and throughput. Small reads up to 8 KiB allow 64 requests, larger reads
allow 32. Each of the small, medium and bulk HTTP pools retains the eight
most recently used volume endpoints, with at most one transfer window of
idle connections per endpoint. Idle sockets expire after ten seconds when
the runtime is polled. Active requests can finish after pool eviction. At concurrency up to eight, batched reads over 64 KiB
through 128 KiB use a larger HTTP buffer on the caller's runtime.
Wider batches over 64 KiB and larger reads use separate volume connections on two shared workers
when available.
A batch with few files can use the remaining slots to read up to eight
disjoint chunks per file in parallel. For overlapping chunks the newest timestamp wins.
The later entry in the chunk list wins ties. Fully covered chunks need no
volume request, and sparse holes return zeros.

## Cache repeated reads

For repeated scans of mostly static data, opt in per client.

```rust
use std::time::Duration;
use vfsi_seaweedfs::SeaweedFs;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _fs = SeaweedFs::builder("127.0.0.1:18888")
        .read_only()
        .cache(64 << 20, Duration::from_secs(5))
        .connect()?;
    Ok(())
}
```

- A client and its clones share one least-recently-used cache. A zero
  duration or byte budget disables it. The default is off. The budget
  charges retained payloads and estimated metadata, with at most 16,384
  entries. In-flight buffers and returned values consume additional memory.
- Successful whole-file path reads populate the cache. Subsequent path
  ranges can reuse those bytes. Attributes and complete listings that
  fit one filer response are also eligible. Large directories still
  stream from the filer. Errors and missing paths are never cached.
- Hits do not extend expiry. Writes and namespace changes flush the
  client cache before publication. Opens and handle reads bypass the
  path cache.
- Read-only clients share that budget with validated leaf manifests and
  exact partial reads of up to 64 KiB. Concurrent requests for an identical
  window can reuse the first successful fill. Consecutive forward windows
  skip insertion to protect hot ranges. Range and manifest keys use immutable
  volume file IDs. Encrypted chunks bypass this layer. Manifest hits still
  count against expansion budgets. Live handles continue to refer to their
  original chunks until closed. Changes made by other clients can remain
  invisible until expiry. Leave caching disabled when immediate visibility is required.

### Count requests

Pass `.metrics(metrics.clone())` on the builder with a
`vfsi_seaweedfs::Metrics::default()` instance. Compare
`metrics.filer_calls()` and `metrics.volume_gets()` before and after
a workload to measure batching, retries and cache savings. Initialization
and background subscriptions also count.

Use `metrics.snapshot()` to inspect read errors, delivered bytes, cumulative
latency, cache hits, replica retries, route refreshes and subscription gaps.
For latency histograms consume one event per backend batch. A high-level
operation can split into several batches. A full or disconnected queue
increments `dropped_events` without blocking reads.

```rust,no_run
use std::sync::mpsc::sync_channel;
use vfsi_seaweedfs::{Metrics, SeaweedFs, VfsiExt};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (tx, rx) = sync_channel(256);
    let metrics = Metrics::with_events(tx);
    let fs = SeaweedFs::builder("localhost:18888")
        .read_only()
        .metrics(metrics.clone())
        .connect()?;
    let _rows = fs.vread_each(&["index", "labels"])?;
    for event in rx.try_iter() {
        println!("{} items in {:?}", event.items, event.duration);
    }
    println!("{:?}", metrics.snapshot());
    Ok(())
}
```

Counters and events contain no paths, credentials or server names.
Use a separate collector per deployment or tenant if isolation matters.

### Notice edits before expiry

Add `.watch_metadata()` before `.connect()` in the read-only cache example
to subscribe to filer changes under the selected root. The first event or
idle heartbeat must arrive within the metadata request budget. Allow time
for an idle heartbeat on each fallback attempt. This requires permission
for Ping and SubscribeMetadata.

One background worker per watched client invalidates the entire cache on
the next operation after a change. While reconnecting after a detected
disconnect or 20 seconds of silence, reads bypass the cache. The new
subscription starts with an empty cache. Existing handles and directory
cursors keep their original view. Notifications can be delayed or missed,
especially across filers. Keep the TTL short and use uncached reads for
strict freshness.

## Deployment limits

- Tested with SeaweedFS 4.59 and [8eb6bf603](https://github.com/seaweedfs/seaweedfs/commit/8eb6bf603492d81c787660841faf3802811eb7c5).
  Use a trusted, homogeneous cluster with batch lookups
  and reachable volume servers. Writable clients also require IF_ENTRY_EQUAL,
  metadata events, rename-noreplace support and
  enforcement of `require_no_ttl` on both `AssignVolume` and `CreateEntry`.
  The client checks the cipher setting and, for writable clients, the rename
  capability at connection time. Verify TTL enforcement separately before
  allowing writes. Older filers can silently ignore these fields. Both
  transports default to plaintext. Set `Builder::tls` to require encryption.
  The root selects a namespace. Enforce access controls separately.
- Use ordinary files and directories. Inline files, plain chunks and
  gzip chunks are supported. For gzip, even a range read streams and
  verifies all gzip members, retaining only the requested bytes. Both
  encoded and decoded chunks must fit within 64 MiB for gzip. Mixed inline
  and chunk data, remote chunks, symlink traversal, hard-link creation and
  writes to linked entries are outside this version.
  Root metadata for `/` is synthetic. Each read or write transfers at most
  64 MiB. Use ranges for larger files. Ordinary chunk-backed files support
  append and positional writes without reading existing data. A partial
  update involving inline content, manifests or more than 4,096 descriptors
  rebuilds the file and requires both sizes to fit within 64 MiB. Copies
  stream through 16 MiB windows and publish once. The destination must
  fit in 4,096 chunk descriptors, including the retained prefix. A failed
  copy can leave orphaned uploads. Keep the source stable during a copy.
- Reads expand nested chunk manifests only for the requested range and
  honor truncation at each level. A read allows 16 levels, 256 manifests,
  65,536 chunk descriptors and 8 MiB of decoded manifest data. Each
  manifest must fit in 1 MiB before and after decompression. Expansion
  has a 30-second deadline. Missing child volume routes require LookupVolume.
- Read-side filer requests, directory stream consumption and each volume attempt
  have separate 30-second upper bounds. A batch can take longer. A missing volume
  route or a missing chunk on a volume indicates stale data access, not
  absence of the path. Reopen stale handles. A valid range response must
  match the requested interval. The stored bytes may extend past the
  logical end of a truncated chunk. Discarded bytes are never returned.
- Mutations execute in order. A single write uploads up to four independent
  4 MiB chunks concurrently and waits for the whole group before continuing.
  Publication follows successful upload of every chunk. Conditional updates compare the previous
  entry, and creates use exclusive publication. Batches are not transactions.
  Writes require storage without TTL. The client attempts to delete only its
  new uploads if a part fails or the filer explicitly rejects publication.
  Cleanup is best effort. Crashes, unreachable replicas or an ambiguous
  reply can leave orphaned data. After an unknown outcome, reopen the path
  uncached, check its size and contents against the intended version and
  reconcile other writers before retrying. Never blindly repeat an append
  or delete assigned chunks that might already be visible. Use the cluster's
  orphan reconciliation procedure after quiescing writes.
- Handles track same-client renames when the client can verify the moved
  file. A failed refresh detaches the handle from the path so subsequent
  writes fail. Other clients can invalidate the
  underlying chunks or read tokens. Reopen after outside changes. No
  cross-client open-unlink lifetime or atomic append guarantee is provided.

## Verification

From the vNFS checkout, run the offline tests and optionally exercise a
**disposable** filer. Live tests create and remove directories.

```sh
./scripts/test-rust.sh --package vfsi-seaweedfs --lib
VFSI_SEAWEEDFS=127.0.0.1:28888 cargo test --locked -p vfsi-seaweedfs --lib -- --ignored
VFSI_SEAWEEDFS=127.0.0.1:28888 ./scripts/test-rust.sh --package vfsi-seaweedfs --test live
```

The companion fork's `test/vfsi/failover.py` exercises process stalls,
replica loss and filer failover with the `failover_probe` example on Linux.

See [benchmarks](BENCHMARK.md) for measured results and reproduction steps.
The pinned [filer schema](proto/filer.proto) comes from
[weed/pb/filer.proto](https://github.com/seaweedfs/seaweedfs/blob/8eb6bf603492d81c787660841faf3802811eb7c5/weed/pb/filer.proto)
under the [upstream Apache license](proto/LICENSE). The build generates
only client bindings and uses a bundled protoc.

### Batched ranges

Positioned reads can share a request with overlapping successors on the same
open file. The optimization covers windows of at most 64 KiB in one data
chunk, honors the configured per-read cap and leaves cached windows separate.
Each logical read retains its own bytes and EOF flag. Relative reads on one
descriptor advance in order, while other handles can make progress in parallel.
Mixed batches admit small requests alongside bulk reads under one concurrency cap.
