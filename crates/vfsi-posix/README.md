# vfsi-posix

Use `vfsi-posix` to read, write, and list local files in batches on Unix.
Call the functions directly with the same paths you would pass to `std::fs`.

[API documentation](https://docs.rs/vfsi-posix/) · [Source](https://github.com/vmingchen/vnfs/tree/main/crates/vfsi-posix)

See the full client API for
[batch operations (VfsiExt)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.VfsiExt.html),
[low-level operations (Vfsi)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.Vfsi.html)
and [single-file helpers (ScalarExt)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.ScalarExt.html).

## Read two files from the current directory

```sh
cargo add vfsi-posix@0.8.6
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

Plan a new tree under an existing directory and execute it in one call.

```rust,no_run
use vfsi_posix::api::TreeCreateMode;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    vfsi_posix::tree_builder("report")
        .with_mode(TreeCreateMode::Fresh)
        .add_file("docs/title", b"Summary")
        .add_directory("images")
        .build()?;
    Ok(())
}
```

The builder creates `report/docs` automatically. Use `add_reader` for streams,
`add_copy(destination, source)` to retain a source and `add_rename(destination, source)`
to move it. Only destinations are relative to the tree. A relative source
uses the process working directory. Moves require no-replace rename support.
Use `build_tree` for a complete manifest or the
[streaming writer](https://docs.rs/vfsi-posix/latest/vfsi_posix/#write-a-directory-tree)
when each entry must be consumed immediately.

### Choose a Linux destination policy

| `TreeCreateMode` | Effect |
| --- | --- |
| `Fresh` | Exclusively create the root under an existing parent. Partial output can be visible. |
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

To query file sizes by path, call `vattrs` directly.

```rust,no_run
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let paths = ["Cargo.toml", "README.md"];
    for (path, attrs) in paths.iter().zip(vfsi_posix::vattrs(&paths)?) {
        if let Some(bytes) = attrs.len() {
            println!("{path}: {bytes} bytes");
        }
    }
    Ok(())
}
```

For generic code, custom limits or open handles, use `local()`. Keep the
same client for the lifetime of its handles. To query the original files
even after a rename, pass their open handles to `VfsiExt::vattrs`.

Writes are buffered. Use `VfsiExt::vfsync` on open files for durability.
Directory traversal uses held descriptors. On Linux, descriptor paths
require procfs and strict symlink checks use `openat2` (Linux 5.6+).

For concurrent file I/O on Linux, see [vfsi-uring](https://docs.rs/vfsi-uring/).
