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
cargo add vfsi-posix@0.8.10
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

## Build a directory tree

Give `TreeBuilder` the paths you want under `report`. It creates `docs`
for you and batches independent work. The standalone function uses the
current directory for relative paths.

```rust,no_run
use vfsi_posix::api::TreeBuildMode;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    vfsi_posix::tree_builder("report")
        .with_mode(TreeBuildMode::Fresh)
        .add_file("docs/title", b"Summary")
        .add_directory("images")
        .build()?;
    Ok(())
}
```

Use `add_reader` to read data at build time
and `add_copy(destination, source)` to copy a regular file. Destinations and
hard-link primaries are relative to the tree root. Relative copy sources use
the process working directory with the standalone API.
Use `build_tree` for a complete manifest.

For short-lived inputs, `add_stream` consumes a reader immediately and
`add_writer` runs a callback immediately. Call `build()` to finish the
plan and check the result. See the [tree guide](https://github.com/vmingchen/vnfs/blob/main/crates/vnfs/src/guides/create_tree.md).

### Choose a build mode on Linux

| `TreeBuildMode` | Effect |
| --- | --- |
| `Fresh` | Exclusively create the root under an existing parent. Partial output can be visible. |
| `MergeStrict` (default) | Reuse directories and publish each finished file separately. An existing file causes an error. |
| `MergeReplace` | Reuse directories and atomically replace regular files, including copies. |
| `MergeOverwrite` | Update regular files in place, preserving hard links. Failures can leave partial contents. |
| `MergeSkip` | Reuse directories and skip existing regular files successfully. |
| `Atomic` | Publish the entire tree at a new name with `RENAME_NOREPLACE`. |
| `Replace` | Exchange a staged sibling with the existing directory using `RENAME_EXCHANGE`, or publish a new root if absent. |

Keep the parent stable and allow space for both trees during staging.
A rejected exchange leaves the original directory intact.
Cleanup of a displaced tree is best effort.

**Other Unix systems.** This backend lacks no-replace rename outside Linux.
`MergeStrict` and `MergeSkip` publish writes and copies using hard links.
Publishing an `Atomic` root can return `Unsupported`.
Starting I/O in `Replace` mode clears the root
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
same client for the lifetime of its handles. Use `Target::opened(&file)`
to include an open file in a metadata query.

On Linux, `fs.vobject_handles(&paths)` captures references that survive
renames. Pass them to `fs.vattrs(&handles)` or reopen regular files with
`fs.vopen_handles(&handles)`. Each capture pins a descriptor until its
last clone is dropped.

Linux filesystem servers that already own directory descriptors can use
[`linux::ObjectHandles`](https://docs.rs/vfsi-posix/latest/vfsi_posix/linux/struct.ObjectHandles.html)
to retain and reopen objects. Each store has its own handle namespace.
`linux::open_component` pins the final symlink itself. For applications,
`VfsiExt::vobject_handles` follows symlinks.

Writes are buffered. Use `VfsiExt::vfsync` on open files for durability.
Directory traversal uses held descriptors. On Linux, descriptor paths
require procfs and strict symlink checks use `openat2` (Linux 5.6+).

For concurrent file I/O on Linux, see [vfsi-uring](https://docs.rs/vfsi-uring/).
