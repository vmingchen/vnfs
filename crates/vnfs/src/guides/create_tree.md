
## Creating a tree

Use `fs.tree_builder(root)` to assemble a plan and `build()` to execute it.
The builder infers missing directories and batches independent work. If
you already have a manifest, pass it directly to `fs.build_tree`. Use
`tree_writer` for a short-lived archive entry or a producer that needs
`std::io::Write`.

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
Dropping the plan before `build()` makes no destination changes. Pass a
borrowed slice or move a byte vector into the plan. Readers must remain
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
opening a `Replace` writer clears an existing root before the first entry.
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

This example publishes a new directory only after all entries succeed.
Use `add` for an existing reader and `create_file` for a producer that
writes chunks through `std::io::Write`.

```rust
use std::io::{self, Read, Write};
use vnfs::directory::{TreeCreateMode, TreeEntry, TreeOptions};
use vnfs::prelude::*;

fn export(fs: &impl Vfsi, data: impl Read) -> io::Result<()> {
    let options = TreeOptions::new()
        .with_mode(TreeCreateMode::Atomic)
        .with_max_bytes(64 * 1024 * 1024);
    let mut tree = fs.tree_writer("release", options)?;
    tree.mkdir("logs")?;
    tree.write("version", b"1")?;
    tree.add(TreeEntry::reader("data.bin", data))?;

    let mut file = tree.create_file("manifest")?;
    writeln!(file, "data.bin")?;
    file.finish()?;
    tree.finish()
}
```

`TreeFile::finish` checks close and any per-file publication.
`TreeWriter::finish` checks for unfinished files and publishes a staged
tree. Neither guarantees crash durability. Dropping the writer attempts
staging cleanup and leaves already published changes in place. If a rename
outcome is unknown, inspect the destination before retrying.

Use a trusted, stable root and relative names such as `docs/index.html`.
Validate archive paths separately. Concurrent symlink swaps can defeat
path checks.
