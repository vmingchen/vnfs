
## Creating a tree

Use `fs.tree_builder(root)` to assemble a plan and `build()` to execute it.
The builder infers missing directories and batches independent work. If
you already have a manifest, pass it directly to `fs.build_tree`. Use
`add_stream` for a short-lived archive entry or `add_writer` for a producer.

```rust
use vnfs::directory::TreeCreateMode;
use vnfs::prelude::*;

fn report(fs: &impl Vfsi, rows: impl std::io::Read) -> VResult<()> {
    fs.tree_builder("report")
        .with_mode(TreeCreateMode::Fresh)
        .add_directory("images")
        .add_file("docs/title", b"Summary")
        .add_reader("rows.csv", rows)
        .build()
}
```

This creates `report/docs` automatically and leaves `report/images` empty.
This example defers all I/O until `build()`. Pass a
borrowed slice or move a byte vector into the plan. Deferred readers must remain
available until execution and are consumed in bounded chunks.

To include existing regular files, put the destination first. This example
requires no-replace rename support and leaves the template intact.

```rust
use vnfs::prelude::*;

fn publish(fs: &impl Vfsi) -> VResult<()> {
    fs.tree_builder("report")
        .add_copy("assets/logo", "templates/logo")
        .add_rename("docs/final", "inbox/draft")
        .build()
}
```

Copies run before moves. A failed copy prevents a move of the same source.
Both operations require unused destinations even in MergeOverwrite mode.
Use unique relative names without dot components. Configure `TreeOptions`
with `with_options` before adding entries. Limits count explicit entries
and relative names separately from content bytes. The first failed slot
is reported in declaration order. Independent entries may still succeed.

### Choose when readers see changes

| `TreeCreateMode` | What happens at the destination |
| --- | --- |
| `Fresh` | Exclusively create a new root under an existing parent. Files become visible as they are written. |
| `Merge` (default) | Reuse directories and publish completed files individually. Existing files cause conflicts. |
| `MergeOverwrite` | Also replace existing regular files for byte, reader and streamed writes. Copies and moves still need unused names. |
| `Atomic` | Stage the whole tree beside an absent root. A single no-replace rename publishes the tree. |
| `Replace` | On exchange-capable backends, stage and swap the whole tree. Otherwise clear the root immediately and write directly. |

**Direct NFS** lacks atomic no-replace rename. Publishing a new file in
either merge mode or publishing an atomic tree can fail with `Unsupported`,
even after the data was written. Use `Fresh` for new trees under an existing
parent. Consuming renames still require no-replace support. On direct NFS,
starting I/O in `Replace` mode clears an existing root before the first entry.
Failed writes can leave partial files.

### Batch known entries

This example uses a backend with no-replace rename, such as Linux POSIX.
Destinations are relative to the tree root. For `TreeEntry::copy` and
`TreeEntry::rename`, the second argument names a regular file in the
client's namespace. A successful rename consumes its source, so whole-tree
staging rejects it.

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
use vnfs::directory::TreeCreateMode;

fn unpack(fs: &impl VfsiExt, input: impl std::io::Read) -> VResult<()> {
    fs.tree_builder("release")
        .with_mode(TreeCreateMode::Atomic)
        .add_file("version", b"1")
        .add_stream("docs/data.bin", input)
        .add_writer("index", |file| writeln!(file, "docs/data.bin"))
        .build()
}
```

The first immediate entry starts destination I/O. Deferred files, copies
and moves run at `build()`. Check `status()` to stop a loop early after an
error. Later producers are skipped and `build()` returns the latched error.
A failed or abandoned atomic build attempts to remove its staging tree.
Other modes can leave visible changes. Inspect the destination after a
lost publication reply. Success does not guarantee crash durability.

Use a trusted, stable root and relative names such as `docs/index.html`.
Validate archive paths separately. Concurrent symlink swaps can defeat
path checks.
