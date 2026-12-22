# vfsi-uring

`vfsi-uring` batches independent reads, writes, and file syncs with Linux
`io_uring`. You make one synchronous call and get results in input order,
even when the kernel completes requests out of order. No async runtime is
required.

[API documentation](https://docs.rs/vfsi-uring/) · [Source](https://github.com/vmingchen/vnfs/tree/main/crates/vfsi-uring)

## Replace a directory on Linux

Use `TreeOptions::new().with_mode(TreeCreateMode::Replace)` with
`create_tree_with` or `tree_writer`. The client builds a sibling directory and
publishes it at batch completion or writer `finish()`. An existing directory
uses Linux `renameat2(RENAME_EXCHANGE)`. A missing destination uses
`RENAME_NOREPLACE`. A rejected exchange leaves the existing directory intact.
Cleanup of the old tree is best effort after a successful swap.

Use a stable, trusted parent directory and plan for both trees to exist
simultaneously. The new root has a new identity. Consuming rename entries
are rejected during whole-tree staging.

## Read two local files

```sh
cargo add vfsi-uring@0.8.4
```

```rust,no_run
use vfsi_uring::VfsiExt;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let fs = vfsi_uring::new()?;
    let files = fs.vread(&["Cargo.toml", "README.md"])?;
    println!("{} files", files.len());
    Ok(())
}
```

Reuse the ring across calls. Relative paths use the process working directory
at lookup time, even if it changed after ring creation. Absolute paths start
at the system root. Avoid changing the working directory during a batch.

Use `Options::build()` to customize the ring or `build_with_telemetry()` to
measure submissions and completions.

```rust,no_run
use std::num::NonZeroU32;
use vfsi_uring::{Options, VfsiExt};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let depth = NonZeroU32::new(32).unwrap();
    let (fs, counters) = Options::default().with_queue_depth(depth).build_with_telemetry()?;
    fs.vread(&["Cargo.toml", "README.md"])?;
    println!("{} submissions", counters.snapshot().submissions);
    Ok(())
}
```

## When to use it

The ring helps when several independent file operations can run together.
Opening files, renaming entries, appending data, and writing overlapping
ranges still use ordinary system calls. By default, each submission wave
is limited to 256 requests and 2 MiB of transfer data. Tune these limits
with `Options::with_queue_depth` and `Options::with_max_batch_bytes`.

The backend shares [vfsi-posix](https://docs.rs/vfsi-posix/) path handling
and requires Linux 5.6 or newer, a mounted `/proc`, and permission to create
an `io_uring` instance. If a container or system policy blocks ring setup,
`new()` and `build()` return an error. Choose `vfsi-posix` for those environments.
