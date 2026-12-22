# vfsi-posix

Use `vfsi-posix` to read, write, and list local files in batches on Unix.
Call the functions directly with the same paths you would pass to `std::fs`.

[API documentation](https://docs.rs/vfsi-posix/) · [Source](https://github.com/vmingchen/vnfs/tree/main/crates/vfsi-posix)

## Read two files from the current directory

```sh
cargo add vfsi-posix@0.8.4
```

```rust,no_run
use vfsi_posix as fs;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let paths = ["Cargo.toml", "README.md"];
    let contents = fs::vread(&paths)?;
    for (path, bytes) in paths.iter().zip(contents) {
        println!("{path}: {} bytes", bytes.len());
    }
    Ok(())
}
```

Run the example in a directory containing both files.
Results follow input order. Use `fs::vread_each` to keep successful reads
when another file is missing.

## Write a directory tree

Tree creation was added after 0.8.4. To try it from a checkout, use
`cargo add --path /path/to/vnfs/crates/vfsi-posix`.

Use `create_tree` for a known batch or `tree_writer` when entries arrive
one at a time. The writer borrows the client, so bind `local()` to a
variable before calling `tree_writer`.

The following Linux example creates a new `report` directory. If the name
already exists, publication fails without replacing it. Run it from a
trusted, writable directory on a filesystem with no-replace rename.

```rust,no_run
use std::io::{self, Write};
use vfsi_posix::api::{TreeCreateMode, TreeEntry, TreeOptions};
use vfsi_posix::VfsiExt;

fn main() -> io::Result<()> {
    let fs = vfsi_posix::local();
    let options = TreeOptions::new()
        .with_mode(TreeCreateMode::Atomic)
        .with_max_bytes(64 * 1024 * 1024);
    let mut tree = fs.tree_writer("report", options)?;
    tree.mkdir("images")?;
    tree.write("docs/title", b"Summary")?;
    tree.add(TreeEntry::reader("notes", &b"Draft"[..]))?;

    let mut file = tree.create_file("rows.csv")?;
    writeln!(file, "id,value")?;
    writeln!(file, "1,42")?;
    file.finish()?;
    tree.finish()
}
```

Entry names are relative to `report`. Missing parents such as `docs` are
created automatically. Use `write` for a complete byte slice, `add` to read
a stream through EOF, and `create_file` to write chunks as you generate
them. The byte limit applies across all files.

For existing files, pass `TreeEntry::copy(destination, source)` or
`TreeEntry::rename(destination, source)` to `add`. Only the destination
is relative to the tree root. A relative source uses the process working
directory. Keep sources separate from outputs.

Finish each open file to check close errors before starting the next entry.
Finish the writer to publish the staged tree. Dropping it attempts cleanup.
Neither call guarantees crash durability. If publication has an unknown
outcome, inspect the destination before retrying.

### Choose a Linux destination policy

| `TreeCreateMode` | Effect |
| --- | --- |
| `Merge` (default) | Reuse directories and publish each finished file separately. Existing names are preserved. |
| `MergeOverwrite` | Also replace regular files for byte, reader and streamed writes. Copies and moves still need unused names. |
| `Atomic` | Publish the entire tree at a new name with `RENAME_NOREPLACE`. |
| `Replace` | Exchange a staged sibling with the existing directory using `RENAME_EXCHANGE`, or publish a new root if absent. |

Keep the parent stable and allow space for both trees during staging.
`Atomic` and staged `Replace` reject `TreeEntry::rename` because it consumes
the source. A rejected exchange leaves the original directory intact.
Cleanup of a displaced tree is best effort.

**Other Unix systems.** This backend lacks no-replace rename outside Linux.
Publishing a new file in either merge mode or a whole tree in `Atomic`
mode can return `Unsupported`. Opening a `Replace` writer clears the root
immediately and writes directly. A failure can leave a partial tree.

## Paths and handles

Relative paths start at the process working directory at lookup time.
Absolute paths start at the system root. Symlinks and `..` follow operating
system rules. Changing the working directory affects other threads too.
Use absolute paths if the working directory can change during a batch.

Use `local()` for generic code, custom limits or operations on open files.
Keep the same client for the lifetime of its handles. For example, open two
files and request their metadata even if another process renames them.

```rust,no_run
use vfsi_posix::{VfsiExt, api::Target};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let fs = vfsi_posix::local();
    let files = fs.vopen(&["Cargo.toml", "README.md"])?;
    let targets = files.iter().map(Target::file).collect::<Vec<_>>();
    for attrs in fs.vattrs(&targets)? {
        if let Some(bytes) = attrs.len() {
            println!("{bytes} bytes");
        }
    }
    fs.vclose(files)?;
    Ok(())
}
```

Writes are buffered. Use `VfsiExt::vfsync` on open files for durability.
Directory traversal uses held descriptors. On Linux, descriptor paths
require procfs and strict symlink checks use `openat2` (Linux 5.6+).

For concurrent file I/O on Linux, see [vfsi-uring](https://docs.rs/vfsi-uring/).
