# Rust workflow helpers

`vnfs::helpers` contains high-level workflows built only on the public `Vfsi`
and `FileHandle` contracts. It is part of `vnfs`, not a separate dependency.

## Application bridges

`helpers::PathMapper` maps local paths to a root-relative namespace without owning
a filesystem. Use `nfs::mount::NfsMountSession` to bind a validated NFS connection to a mapping.
Use `helpers::ResolvePath::Follow` for existing source operands and `NoFollow` for links,
removal operands and new destinations. Mapping preserves non-UTF-8 paths and
rejects operands outside the mapping root. It is not race-free confinement or a
kernel/direct-client cache-coherence mechanism. Keep mount configuration stable
for the session's lifetime.

Use `map_many` to stop on the first invalid path. For independent fallback,
`mapper.map_each(paths, policy).dispatch(|valid| fs.read_dirs_each(valid, options))`
submits only mapped paths and restores input order, including duplicates and
local failures. `OperandPaths::new(typed, backend_root).render(entry.path())`
restores the operand spelling for display without a filesystem lookup.

On Linux, `NfsMount::discover_operand(path, policy)` selects the directory itself
or a file's parent and returns the corresponding backend path. Use
`mount.connect_session()` to open that snapshot. Expanding to the whole mount
changes the root, so map operands again after expansion.

For direct NFS clients, `nfs::mount::NfsMountSession::from_mount` combines mount
discovery, connection, mount details, and local-to-remote path mapping. Use it
when a tool needs to group paths by mount or report the discovered server while
also issuing direct vector operations. It performs one discovery and validates
the pinned mount again when connecting. It does not make direct NFS operations
coherent with concurrent kernel-mounted access.

`VfsiExt::visit_dirs_ordered` provides lazy, application-ordered directory
listings with entry/path/depth budgets and admission before child-directory I/O.
Its comparator borrows immutable entries, so sorting cannot rewrite validated
paths or metadata. Native lifecycle and ordered visitors retain page
continuations and parent-relative child seeds across unlocked callbacks. Child
reads start after admission; path-only backends keep strict no-follow descent.
For an application-owned frontier, `Vfsi::vlistdir_pages` returns owned pages
and optional unique cursors in cohorts of at most 32 operands, split by backend
capacity. Continuations pin the opened directory; a child seed resolves its
name relative to the observed parent and does not pin that child's identity. It lets tools such as `ls` retain their sort and display policy without owning a
second traversal engine. Use `walk` with `WalkOptions::new(listing_options).with_enter_leave(true)` for pre/post-order entry
events and `vlistdirs` to batch independent, already-approved directories.

`helpers::copy_to_writer` streams a source to a caller-owned `std::io::Write`
destination. It handles short writes, uses bounded read chunks, and stops on
writer failure without replay. Opening/truncating, publication, metadata and
flushing remain application policy. For a shared filesystem destination, prefer
the existing vectorized `copy_items` workflows.

```rust,no_run
use vnfs::files::{StreamOptions};
use vnfs::helpers::ResolvePath;
use vnfs::nfs::mount::NfsMountSession;
use vnfs::helpers::copy_to_writer;

let session = NfsMountSession::from_mount("/mnt/data")?;
let source = session.map("/mnt/data/input", ResolvePath::Follow)?;
let mut output = std::fs::File::create("output")?;
copy_to_writer(session.fs(), source, &mut output,
    StreamOptions::new().with_chunk_size(std::num::NonZeroUsize::new(1024 * 1024).unwrap()))?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

For multiple admitted destinations, `helpers::copy_to_writers` keeps ordered
streaming by default and continues to accept `StreamOptions`. Opt into
interleaved continuation reads with
`WriterCopyOptions::from(stream_options).with_round_robin(read_budget)`, where
`read_budget` is a nonzero aggregate payload limit. Cohorts open at most 32
sources, and both the requested budget and the client's read limit are honored.
The budget excludes client/RPC overhead and destination storage. Files may
advance together, so an error can leave several writers partial; input indices
are not completion boundaries. Destination admission, metadata, flushing and
publication remain caller responsibilities.

When the application also needs mount information, use the bundled session
instead of separately discovering the mount and constructing a path mapper:

```rust,no_run
use vnfs::directory::{Attributes, AttrsOptions};
use vnfs::files::{Vfsi, VfsiExt};
use vnfs::helpers::ResolvePath;
use vnfs::nfs::mount::NfsMountSession;

let session = NfsMountSession::from_mount("/mnt/nfs/project")?;
let path = session.map("/mnt/nfs/project/README", ResolvePath::Follow)?;
let attrs = session.fs().attrs_batch(&[path], AttrsOptions::new()
    .with_fields(Attributes::MODE | Attributes::SIZE))?;
assert!(attrs[0].contains(Attributes::MODE | Attributes::SIZE));
println!("NFS server: {}", session.mount().host());
# Ok::<(), Box<dyn std::error::Error>>(())
```

## TreeBuilder

```rust,no_run
use vnfs::files::{VfsiExt};
use vnfs::nfs::{Nfs};
use vnfs::helpers::TreeBuilder;

let fs = Nfs::connect("server.example.com")?;
let tree = TreeBuilder::new()
    .add_file("config/app.conf", "host = localhost")
    .add_empty_file("logs/app.log")
    .add_directory("data/raw")
    .create(&fs, "/new-workspace")?;

// Optional, explicit cleanup. Dropping `tree` does not delete anything.
fs.remove_dir_all(tree.root())?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

The same builder accepts mounted/routed clients through `Vfsi`. Paths are
relative to the tree root in that client's namespace. The root's parent must
exist; the root itself must not. Entries cannot escape lexically through `..`
or absolute paths. This is not protection against concurrent namespace changes
or symlinks in the root's ancestors: use trusted parents.

Planning performs no I/O. It validates all entries and infers each parent once.
Creation batches directories by depth, then files through vector OPEN,
WRITE-all, and CLOSE. File contents remain borrowed from the plan during writes.
`vmkdir` is also available directly on clients for bulk directory creation
when the parents already exist.

Defaults: 64 entries per batch, 10,000 entries (including inferred parents),
16 MiB of contents plus planned paths, and at most 128 path components.
Configure `batch_size`, `max_entries`, and `max_total_bytes` before adding entries.
Backend negotiated compound limits can split batches further.

Creation is not transactional. An I/O failure can leave a partial tree; it is
not silently retried, rolled back, or deleted. Errors retain protocol status,
path, and the original declaration index. Explicit directories can be repeated,
but duplicate files and file/directory collisions are rejected before I/O.

YAML loading, automatic temporary-root selection, file permissions, and cleanup
guards are intentionally not included in this initial helper.

Tests cover local semantics and injected partial failures. The live NFS test
compares compound counts against the same tree created with a batch size of one.

```sh
VFSI_NFS_SERVER=127.0.0.1:2049 VFSI_NFS_REQUIRED=1 \
  cargo test -p vnfs --test tree_builder_nfs -- --nocapture
```

Set `VFSI_NFS_MINOR=1` or `2` to test just one minor version. CI exercises both
in its existing NFS integration matrix.

## Copy, move, and tree statistics

```rust,no_run
use vnfs::nfs::{Nfs};
use vnfs::directory::{ListDirOptions};
use vnfs::helpers::copy_items;
use vnfs::helpers::tree_stats;
use vnfs::helpers::TransferOptions;

let fs = Nfs::connect("server.example.com")?;
let result = copy_items(&fs, &["/input/images", "/input/config"], "/output",
    TransferOptions::new().with_batch_size(std::num::NonZeroUsize::new(64).expect("nonzero tuning value")).with_chunk_size(std::num::NonZeroUsize::new(1024 * 1024).expect("nonzero tuning value")))?;
println!("copied {} files", result.files_copied);
let stats = tree_stats(&fs, "/output", ListDirOptions::new())?;
println!("{} files, {} logical bytes", stats.files, stats.file_bytes);
# Ok::<(), Box<dyn std::error::Error>>(())
```

`copy_items` accepts mixed file/directory roots and defaults to placing their
basenames under the destination directory. `CopyLayout::Contents` places each
directory's children directly there; regular files still keep their basenames.
`copy_tree` maps one directory to an exact destination root. Destination parents
must exist. Directory pages are consumed lazily, with bounded OPEN/READ/WRITE/
CLOSE vectors. Read storage is bounded by the client's `max_read_bytes`, chunks
and batch size; entry/path/depth limits bound traversal. There is no eager size
prewalk. Relative paths start at the client's root, not the process's working
directory; `..`, lexical overlaps and duplicate container destinations are rejected.

Files default to exclusive creation (`Existing::Error`). `Existing::Skip` retains
existing files; it currently reserves destinations individually to preserve
its reservation/failure phases. Failed all-success OPEN collection cannot undo
creation or truncation; per-input outcomes do not provide rollback. `Existing::Replace`
unlinks existing regular files before exclusive creation, protecting unrelated
hard links from truncation. It selects native vector COPY when the paths share a
copy route and neither progress nor permission preservation is requested.
Transfers across incompatible routes use bounded reads and writes on open
handles. Native COPY sets `bytes_copied` to `None`. Links and special objects
are rejected unless explicitly skipped. New files initially use mode 0600;
`with_preserve_permissions(true)` applies source file permission bits after completion
and fails if the backend cannot supply/apply them. It does not preserve directory
modes, ownership, timestamps, ACLs, sparse layout or hard-link topology.

`copy_items_with_progress` and `copy_tree_with_progress` accept a synchronous,
fallible callback returning `ControlFlow`. Byte progress counts accepted writes,
not durability; directory events have zero file sizes/bytes. Stop takes effect
after the current vector wave, so sibling writes may already have completed.
Descriptor copies ignore growth past the initially observed size and fail on premature EOF.

`move_items` and its progress variant delete a root only after copying and
explicit CLOSE succeed, without skips or cancellation. `Container + Replace`
without progress or depth overrides attempts an atomic rename to an absent
destination. Renaming a directory moves all its children intact, including
links and special files. The unsupported-entry policy applies to inspected
roots and to entries visited during copying. Cross-device, existing-destination
and unsupported-rename errors
permit copy/delete fallback for the explicitly failed inputs. Confirmed renames
are counted directly; unknown outcomes never trigger copy/delete fallback.
Other modes copy first, preserving exclusive conflict checks. Failure,
cancellation, or skipped entries retain sources that have not already been
renamed or removed; completed work is not rolled back. A failed copy can leave
two copies. No ambiguous write or rename is replayed by these helpers.

`Vfsi::vrename` accepts `RenameMode::NoReplace` for an atomic
absent-destination check and `RenameMode::Exchange` to exchange two existing
names atomically. The Linux local backends use `renameat2`; direct NFS and SMB
backends return `Unsupported` for these modes because their exposed rename
operations cannot promise those guarantees. A lost transport reply is never retried.

These are nontransactional workflows over **trusted, stable namespaces**. They
do not sandbox ancestor symlinks or concurrent namespace changes, snapshot files,
rollback output, or guarantee durability. Replacement failures can leave missing
or partial destinations. Use quiescent source trees, particularly for moves.

`tree_stats` folds recursive directory pages without materializing the tree or
issuing per-child stats. It reports logical bytes, counts hard links per name,
does not follow symlinks, and includes the root directory. ListDirOptions controls
its depth/entry/path budgets; explicitly truncated depth reports only that portion.
