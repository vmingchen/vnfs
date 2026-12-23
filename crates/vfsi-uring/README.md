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
cargo add vfsi-uring@0.8.6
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

## Write a directory tree

Use `fs.tree_builder(root)` to queue directories, byte slices, readers,
copies and moves. Call `build()` once to create missing parents and batch
independent entries. For a new tree under an existing parent, select
`TreeCreateMode::Fresh`. It writes directly and can leave partial output.
Only destinations are relative to the root. Both `add_copy(destination, source)`
and `add_rename(destination, source)` require an unused name. Moves also
require no-replace rename support.

Reuse the client from `new()?`. Use `build_tree` when the entries are known
up front so the client can batch independent writes. A single open
`TreeFile` accepts sequential chunks. Opening files and publishing names
still use ordinary system calls.

The following Linux example creates a new `report` directory. If the name
already exists, publication fails without replacing it. Run it from a
trusted, writable directory on a filesystem with no-replace rename.

```rust,no_run
use std::io::{self, Write};
use vfsi_uring::api::{TreeCreateMode, TreeEntry, TreeOptions};
use vfsi_uring::VfsiExt;

fn main() -> io::Result<()> {
    let fs = vfsi_uring::new()?;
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
| `Fresh` | Exclusively create the root under an existing parent. Partial output can be visible. |
| `Merge` (default) | Reuse directories and publish each finished file separately. Existing names are preserved. |
| `MergeOverwrite` | Also replace regular files for byte, reader and streamed writes. Copies and moves still need unused names. |
| `Atomic` | Publish the entire tree at a new name with `RENAME_NOREPLACE`. |
| `Replace` | Exchange a staged sibling with the existing directory using `RENAME_EXCHANGE`, or publish a new root if absent. |

Keep the parent stable and allow space for both trees during staging.
`Atomic` and staged `Replace` reject `TreeEntry::rename` because it consumes
the source. A rejected exchange leaves the original directory intact.
Cleanup of a displaced tree is best effort.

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
