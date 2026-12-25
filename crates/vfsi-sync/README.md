# vfsi-sync

Use `vfsi-sync` to give a filesystem backend a synchronous Rust API.
Wrap the backend in `FsClient` to manage open handles, list directories,
and read or write multiple files in one call. You can supply your own
backend or use an existing one.

[API documentation](https://docs.rs/vfsi-sync/) · [Source](https://github.com/vmingchen/vnfs/tree/main/crates/vfsi-sync)

See the full client API for
[batch operations (VfsiExt)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.VfsiExt.html),
[low-level operations (Vfsi)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.Vfsi.html)
and [single-file helpers (ScalarExt)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.ScalarExt.html).

## Create a directory tree

Use `fs.tree_builder(root)` to queue directories, byte slices, readers
and copies. Call `build()` once to create missing parents and batch
independent entries. For a new tree under an existing parent, select
`TreeBuildMode::Fresh`. It writes directly and can leave partial output.
Destinations and hard-link primaries are relative to the tree root.
Copy sources use the client's namespace. Use `add_copy(destination, source)`
to copy a regular file without consuming it. Use `MergeReplace` to replace
existing regular files or `MergeSkip` to leave them intact.

Use `TreeEntry::with_attrs` to set final file and directory metadata and
`TreeOptions::with_root_attrs` for the root. Directories are finalized after
their children. Use `add_symlink` for literal link text and `add_hard_link`
for another name for a regular file in the same plan. `MergeSkip` rejects
hard links because it may skip their primary file.

### Destination policy

Pass the same options to `build_tree_with`, `build_tree_each_with`, or
`tree_builder(root).with_options(...)`. Choose a mode according to what readers should see.

| Mode | Root | When files become visible |
| --- | --- | --- |
| `Fresh` | Must be absent under an existing parent | Write directly without staging |
| `Atomic` | Must be absent, even an empty directory conflicts | One no-replace directory rename publishes everything |
| `MergeStrict` (default) | Reuse or create | Publish completed files individually, preserving existing names |
| `MergeReplace` | Reuse or create | Atomically replace regular files, including copies |
| `MergeOverwrite` | Reuse or create | Update regular files in place, preserving hard links |
| `MergeSkip` | Reuse or create | Skip existing regular files and publish only missing files |
| `Replace` | Replace all contents | Exchange-capable backends publish the whole tree atomically. Other backends clear the root and write directly. |

`MergeStrict` and `MergeSkip` publish completed writes and copies with
no-replace rename or, on standard NFS, a hard link. The export must allow
hard links. Cleanup of the temporary name is best effort. `Atomic` roots
still need no-replace rename. SMB lacks both
publication mechanisms. Use `MergeReplace` when replacement is acceptable.

`Atomic` builds a temporary sibling directory. The builder publishes it only
on successful `build()`. A failed entry cancels publication. Dropping the
builder attempts cleanup. Newly created ancestors can remain.

`MergeOverwrite` truncates existing regular files in place. Other hard links
and open handles see the writes. A failure can leave partial data. New links
require absent names. Keep sources and outputs independent, including aliases.

The other merge modes stage writes and copies in temporary sibling files.
`MergeReplace` can publish a new file or link over an existing regular file.
It rejects existing symbolic links, special files and directories at that name.
Replacement changes file identity and may change permissions.
Other hard links continue to reference the old file.

With the private [NFS RENAME2 extension](https://github.com/vmingchen/vnfs/blob/main/docs/NFS_EXTENSIONS.md),
`Replace` checks the existing root's identity when exchanging directories.
A competing replacement causes publication to fail.

On Linux, `vfsi-posix` and `vfsi-uring` advertise `RENAME_EXCHANGE`. Their
`Replace` builds a sibling directory and swaps it with an existing root in
one operation. A missing root uses no-replace rename. The old root remains
visible until successful publication. An empty manifest publishes an empty
directory. The new directory has a
new identity and does not inherit the old directory's permissions or ACLs.

If exchange fails, the operation returns the error without clearing the
destination. Cleanup of the displaced tree is best effort. After an uncertain
exchange, inspect both names before retrying. On backends without exchange,
including Windows and standard NFS, `Replace` clears the directory on the first
`add_stream` or `add_writer` call, or at `build()` if all entries are deferred.
A failure can leave partial files.

```rust
use vfsi_sync::{TreeBuildMode, TreeEntry, TreeOptions, VfsiExt, VResult};

fn export(fs: &impl VfsiExt) -> VResult<()> {
    let options = TreeOptions::new().with_mode(TreeBuildMode::Atomic);
    fs.build_tree_with("export", [TreeEntry::file("data", b"hello")], options)
}
```

### Streaming creation

Use `add_reader` to defer reads until `build()`. Use `add_stream` to
consume a reader before it expires or `add_writer` to generate bytes
directly. These two methods run immediately and close the file for you.

```rust
use vfsi_sync::{VfsiExt, VResult};
use vfsi_sync::TreeBuildMode;

fn unpack(fs: &impl VfsiExt, input: impl std::io::Read) -> VResult<()> {
    fs.tree_builder("release")
        .with_mode(TreeBuildMode::Atomic)
        .add_file("version", b"1")
        .add_stream("docs/data.bin", input)
        .add_writer("index", |file| writeln!(file, "docs/data.bin"))
        .build()
}
```

The first immediate entry starts destination I/O. Deferred files and
copies run at `build()`. Check `status()` to stop a loop early after an
error. Later producers are skipped and `build()` returns the latched error.
A failed or abandoned atomic build attempts to remove its staging tree.
Other modes can leave visible changes. Inspect the destination after a
lost publication reply. Success does not guarantee crash durability.

### Batch creation

Pass an array, vector or iterator **by value** to `build_tree`. A manifest owns its entries,
so a reader may borrow a stream or own it. The planner collects the entries
before running any writes. It borrows byte slices and streams one reader at a
time through a reusable 64 KiB buffer. Use `add_stream` to supply
one entry at a time when an archive only allows one live reader.

Destinations are relative to the tree root. Copy sources are
regular files in the same client's namespace. Keep them stable and separate
from outputs. The byte limit reserves known file sizes, including copies,
before readers share the remainder. The backend determines copy offload.
Choose `MergeReplace` for atomic replacement or `MergeOverwrite` for in-place copies.
On Windows, use distinct names even after case folding. The planner rejects
duplicate destinations and file/parent conflicts before clearing a tree.

After a failed build, create a new plan. Replacement files request private permissions
(`0o600` where supported). Existing permissions and ACLs are not copied.

For batch retries, use `build_tree_each` to identify definitively failed entries.
Supply fresh readers for those entries. Replaying completed files under
`MergeStrict` returns `AlreadyExists`. For an aborted `Atomic` build, retry the
whole manifest after confirming the root is absent. A lost rename reply
requires checking the destination first. Cleanup is best effort and can leave
temporary names. Atomic visibility does not guarantee crash durability.
Backends without the required atomic rename support may return `Unsupported`.

Choose a private, stable destination. Use relative entry names such as
`docs/data.bin` with no trailing slash, dot components, or drive prefix.
By default, existing files are never replaced. Directory checks cannot prevent concurrent
link swaps. Validate untrusted archive names separately and enforce confinement
at the backend.

## Wrap a local backend

```toml
[dependencies]
vfsi-sync = "0.8.7"
vfsi-posix = "0.8.7"
```

```rust,no_run
use vfsi_sync::{FsClient, VfsiExt};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let backend = vfsi_posix::backend(".")?;
    let fs = FsClient::new(backend);
    for listing in fs.vlist(&["/src", "/tests"])? {
        println!("{} has {} entries", listing.path.display(), listing.entries.len());
    }
    Ok(())
}
```

Run this from a project containing `src` and `tests`. The backend holds
the project directory as `/`, so one call lists both directories in input
order. For ordinary process paths, use the standalone functions in [vfsi-posix](https://docs.rs/vfsi-posix/).

## Implementing a backend

Start with `backend::HandleBackend` for handle operations and
`backend::VectorBackend` for batched requests. The `backend::helpers` module
provides shared implementations. Enable `test-support` to reuse the backend
test utilities.
