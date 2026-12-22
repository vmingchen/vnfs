# vfsi-posix

Use `vfsi-posix` to read, write, and list local files in batches on Unix.
Call the functions directly with the same paths you would pass to `std::fs`.

[API documentation](https://docs.rs/vfsi-posix/) · [Source](https://github.com/vmingchen/vnfs/tree/main/crates/vfsi-posix)

## Replace a directory on Linux

Use `TreeOptions::new().with_mode(TreeCreateMode::Replace)` with
`create_tree_with` or `tree_writer`. The client builds a sibling directory and
publishes it at batch completion or writer `finish()`. An existing directory
uses Linux `renameat2(RENAME_EXCHANGE)`. A missing destination uses
`RENAME_NOREPLACE`. A rejected exchange leaves the existing directory intact.
Cleanup of the old tree is best effort after a successful swap.

Use a stable, trusted parent directory and plan for both trees to exist
simultaneously. The new root has a new identity. Consuming rename entries
are rejected during whole-tree staging. On non-Linux POSIX systems, `Replace` clears the destination and writes directly.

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
