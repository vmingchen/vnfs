# vfsi-posix

Use `vfsi-posix` to read, write, and list local files in batches on Unix.
Call the functions directly with the same paths you would pass to `std::fs`.

[API documentation](https://docs.rs/vfsi-posix/) · [Source](https://github.com/vmingchen/vnfs/tree/main/crates/vfsi-posix)

## Read two files from the current directory

These examples use the development API. From your project directory,
point Cargo at the crate in your checkout.

```sh
cargo add --path /path/to/vnfs/crates/vfsi-posix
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
