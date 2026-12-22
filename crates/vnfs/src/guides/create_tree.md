
## Creating a tree

Use `create_tree` when you can describe all entries up front. The client
plans the directories, creates missing parents and batches file writes.
Use `tree_writer` when the next entry depends on finishing the current
one, as when unpacking an archive.

### Choose when readers see changes

| `TreeCreateMode` | What happens at the destination |
| --- | --- |
| `Merge` (default) | Reuse directories and publish completed files individually. Existing files cause conflicts. |
| `MergeOverwrite` | Also replace existing regular files for byte, reader and streamed writes. Copies and moves still need unused names. |
| `Atomic` | Stage the whole tree beside an absent root. A single no-replace rename publishes the tree. |
| `Replace` | On exchange-capable backends, stage and swap the whole tree. Otherwise clear the root immediately and write directly. |

**Direct NFS** lacks atomic no-replace rename. Publishing a new file in
either merge mode or publishing an atomic tree can fail with `Unsupported`,
even after the data was written. Use `vnfs::helpers::TreeBuilder` to create
a fresh tree from in-memory files with an existing parent. On direct NFS,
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
    fs.create_tree("site", entries)
}
```

Use `create_tree_each` for one result per input in order. Check the outer
result for setup errors. Independent entries can succeed after another
fails. Pass `TreeOptions` to `create_tree_with` or `create_tree_each_with`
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
