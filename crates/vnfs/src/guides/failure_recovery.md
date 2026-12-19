# Failure, partial progress, and recovery

## Vectors are not transactions

If one operation fails, others in the same batch may already have succeeded.
The client cannot roll them back. Choose how much information to keep.

- Use helpers such as `read_files` or `walk_pages` if one error is
  enough. Their [`BatchResult`](crate::BatchResult) reports one error. An
  `IndexedError` identifies the affected input when possible.
- Use vector methods such as `vread` or `vwrite` to keep every result.
  First check whether the call itself failed. Then check each input's
  outcome, in the order you supplied the inputs.

### Keep per-file read results

Use `read_files` when all files are required. If a missing file should leave
the other results available, submit `ReadOp::whole` requests with `vread`.

```rust,no_run
use vnfs::files::{ReadOp, ReadOptions};
use vnfs::Vfsi;

# fn example(fs: &vnfs::nfs::Nfs) -> vnfs::Result<()> {
let paths = ["/config", "/optional"];
let reads = paths.iter().map(ReadOp::whole);
let outcomes = fs.vread(reads, ReadOptions::new())?;

for (path, outcome) in paths.iter().zip(outcomes) {
    match outcome {
        Ok(read) => println!("{path}: {} bytes", read.bytes_read()),
        Err(error) => eprintln!("{path}: {error}"),
    }
}
# Ok(())
# }
```

### Decide whether to retry

An error's index tells you which input failed. It cannot tell you which
other operations completed. One batch can span several NFS COMPOUND RPCs.
Within each COMPOUND the server stops at the first failing operation.
Independent requests in other RPCs can still succeed.

Check each `OpError` for the underlying I/O error and its `FailureState`
(`NotAttempted`, `Failed`, or `Unknown`). Write errors can report acknowledged
bytes. Stream errors can report the offset reached by successful callbacks.
If you need this information, keep the vector results. An `IndexedError`
discards this detail. Check the destination before repeating a write whose
outcome is uncertain.

Use `kind()` on the underlying error for portable handling. For more
detail, `vnfs::error::native_status` can identify an errno or protocol
status, and `vnfs::error::transport_kind` can classify transport errors.
Both can return `None`. Use `raw_os_error()` only for OS error codes.

## Short I/O and ownership

Range reads and default writes can succeed with fewer bytes than requested.
Whole-file reads reach EOF on success. `WriteOptions::new().with_write_all(true)`
completes successful short writes; it does not replay failed or ambiguous
writes or guarantee durability.
Positional I/O preserves the handle cursor.

`ReadOp::into` borrows caller buffers only during `vread`. A success reports
offset, byte count, and EOF; `data()` is `None` because the bytes are in the
caller buffer. On error that buffer's contents are unspecified. Failed reads
return their cause and failure state without a partial result.

`vclose(&mut files)` returns one outcome per input and disarms every
confirmed success, even when a sibling fails. Failed or uncertain inputs
retain cleanup ownership; already closed inputs succeed without dispatch.
`close_files(&mut files)` keeps the handles and reports the first error in
input order. Passing `close_files(files)` consumes them and lets drop attempt
any remaining cleanup.
Retained ownership does not establish remote open state.

## Automatic NFS recovery

The direct NFS client can reconnect and retry side-effect-free reads and
metadata queries once after supported transport or session failures. Reconnect
attempts use bounded exponential backoff through `NfsRecoveryPolicy`.
Configure `Nfs::builder(host).auto_reconnect(false)` before connecting to disable
automatic recovery. Once a native pathname read has confirmed bytes, the
client stops if completing that range would require reconnecting. Looking up
the pathname again could select a different file. The native layer tracks
the confirmed prefix internally. Public `vread` reports the error and failure
state without exposing that prefix. Use `vstream` to track progress through
successful callbacks.

Recovery reopens retained NFS objects with batched `OPEN(CLAIM_FH)`, preserving
descriptor numbers, offsets, and independent open owners. Saved paths are
diagnostic: rename or pathname replacement cannot retarget recovery. Stale or
expired filehandles and revoked permissions still fail. Mount-derived clients
verify their pinned remote root and credentials, preserve read-only policy,
and do not revisit kernel mount discovery when reconnecting.

Python reader restoration creates new open instances by name after replacing
a session. It checks the complete `(fs_id, fileid)` pair; missing identity or
a different object fails closed. Rename or unlink can prevent that restoration.

Lost replies to create, write, rename, copy, remove, and other mutations are
not automatically replayed: the original operation may have succeeded.
Reconcile remote state before retrying. Streaming callbacks are not replayed
because they may have observed a prefix; resume from an application-defined
checkpoint. Reads and traversal are not snapshots of changing filesystems.

## Recursive removal and races

[`remove`](crate::VfsiExt::remove) deletes a single file, symlink or empty
directory. Use [`remove_file`](crate::VfsiExt::remove_file) to reject
directories or [`remove_dir`](crate::VfsiExt::remove_dir) to require one.

[`remove_tree`](crate::VfsiExt::remove_tree) and
[`empty_tree`](crate::VfsiExt::empty_tree) both remove all descendants.
`remove_tree` also deletes the root directory. `empty_tree` keeps it.
Both reject a symlink at the root and remove child symlinks without
following their targets.

[`remove_paths`](crate::VfsiExt::remove_paths) removes files, symlinks and
empty directories. Pass a [`RemoveMode`](crate::directory::RemoveMode) directly to
[`remove_with_options`](crate::VfsiExt::remove_with_options) for one path,
or to [`remove_paths_with_options`](crate::VfsiExt::remove_paths_with_options)
for the first error in input order or [`vremove`](crate::Vfsi::vremove) for each outcome.

| Mode | What gets removed |
| --- | --- |
| `Entry` | A file, symlink or empty directory |
| `File` | A non-directory entry, including a symlink |
| `Directory` | An empty directory |
| `Tree` | A directory and all descendants, as in [`remove_trees`](crate::VfsiExt::remove_trees) |
| `EntryOrTree` | A file, symlink or directory with all its descendants |
| `Contents` | Everything inside a directory, keeping the directory itself |

Use [`empty_trees`](crate::VfsiExt::empty_trees) to keep every directory root.
POSIX enforces `File` and `Directory` at deletion. NFS checks the type before
REMOVE, so a concurrent rename can replace the checked name.

A failure can leave some entries removed and others in place. On NFS,
[`RemoveOptions`](crate::directory::RemoveOptions) controls the batch size,
transient retries and whether to continue within a root after an entry fails.
This example limits each batch to 32 entries while clearing a scratch directory.

```rust,no_run
use std::num::NonZeroUsize;
use vnfs::directory::RemoveOptions;
use vnfs::VfsiExt;
# fn example(fs: &vnfs::nfs::Nfs) -> vnfs::Result<()> {
let options = RemoveOptions::new().with_batch_size(NonZeroUsize::new(32));
fs.empty_tree_with_options("/scratch", options)?;
# Ok(())
# }
```

Each path call resolves the name again. Use trusted ancestors because a
concurrent rename can redirect a removal even after a type check. The NFS
client retains the resolved directory handle for the duration of the call.

If a directory might move between calls, use
[`vopen_dirs`](crate::Vfsi::vopen_dirs). Check each open result before passing
the handles to [`vempty_trees`](crate::Vfsi::vempty_trees).
Check the returned outcome for each directory, even when the call succeeds.
These operations require a backend that supports retained directory handles.
