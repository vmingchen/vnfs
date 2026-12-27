
## Build a directory tree

Use `fs.tree_builder(root)` to assemble a plan and `build()` to execute it.
The builder infers missing directories and batches independent work. If
you already have a manifest, pass it directly to `fs.build_tree`. Use
`add_stream` for a short-lived archive entry or `add_writer` for a producer.

```rust
use vnfs::directory::TreeBuildMode;
use vnfs::prelude::*;

fn report(fs: &impl Vfsi, rows: impl std::io::Read) -> VResult<()> {
    fs.tree_builder("report")
        .with_mode(TreeBuildMode::Fresh)
        .add_directory("images")
        .add_file("docs/title", b"Summary")
        .add_reader("rows.csv", rows)
        .build()
}
```

The builder creates `report/docs` automatically and leaves `report/images` empty.
Here all I/O waits until `build()`. Pass a borrowed slice or move a byte
vector into the plan. Keep deferred readers available until execution.
The builder consumes them in bounded chunks.

To include existing regular files, put the destination first. The source
stays in place and can supply multiple entries.

```rust
use vnfs::prelude::*;

fn publish(fs: &impl Vfsi) -> VResult<()> {
    fs.tree_builder("report")
        .add_copy("assets/logo", "templates/logo")
        .add_copy("docs/logo", "templates/logo")
        .build()
}
```

To import an entire source directory, use `add_tree("assets", "templates")`.
This adds the contents of `templates` under `assets`, including empty directories
and symbolic links. Use an empty prefix to import directly at the build root.
Set the build mode and limits first. Discovery, batched readability checks and
link reads run immediately. File contents are copied during `build()`.
Keep inputs independent of outputs and stable until the build completes.

To share a plan across sources, use `add_trees_with`. The callback receives
each destination relative to the build root and the corresponding source
entry. Select `TreeImport::WithAttrs` to apply explicit metadata. Skipping
a directory still visits its children.

```rust
use vnfs::directory::{TreeImport, TreeImportOptions};
use vnfs::prelude::*;

fn package(fs: &impl Vfsi) -> VResult<()> {
    let roots = [("docs", "manual"), ("images", "art")];
    fs.tree_builder("release")
        .add_trees_with(&roots, TreeImportOptions::new(), |name, _| {
            Ok(if name.ends_with("draft.txt") {
                TreeImport::Skip
            } else {
                TreeImport::Copy
            })
        })
        .build()
}
```

By default each regular file is independent. To preserve hard links between
selected files across roots, use `TreeImportOptions::new().with_hard_links(true)`.
All linked names share the first selected file's attributes.

To reproduce a directory layout, declare links and final attributes in the
same plan. File attributes apply after writing. Directories are finalized
from the deepest level back to the root, so creating children does not
change the requested directory timestamps.

```rust
use vnfs::directory::{Permissions, SetAttrs, TreeEntry, TreeOptions};
use vnfs::prelude::*;

fn install(fs: &impl Vfsi) -> VResult<()> {
    let mode = |bits| SetAttrs::new().permissions(Permissions::from_mode(bits));
    fs.tree_builder("release")
        .with_options(TreeOptions::new().with_root_attrs(mode(0o750)))
        .add_entry(TreeEntry::copy("bin/tool", "build/tool").with_attrs(mode(0o755)))
        .add_hard_link("bin/alias", "bin/tool")
        .add_symlink("current", "bin/tool")
        .build()
}
```

Hard links refer to a declared regular file by its path from the tree root.
`MergeSkip` rejects hard links because a skipped primary could refer to
unrelated data. Symbolic links store the supplied text, even for dangling
targets or targets outside the tree. Treat link text as untrusted when
extracting archives. Link targets count toward the path budget.
Use `TreeOptions::with_portable_names(true)` to restrict Unix names for
cross-platform use. For regular files on different clients, use
[`copy_files_between`](https://docs.rs/vnfs/latest/vnfs/helpers/fn.copy_files_between.html) with existing destination parents.

Use `VfsiExt::vrename` separately to move existing files. With `MergeSkip`,
a successful build can include skipped copies, so deleting all sources after
a build can lose data. The builder checks for an existing regular file before
consuming a reader, invoking a writer or looking up a copy source in this mode.

`MergeReplace` publishes each file by rename. Other hard links and open
handles keep referring to the old file. A concurrent creator can lose its
file between the destination check and rename. Use a stable, trusted tree.

With `MergeOverwrite`, readers and other hard links see the same file
truncated and rewritten. This applies to copies, streams and byte slices.
Explicit attributes still apply. Missing files are created exclusively.
Link entries require absent names. Keep copy inputs independent of all
outputs, even through aliases. There is no rollback.

Use unique relative names without dot components. Configure `TreeOptions`
with `with_options` before adding entries. Limits count explicit entries
and relative names separately from content bytes. The first failed slot
is reported in declaration order. Independent entries may still succeed.

### Choose a build mode

| `TreeBuildMode` | What happens at the destination |
| --- | --- |
| `Fresh` | Exclusively create a new root under an existing parent. Files become visible as they are written. |
| `MergeStrict` (default) | Reuse directories and publish completed files individually. Existing files cause conflicts. |
| `MergeReplace` | Reuse directories and atomically replace regular files, including copies. |
| `MergeOverwrite` | Update regular files in place, preserving hard links. Failures can leave partial contents. |
| `MergeSkip` | Reuse directories and skip existing regular files successfully. |
| `Atomic` | Stage the whole tree beside an absent root. A single no-replace rename publishes the tree. |
| `Replace` | On exchange-capable backends, stage and swap the whole tree. Otherwise clear the root when I/O starts and write directly. |

When merging, the builder checks existing sibling directories together
without following final symlinks. A file or link in place of a directory
blocks its descendants. Independent subtrees can still succeed.
To preserve metadata, use `TreeEntry::with_attrs` on files and directories
and `TreeOptions::with_root_attrs` on the root. Directory metadata is applied
after children so creating them does not change the final timestamps.

**Standard NFS.** For a new tree under an existing parent, `Fresh` avoids
staging. For an existing tree, `MergeStrict` and `MergeSkip` write or copy
into a temporary sibling, then publish the complete file with NFS `LINK`.
The export must support hard links. If another writer creates a regular file
first, `MergeStrict` reports a conflict and `MergeSkip` preserves the winner.
Cleanup of temporary names is best effort. A lost publication reply requires
inspection before retrying.

Standard NFS lacks the no-replace rename required for `Atomic` roots.
Use `MergeReplace` when replacement is acceptable. By default, `Replace` clears
an existing root before the first entry. Failed writes can leave partial files.

**Experimental NFSv4.2.** With [RENAME2](https://github.com/vmingchen/vnfs/blob/main/docs/NFS_EXTENSIONS.md)
enabled on both peers, `Atomic` publishes an absent root exclusively.
`Replace` observes the root when staging starts and exchanges it only if it
still names the same directory. A missing root uses no-replace publication.
`MergeStrict` and `MergeSkip` use no-replace rename for completed files.
Route all namespace changes through one server. The guard cannot detect
changes inside the directory or protect against local writers.

### Batch known entries

This example works on Linux POSIX and NFS exports that support hard links.
Destinations are relative to the tree root. The second argument of
`TreeEntry::copy` names a regular file in the client's namespace.

```rust
use vnfs::directory::TreeEntry;
use vnfs::prelude::*;

fn write_site(fs: &impl Vfsi) -> VResult<()> {
    let entries = [
        TreeEntry::dir("images"),
        TreeEntry::file("index.html", b"Home"),
        TreeEntry::file("docs/index.html", b"Guide"),
    ];
    fs.build_tree("site", entries)
}
```

Use `build_tree_each` for one result per input in order. Check the outer
result for setup errors. Independent entries can succeed after another
fails. Pass `TreeOptions` to `build_tree_with` or `build_tree_each_with`
to select a mode and limit entries, depth, path bytes and total file bytes.

### Stream entries and file contents

Use `add_reader` to defer reads until `build()`. Use `add_stream` to
consume a reader before it expires or `add_writer` to generate bytes
directly. These two methods run immediately and close the file for you.

```rust
use vnfs::{VfsiExt, VResult};
use vnfs::directory::TreeBuildMode;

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

Use a trusted, stable root and relative names such as `docs/index.html`.
Validate archive paths separately. For direct NFS copies with canonical
paths, use a dedicated client to prevent symlink expansion during lookup
and recovery.

```no_run
# #[cfg(not(feature = "nfs"))]
# fn main() {}
# #[cfg(feature = "nfs")]
use vnfs::nfs::Nfs;
# #[cfg(feature = "nfs")]

fn main() -> vnfs::IoResult<()> {
    let _fs = Nfs::builder("files.example.org")
        .reject_symlink_traversal(true)
        .connect()?;
    Ok(())
}
```

This still permits reading the link itself. Keep other writers out of the
tree during a build. A different directory or hard link can replace an
entry without requiring symlink traversal.

For per-entry diagnostics, use `build_tree_each_with`. When root permissions
or times also fail after an unstaged entry error, the first failed entry
retains its original cause and includes the root error. After a transport
timeout, inspect any partial output before deciding what to retry.
