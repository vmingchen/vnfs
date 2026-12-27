# Streaming, resource limits, and mount routing

## Bound allocations

A `vread`, `vread_to_strings`, or `vread_ops_each` batch can return up to 16 MiB
by default. Use `ReadOptions` to set a different limit for one call.
The following batch can read up to 32 MiB across both files.

```rust,no_run
use std::num::NonZeroUsize;
use vnfs::files::ReadOptions;
use vnfs::VfsiExt;

# fn example(fs: &vnfs::nfs::Nfs) -> vnfs::VResult<()> {
let limit = NonZeroUsize::new(32 * 1024 * 1024).unwrap();
let options = ReadOptions::new().with_max_total_bytes(limit);
let files = fs.vread_with(&["/file-1", "/file-2"], options)?;
println!("read {} files", files.len());
# Ok(())
# }
```

Before dispatch, the combined lengths of all requested ranges and caller-provided
buffers must fit the budget. The bytes returned by these reads reduce the budget
available for whole files. A whole file that exceeds the remaining budget fails
without returning truncated data.

The limit covers logical payload bytes. RPC envelopes, allocator overhead and
other process memory are outside it. Read pools have their own limits.

Configure defaults with `NfsBuilder::limits(ResourceLimits)` or
`Auto::with_limits(ResourceLimits)`. Directory entry/path-byte limits bound
listings and traversal separately; `ListDirOptions::unlimited()` opts out.
`Attributes` chooses fields READDIR obtains without per-entry stats. Sparse
getters return `None` when a field was not returned.

## Large files and parallelism

Use `stream` for one file and `vstream` for several. Both use the
client's chunk size, which defaults to 1 MiB. To change it for one call,
pass `StreamOptions` to `stream_with` or `vstream_with`.
The server's negotiated limits and short reads can produce smaller chunks.
Process `chunk.data` at `chunk.offset` before checking `chunk.eof`. Each
completed file signals EOF once, either with its last bytes or in a separate
empty chunk. An empty file signals EOF at offset zero. The callback can call
the client again.

Use `vstream_each` to keep each file's outcome, including failures. The example
below counts bytes separately for each input. The `?` handles
errors that prevent the call from returning individual outcomes. Check each
outcome to see which files finished successfully.

```rust,no_run
use std::num::NonZeroUsize;
use std::ops::ControlFlow;
use vnfs::files::StreamOptions;
use vnfs::Vfsi;

# fn example(fs: &vnfs::nfs::Nfs) -> vnfs::IoResult<()> {
let paths = ["/dataset/images", "/dataset/labels"];
let size = NonZeroUsize::new(256 * 1024).unwrap();
let options = StreamOptions::new().with_chunk_size(size);

let outcomes = fs.vstream_each(&paths, options, |index, chunk| {
    let end = chunk.offset + chunk.data.len() as u64;
    if chunk.eof {
        println!("{}: {end} bytes", paths[index]);
    }
    Ok(ControlFlow::Continue(()))
})?;

for (index, outcome) in outcomes.into_iter().enumerate() {
    let path = paths[index];
    if let Err(error) = outcome {
        eprintln!("{path}: {error}");
    }
}
# Ok(())
# }
```

A callback error affects its file. Returning `Ok(ControlFlow::Break(()))` stops
delivery for the whole call, even on an EOF chunk. Closing a file can still
fail after EOF. Errors retain the offset accepted by successful
callbacks, though a failing callback may have consumed additional bytes.
`vstream` and `vstream_with` report the first error in input order.
Streaming does not provide a snapshot.

### Parallel reads

Cloning a client shares its connection. To run separate batches in parallel,
create independent sessions with `connect_pool` and choose a session for
each batch with `next_client`. Each batch stays on one session.

For one large file, `connect_read_pool` reads several ranges concurrently
and delivers them in order. The pool keeps its sessions open between files.
Its `read_stream` callback receives an offset and bytes. Check the returned
`StreamCompletion` for completion, including when an empty file produces
no callbacks.

```rust,no_run
use std::num::NonZeroUsize;
use std::ops::ControlFlow;
use vnfs::nfs::{Nfs, NfsReadPoolOptions};

# fn example() -> vnfs::IoResult<()> {
let options = NfsReadPoolOptions::new()
    .with_worker_count(NonZeroUsize::new(2).unwrap());
let mut pool = Nfs::builder("nfs.example.com").connect_read_pool(options)?;

pool.read_stream("/dataset/images", |offset, chunk| {
    println!("{} bytes at {offset}", chunk.len());
    Ok(ControlFlow::Continue(()))
})?;
# Ok(())
# }
```

The defaults are four workers, 1 MiB chunks, up to eight outstanding ranges,
and a 16 MiB buffer budget. The budget must hold at least one chunk and
can reduce the number of active workers. Each worker opens and closes its
file handle for each stream. Stopping waits for outstanding reads to finish.
The callback cannot reenter the same pool.

Tune chunk sizes, workers, and buffer caps against the same file/server, with
cold and warm runs reported separately. The repository's
[large-file benchmark](https://github.com/vmingchen/vnfs/blob/main/crates/vnfs/examples/large_file_read_benchmark.rs)
compares single-session and pooled reads and reports setup separately.

## Directory callbacks

Use `walk_pages` to process a directory or a tree one page at a time.
To collect immediate children, use `list` for one directory or `vlist`
for several. Use `vlist_each` to keep a separate result for each directory.
To collect recursive listings, use `tree` for one root or `vtree` for
several. Both include the starting directory of each tree. Listing and tree
helpers override the recursion flag and preserve the other settings, including
metadata selection and resource limits. `walk_ordered` always descends unless
the visitor, predicate or limits prevent it.

`walk_pages` reports the first error in input order. Use
[`vwalk_pages_each`](crate::Vfsi::vwalk_pages_each) for a separate outcome per root.
For manual pagination, [`vlist_pages_each`](crate::Vfsi::vlist_pages_each)
fetches one page per directory. Check each outcome and pass its continuation
cursor with the same path to fetch the next page. Use
[`ListDirOptions::with_page_size`](crate::directory::ListDirOptions::with_page_size)
to tune individual requests, including those made by `walk_pages`. Native
clients request at most 128 entries per page. `with_max_entries` limits
the entire walk. For manual pagination, each call has its own budget.
Use [`remaining_after`](crate::directory::ListDirOptions::remaining_after)
to deduct entries and path bytes already collected.

For multiple roots, [`walk_entries`](crate::VfsiExt::walk_entries) borrows
one entry at a time. [`walk_pages`](crate::VfsiExt::walk_pages) delivers
owned pages, including empty directories. Both accept `ControlFlow` to
continue or stop. Page visitors can also return `ListDirControl::Prune`
to skip selected children.

Use [`walk`](crate::VfsiExt::walk) to visit entries. Return `SkipSubtree`
to skip a directory before reading it, even in paged mode.

```no_run
use vnfs::directory::{WalkControl, WalkOptions};
use vnfs::{Vfsi, VfsiExt};
# fn example(fs: &impl Vfsi) -> vnfs::IoResult<()> {
let options = WalkOptions::tree()
    .with_include_root(true)
    .with_sort_by_name(true)
    .with_max_entry_depth(3);
fs.walk("/project", options, |event| {
    if event.is_hidden() {
        return Ok(WalkControl::SkipSubtree);
    }
    println!("{}", event.relative_path().display());
    Ok(WalkControl::Continue)
})?;
# Ok(())
# }
```

Use `with_contents_first(true)` to report directories after their children. With `WalkOptions::tree().with_enter_leave(true)`
you receive `Enter`, `Entry`, and `Leave` events in depth-first order.
Return `SkipSubtree` on `Enter` to prune a directory. Sorting and depth-first
events require bounded directory buffers. Plain entry traversal can use
native paging and makes no depth-first ordering guarantee.

Use [`walk_ordered`](crate::VfsiExt::walk_ordered) for a depth-first
walk that delivers a complete listing per directory. You supply the sort
order and choose which subdirectories to visit before the client reads them.

Stopping ends delivery for the whole traversal. Unfinished roots report
`Stopped`, and failures already known remain errors. Callbacks can reenter
the client and are never replayed. Changes to a directory during traversal
can invalidate continuation cookies.

## Filesystem object identity and open instances

`file_id()` alone is scoped to a filesystem and can repeat on another
filesystem. Request `Attributes::identity()` and use `Attrs::fs_obj_id()` to compare
`(fs_id, file_id)` where the backend supplies both. `fs_id()` reports the
filesystem component; it is independent of the mount used to reach the object. The local backend
reports (`st_dev`, `st_ino`); NFS reports its filesystem ID and file ID. These
values are scoped to a backend identity namespace, not globally unique across
unrelated servers or clients, and can be reused after deletion. A backend that cannot report both parts returns
no `FsObjId`.

Use `FsObjHandle` when you want to address the same object later, even if
its original path has been replaced. Check `Capabilities::OBJECT_HANDLES`
before relying on this optional feature. Capture files or directories with
`vobject_handles`. Paths follow symlinks. Pass the resulting slice directly
to `vattrs`, `vfilesystem_stats`, or metadata updates. To mix operand types,
use `Target::Path`, `Target::Opened`, and `Target::Handle` in one vector.

For file I/O, `vopen_handles` opens the captured regular files for reading.
`vopen_handles_with` also supports write and append access. Each successful
open has independent state and an empty diagnostic path. Permissions are
checked again. A handle can become stale, and a failed reopen never falls
back to the original name. Use `OpenedDir` for directory-relative operations.

Keep handles within the client that issued them or its clones. On Linux,
POSIX and io_uring pin one descriptor per capture and use `/proc/self/fd`
to reopen it. Drop unused handles promptly. NFS retains the server filehandle
and reopens with `OPEN(CLAIM_FH)`. `Auto` retains the original route.
Handles cannot be serialized or used after restarting the process.
Compare `FsObjId` to test object identity. Handle equality only identifies
clones of a token.

`OpenedFile` is the trait for an owned handle to one open instance. The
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

On Linux, use `Nfs::from_mount("/mnt/data")?` to connect directly to the
server behind an existing NFS mount. Paths start at the directory you
supply. The direct client and the kernel have separate caches.

The directory must be on an NFSv4.1 or NFSv4.2 TCP mount using AUTH_SYS.
The client verifies remote identity and preserves read-only restrictions.
Unsupported security modes and ambiguous path mappings fail. Use
`NfsBuilder::from_mount` to adjust settings before connecting.

Once connected, the client retains the remote filesystem root, credentials,
and read-only policy. Reconnect and new sessions made from a
resolved configuration do not consult the original kernel mount or discovery
path. `Auto` shares clients across equivalent endpoint/export/version/credential
mount aliases. Ordinary file copies across two direct NFS routes use
`FsClient::copy_to_client`. With `server-copy`, different NFSv4.2 servers can
transfer data directly using COPY_NOTIFY and COPY. Otherwise the client
streams the data. A partial or uncertain COPY stops without replay.
Symlink-preserving and reserved tree copies retain their separate routing
rules. Cross-client links and renames return `EXDEV`. Initial
link and rename routing can select the kernel for both operands when either
requires kernel path resolution on their shared mount. These operations keep
the selected route through execution.

`nfs::mount::NfsMount::discover` inspects without connecting. `nfs::mount::NfsMountSession`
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

Different paths can refer to the same file. Coordinate cache invalidation
when mixing direct and kernel I/O, or use `Posix` throughout to keep kernel
page-cache behavior.

## Diagnostics

Attach a `Telemetry` handle to count RPCs for a specific client.

```no_run
use vnfs::nfs::{Nfs, Telemetry};
use vnfs::VfsiExt;

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let telemetry = Telemetry::default();
let fs = Nfs::builder("nfs.example.com")
    .telemetry(telemetry.clone())
    .connect()?;
let _files = fs.vread(&["/config.toml", "/defaults.toml"])?;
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
