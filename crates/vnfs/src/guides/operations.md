# Streaming, resource limits, and mount routing

## Bound allocations

`vread` shares one byte budget across the batch. The default is 16 MiB.
`ReadOptions` accepts a nonzero per-call override. `None` uses the client limit.

Before dispatch, the combined lengths of all requested ranges and caller-provided
buffers must fit the budget. The bytes returned by these reads reduce the budget
available for whole files. A whole file that exceeds the remaining budget fails
without returning truncated data.

The limit covers logical payload bytes. RPC envelopes, allocator overhead and
other process memory are outside it. Read pools have their own limits.

```rust,no_run
use vnfs::prelude::*;
use vnfs::files::{ReadOp, ReadOptions, StreamOptions};
use vnfs::directory::{Attributes, ControlFlow, ListDirOptions};
use std::num::NonZeroUsize;
# fn example(fs: &vnfs::nfs::Nfs) -> vnfs::Result<()> {
let results = fs.vread(
    [ReadOp::whole("/file-1"), ReadOp::whole("/file-2")],
    ReadOptions::new().with_max_total_bytes(NonZeroUsize::new(32 * 1024 * 1024).unwrap()),
)?;
# let _ = results;
# Ok(())
# }
```

Configure defaults with `NfsBuilder::limits(ResourceLimits)` or
`Auto::with_limits(ResourceLimits)`. Directory entry/path-byte limits bound
listings and traversal separately; `ListDirOptions::unlimited()` opts out.
`Attributes` chooses fields READDIR obtains without per-entry stats. Sparse
getters return `None` when a field was not returned.

## Large files and parallelism

`vstream` delivers bounded chunks (1 MiB by default), possibly smaller according
to negotiated limits. Its callback may reenter the client. Consume rather than
retain chunks to keep memory bounded; reads do not promise snapshot consistency.
The result contains one outcome per file, including successful siblings around a
failure. Callback errors affect their file; explicit Stop ends delivery for the
whole call. Errors retain the offset accepted by successful callbacks, while a
failing callback may have consumed additional bytes. `stream_batch` deliberately
selects the first error by input position and discards those richer outcomes.

```rust,no_run
use vnfs::prelude::*;
use vnfs::files::{ReadOp, ReadOptions, StreamOptions};
use vnfs::directory::{Attributes, ControlFlow, ListDirOptions};
use std::num::NonZeroUsize;
# fn example(fs: &vnfs::nfs::Nfs) -> std::result::Result<(), vnfs::error::IndexedError> {
let mut bytes_seen = 0u64;
fs.stream_batch(
    &["/dataset/large.bin"],
    StreamOptions::new().with_chunk_size(NonZeroUsize::new(4 * 1024 * 1024).unwrap()),
    |index, offset, chunk| {
        assert_eq!(index, 0);
        assert_eq!(offset, bytes_seen);
        bytes_seen += chunk.len() as u64;
        Ok(ControlFlow::Continue(()))
    },
)?;
# Ok(())
# }
```

Clones share one serialized connection. `connect_pool` creates independent
sessions for parallel vector cohorts, distributed by `next_client`; it does
not split a vector across sessions. `connect_read_pool` pipelines ranges from
one file in order. Defaults are four workers, 1 MiB chunks, eight outstanding
ranges, and a 16 MiB buffer budget. Sessions persist across streams; worker
handles open/close per stream. Stopping waits for outstanding reads and closes
handles. More sessions can increase server load.

Tune chunk sizes, workers, and buffer caps against the same file/server, with
cold and warm runs reported separately. The repository's
[large-file benchmark](https://github.com/vmingchen/vnfs/blob/main/crates/vnfs/examples/large_file_read_benchmark.rs)
compares single-session and pooled reads and reports setup separately.

## Directory callbacks

`vlistdirs` delivers bounded pages and returns one outcome per root;
`vlistdir_pages` returns one owned page outcome per input cursor.
A root's filesystem or callback error does not cancel independent roots.
`Stop` ends delivery, marks unfinished roots `Stopped`, and retains failures
already known from submitted sibling work. Callbacks are never replayed.
Use `visit_dir_pages` or `dir_pages_batch` to require every root to succeed; these
helpers discard sibling outcomes on error and imply no retry safety.
Use `read_dirs` for flat listings, `read_dirs_each` for independent outcomes
with selected fields, or `read_trees` for recursive groups. Use `visit_entries`
for borrowed entries without retaining a listing.
`walk` visits entries. Pass
`WalkOptions::recursive().with_enter_leave(true)` for
depth-first Enter/Entry/Leave events and prune with `SkipSubtree` on Enter.
`Stop` ends the entire traversal. Sorting and lifecycle ordering require
bounded directory buffers; plain entry traversal retains native paging and
batching without guaranteeing depth-first order. Callbacks may reenter the
client; errors/stops can leave events undelivered. Concurrent mutation can
invalidate continuation cookies.

## Filesystem object identity and open instances

`file_id()` alone is scoped to a filesystem and can repeat on another
filesystem. Request `Attributes::identity()` and use `Attrs::fs_obj_id()` to compare
`(fs_id, file_id)` where the backend supplies both. `fs_id()` reports the
filesystem component; it is independent of the mount used to reach the object. The local backend
reports (`st_dev`, `st_ino`); NFS reports its filesystem ID and file ID. These
values are scoped to a backend identity namespace, not globally unique across
unrelated servers or clients, and can be reused after deletion. A backend that cannot report both parts returns
no `FsObjId`.

`FileHandle` is the trait for an owned handle to one open instance. The
generic concrete type is `vfsi_sync::OpenFile<F>`; `Fd` is a numeric backend
slot, and `FileOperand::Fd` references that slot without owning cleanup. Opening the same
object twice produces the same `FsObjId` and separate handles; closing one does
not close the other. Handle operations continue to address the opened object after
rename or unlink. A saved pathname is for diagnostics only.

Mount IDs and mount paths select a route; they are not file identities.
`Auto` resolves a path to an eligible underlying filesystem before dispatch,
then pins the chosen client on each opened handle. `Nfs::from_mount` resolves
the mounted path to a direct NFS client when the client is created.

## Existing mounts

On Linux, `Nfs::from_mount` discovers an absolute directory under an ordinary
NFSv4.1/4.2 TCP AUTH_SYS mount, verifies remote identity, preserves read-only
restrictions, and creates a direct connection. `NfsBuilder::from_mount` permits
tuning before connecting. Unsupported security or ambiguous mappings fail;
after connection, discovered configurations pin the remote filesystem root,
credentials, and read-only policy. Reconnect and new sessions made from a
resolved configuration do not consult the original kernel mount or discovery
path. `Auto` shares clients across equivalent endpoint/export/version/credential
mount aliases. Cross-client links and renames return `EXDEV`; native COPY returns
unsupported so helpers can stream through the resolved clients. Initial
link and rename routing can select the kernel for both operands when either
requires kernel path resolution on their shared mount. These operations keep
the selected route through execution.

`Nfs::discover_mount` inspects without connecting. `nfs::mount::NfsMountSession`
combines a connection with mapping host-local operands to remote paths.
Neither discovery nor connection establishes coherence with kernel caches.

`Posix` always uses the kernel. Opt-in `Auto` groups suitable read-write
AUTH_SYS NFS mounts for direct I/O and leaves local, SMB, Kerberos, and unsafe
mappings on the kernel route. Final symlinks and ambiguous create-if-missing
opens remain on the kernel route; supported exclusive creates may go direct.
`route_for` is a candidate; the opened file's `route()` is definitive. Handles
remain pinned, and ambiguous writes are never replayed through another
backend. Direct credentials are captured per connection; direct handle use
and retained directory-cursor reuse after a filesystem credential change are
rejected.

**Direct NFS clients do not share or invalidate kernel caches.** Aliases can
reach the same objects. Prefer `Posix` for exact kernel semantics or warm
page-cache reuse; coordinate caches explicitly when mixing direct and kernel I/O.

## Diagnostics

Use an opt-in handle for client-scoped, cumulative RPC counters:

```no_run
use vnfs::nfs::{Nfs, Telemetry};
# fn main() -> vnfs::Result<()> {
let telemetry = Telemetry::default();
let fs = Nfs::builder("127.0.0.1").telemetry(telemetry.clone()).connect()?;
// Perform operations through fs, then inspect without locking it.
println!("{:?}", telemetry.snapshot());
# Ok(())
# }
```

Clones share counters; separate handles are isolated. One handle on a pool
aggregates its members. Counters survive reconnect, include failed RPC attempts
and teardown, but exclude connection/reconnect handshakes. RPC time excludes
client lock wait, planning and handshakes. Snapshots are approximate during
concurrent calls and never reset another consumer's view. Byte counts measure
actual COMPOUND argument encodings, not RPC/auth/TCP overhead; authentication
refresh can encode a call again. No second encode or request-sized diagnostic
scratch allocation is needed. Telemetry is disabled by default.

`diagnostics::take_and_reset` drains process-wide counters, not per-client
statistics. Coordinate consumers; sampled fields are not an atomic snapshot.
Exact compound byte telemetry requires `VNFS_STATS=1` before the first compound.
These legacy counters count successful RPC completions only; the scoped handle
also counts transport failures. Both reuse actual encoding for byte counts.
Count actual RPCs when assessing batching—not API calls.
