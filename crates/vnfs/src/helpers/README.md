## Copy, move, and tree statistics

Use `copy_items` to copy several paths into one destination. The following
example then counts the files and logical bytes under that destination.

```rust,no_run
use std::num::NonZeroUsize;
use vnfs::directory::ListDirOptions;
use vnfs::helpers::{TransferOptions, copy_items, tree_stats};
use vnfs::nfs::Nfs;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let fs = Nfs::connect("server.example.com")?;
    let options = TransferOptions::new()
        .with_batch_size(NonZeroUsize::new(16).unwrap())
        .with_chunk_size(NonZeroUsize::new(256 * 1024).unwrap());
    let sources = ["/input/images", "/input/config"];
    let result = copy_items(&fs, &sources, "/output", options)?;
    println!("copied {} files", result.files_copied);
    let stats = tree_stats(&fs, "/output", ListDirOptions::new())?;
    println!("{} files, {} logical bytes", stats.files, stats.file_bytes);
    Ok(())
}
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

`Vfsi::vrename_each` accepts `RenameMode::NoReplace` for an atomic
absent-destination check and `RenameMode::Exchange` to exchange two existing
names atomically. The Linux local backends use `renameat2`. Standard NFS
and SMB return `Unsupported` for these modes. The experimental NFSv4.2
[RENAME2 extension](https://github.com/vmingchen/vnfs/blob/main/docs/NFS_EXTENSIONS.md)
also supports `ReplaceIf` and `ExchangeIf` with a destination guard from
`Vfsi::rename_guard`. Inspect both names after an ambiguous transport failure.

These are nontransactional workflows over **trusted, stable namespaces**. They
do not sandbox ancestor symlinks or concurrent namespace changes, snapshot files,
rollback output, or guarantee durability. Replacement failures can leave missing
or partial destinations. Use quiescent source trees, particularly for moves.

`tree_stats` folds recursive directory pages without materializing the tree or
issuing per-child stats. It reports logical bytes, counts hard links per name,
does not follow symlinks, and includes the root directory. ListDirOptions controls
its depth/entry/path budgets; explicitly truncated depth reports only that portion.

## Map local paths to a client

`helpers::PathMapper` maps local paths to a root-relative namespace without owning
a filesystem. Use `nfs::mount::NfsMountSession` to bind a validated NFS connection to a mapping.
Use `helpers::ResolvePath::Follow` for existing source operands and `NoFollow` for links,
removal operands and new destinations. Mapping preserves non-UTF-8 paths and
rejects operands outside the mapping root. It is not race-free confinement or a
kernel/direct-client cache-coherence mechanism. Keep mount configuration stable
for the session's lifetime.

Use `map_many` to stop on the first invalid path. For independent fallback,
`mapper.map_each(paths, policy).dispatch(|valid| fs.vlist_each(valid, options))`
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

Use one session to inspect the mount and query metadata for a mapped path.

```rust,no_run
use vnfs::directory::{Attributes, AttrsOptions};
use vnfs::helpers::ResolvePath;
use vnfs::nfs::mount::NfsMountSession;
use vnfs::ScalarExt;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let session = NfsMountSession::from_mount("/mnt/nfs/project")?;
    let path = session.map("/mnt/nfs/project/README", ResolvePath::Follow)?;
    let options = AttrsOptions::follow(Attributes::MODE | Attributes::SIZE);
    let attrs = session.fs().attrs_with(path, options)?;
    println!("size: {:?}", attrs.len());
    println!("NFS server: {}", session.mount().host());
    Ok(())
}
```

## Choose directory traversal order

Use `VfsiExt::walk_ordered` to sort entries and decide which
subdirectories to visit before reading them. The comparator borrows
entries. The client enforces entry, path, and depth limits. Use `walk`
with `WalkOptions::tree().with_enter_leave(true)` for events before
and after visiting each directory.

Use `Vfsi::vwalk_pages_each` for independent directories. To manage the traversal
yourself, use `Vfsi::vlist_pages_each`. It returns owned pages and optional
cursors, processing up to 32 inputs at a time within backend limits.
A continuation keeps its directory open. A child cursor resolves the name
relative to the observed parent when you use it, so the child may have
changed in the meantime.

## Stream files to Rust writers

`helpers::copy_to_writer` streams a source to a caller-owned `std::io::Write`
destination. It handles short writes, uses bounded read chunks, and stops on
writer failure without replay. Opening/truncating, publication, metadata and
flushing remain application policy. For a shared filesystem destination, prefer
the existing vectorized `copy_items` workflows.

```rust,no_run
use vnfs::files::StreamOptions;
use vnfs::helpers::{ResolvePath, copy_to_writer};
use vnfs::nfs::mount::NfsMountSession;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let session = NfsMountSession::from_mount("/mnt/data")?;
    let source = session.map("/mnt/data/input", ResolvePath::Follow)?;
    let mut output = std::fs::File::create("output")?;
    copy_to_writer(session.fs(), source, &mut output, StreamOptions::new())?;
    Ok(())
}
```

For multiple destinations, `helpers::copy_to_writers` streams files in input
order by default. Pass `StreamOptions` to set the chunk size. Opt into
interleaved continuation reads with
`WriterCopyOptions::from(stream_options).with_round_robin(read_budget)`, where
`read_budget` is a nonzero aggregate payload limit. Cohorts open at most 32
sources, and both the requested budget and the client's read limit are honored.
The budget excludes client/RPC overhead and destination storage. Files may
advance together, so an error can leave several writers partial; input indices
are not completion boundaries. Destination admission, metadata, flushing and
publication remain caller responsibilities.

### Copy between clients

Use `copy_files_between` for regular files on different clients. The
destination directories must exist and the files must be new. The helper
uses bounded batches and reports the original pair index on failure.
Keep both namespaces stable during the copy.

```rust,no_run
use vnfs::helpers::copy_files_between;
use vnfs::nfs::Nfs;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let source = Nfs::connect("source.example.com")?;
    let destination = Nfs::connect("archive.example.com")?;
    let pairs = [("reports/a", "backup/a"), ("reports/b", "backup/b")];
    let summary = copy_files_between(&source, &destination, &pairs)?;
    println!("Copied {} files", summary.files_copied);
    Ok(())
}
```

## Aggregate directories while walking

Use [DirectoryFold] when each directory needs a subtotal, even if the backend
interleaves pages from different branches. This example counts non-directory
entries under each directory and merges child totals into the parent.

```rust,no_run
use vnfs::directory::{ListDirControl, TraversalCompletion};
use vnfs::helpers::DirectoryFold;
use vnfs::{Vfsi, VfsiExt};

fn count(fs: &impl Vfsi) -> Result<usize, Box<dyn std::error::Error>> {
    let mut counts = DirectoryFold::new("/", 0usize);
    let done = fs.walk_pages(&["/"], fs.limits().walk_options(), |index, page| {
        let positions = counts.positions(index, &page)?;
        for (pos, entry) in positions.zip(page.entries) {
            let (path, attrs) = entry.into_parts();
            if attrs.is_dir() {
                counts.admit(pos, path, 0)?;
            } else {
                *counts.parent_mut(pos)? += 1;
            }
        }
        Ok(ListDirControl::Continue)
    })?;
    if done != [TraversalCompletion::Complete] {
        return Err("walk stopped early".into());
    }
    Ok(counts.reduce(|parent, child, _depth| {
        *parent += child;
        Ok(())
    })?)
}
```

The example counts each hard link separately. Use
[DirectoryFold::depth_first_key] to choose which occurrence to count when
a link should belong to its first directory in depth-first order.
