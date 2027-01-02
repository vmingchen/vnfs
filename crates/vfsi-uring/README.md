# vfsi-uring

`vfsi-uring` batches independent reads, writes, and file syncs with Linux
`io_uring`. You make one synchronous call and get results in input order,
even when the kernel completes requests out of order. No async runtime is
required.

[API documentation](https://docs.rs/vfsi-uring/) · [Source](https://github.com/vmingchen/vnfs/tree/main/crates/vfsi-uring)

See the full client API for
[batch operations (VfsiExt)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.VfsiExt.html),
[low-level operations (Vfsi)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.Vfsi.html)
and [single-file helpers (ScalarExt)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.ScalarExt.html).

## Read two local files

```sh
cargo add vfsi-uring@0.8.10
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

## Build a directory tree

Give `TreeBuilder` the paths you want under `report`. It creates `docs`
for you and batches independent work. Reuse the same ring across builds.
Here the finished tree becomes visible in a single rename.

```rust,no_run
use vfsi_uring::{api::TreeBuildMode, VfsiExt};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let fs = vfsi_uring::new()?;
    fs.tree_builder("report")
        .with_mode(TreeBuildMode::Atomic)
        .add_file("docs/title", b"Summary")
        .add_stream("notes", &b"Draft"[..])
        .add_writer("rows.csv", |file| {
            writeln!(file, "id,value")?;
            writeln!(file, "1,42")
        })
        .build()?;
    Ok(())
}
```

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

## Keep references across renames

Use `fs.vobject_handles(&paths)` to capture files or directories. Pass the
handles to `fs.vattrs(&handles)` or reopen files with `fs.vopen_handles(&handles)`.
Each capture pins a descriptor. Keep the same client and drop unused handles.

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
