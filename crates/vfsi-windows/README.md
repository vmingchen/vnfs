# vfsi-windows

Read, write and manage batches of files with native Windows calls. Use a free function for one batch or keep a client for open files, directory handles and a working directory. No async runtime or WSL is required.

See the full client API for
[batch operations (VfsiExt)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.VfsiExt.html),
[low-level operations (Vfsi)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.Vfsi.html)
and [single-file helpers (ScalarExt)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.ScalarExt.html).

## Add the dependency

Use Rust 1.88 or newer on Windows. This crate is unpublished. Keep the repository checkout intact and add this one entry to your application's `Cargo.toml`, adjusting the checkout path as needed.

```toml
[dependencies]
vfsi-windows = { path = "C:/dev/vnfs/crates/vfsi-windows" }
```

## Read two files in one batch

Save this as `src/main.rs` and run `cargo run` from your application directory. One call reads the manifest and the source file in input order.

```rust
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let paths = ["Cargo.toml", "src/main.rs"];
    let files = vfsi_windows::vread(&paths)?;
    for (path, bytes) in paths.iter().zip(files) {
        println!("{path} contains {} bytes", bytes.len());
    }
    Ok(())
}
```

Standalone calls need no trait import. Use `local()` to keep handles across calls.

## Choose a root and handle partial failure

Relative paths initially use the process working directory. Use `rooted_client` to keep lookups anchored to an existing directory even if it is renamed. Within that client, `/file` starts at the chosen root and `file` starts at the client's current directory. Parent components stop at the root. Drive prefixes, UNC prefixes and alternate data streams are rejected inside it.

```rust
use vfsi_windows::{VfsiExt, rooted_client};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = rooted_client(".")?;
    let paths = ["/Cargo.toml", "/optional.txt"];
    let outcomes = client.vread_each(&paths)?;
    for (path, outcome) in paths.iter().zip(outcomes) {
        match outcome {
            Ok(bytes) => println!("{path} has {} bytes", bytes.len()),
            Err(error) => eprintln!("{path} failed with {}", error.cause()),
        }
    }
    Ok(())
}
```

In a fresh project the manifest succeeds and `optional.txt` reports a missing file. That error is expected.

`vread` reports a batch error with an optional input index. With `vread_each`, the outer `?` handles batch failure and each inner result belongs to one input. Use `vstream` for data that may exceed the whole-file read budget.

## Build a directory tree

Use `vfsi_windows::tree_builder("report")` to collect files, copies and empty directories.
Adding `docs/title` creates `report/docs` automatically. Call `build()` once
to run the plan. For a complete manifest, use `build_tree`.

Choose names that remain distinct after case folding.

| Build mode on Windows | What happens |
| --- | --- |
| `MergeStrict` (default) | Reuse directories and report existing files as conflicts. |
| `Atomic` | Make a new tree visible only when `build()` succeeds. |
| `Replace` | Clear the root when I/O starts. Failure can leave partial output. |

See the [tree guide](https://github.com/vmingchen/vnfs/blob/main/crates/vnfs/src/guides/create_tree.md) for more build modes and examples
of streaming data with `add_stream` and `add_writer`.

## Write and flush

`client.vwrite(&[("report.txt", "ready")])?` creates or overwrites a file. A batch can succeed partially. For positioned I/O, open handles with `vopen_ops` and keep using the same client. Check the byte counts from `vwrite_ops` and `vread_ops`. A successful buffered write does not guarantee durability. Use `vfsync` with `api::SyncMode::All` before `vclose` when you need an explicit flush.

For a complete example, run `cargo run -p vfsi-windows --example windows_batch` in the checkout. It prints `hello world` after checking both files.

Run `cargo run -p vfsi-windows --example windows_tree` to build and verify a tree with borrowed bytes, a generated stream and a copied template.

## Behavior

| Operation | Windows behavior |
| --- | --- |
| File I/O | Ordered batches, positioned and cursor I/O, direct reads into caller buffers, bounded whole-file reads, streaming, seek, append, truncate and sync. A stream keeps the original file open across callbacks. |
| Results | Functions ending in `_each` preserve per-input failures and successful siblings. Rejected offsets are checked before creating or truncating files. Ordinary writes do not imply durability or atomic replacement. |
| Metadata | File type, projected mode, size, allocated 512-byte blocks, timestamps, link count, volume and file identity, and filesystem capacity. The returned mask identifies available fields. |
| Directories | Handle-based pages, visitor callbacks, recursive listing, traversal pruning and strict no-follow lookup. Independent cursors retain their directory and enumeration state. Enumeration follows filesystem order and is not a snapshot. |
| Mutation | Directory creation, hard links, symbolic links, rename with replacement or no replacement, extent and tree copy, application data blocks, single-entry removal, tree removal and clearing retained directories. |

## Platform differences

Windows ACLs govern access. Mode updates project write bits onto the
read-only attribute. Creation modes do not install ACLs. POSIX ownership,
full Unix permission bits and atomic rename exchange are unsupported.
Open handles and sharing rules can delay deletion or prevent replacement.
Hard links require a supporting filesystem and a shared volume.

Symbolic link creation requires sufficient Windows privileges. For a
missing target, use a trailing separator to request a directory link.
Rooted links are created through the parent handle. A virtual absolute
target is stored as a relative substitute with the original display name.
Rooted traversal resolves relative symbolic links inside the namespace,
with a limit of 40 expansions. It rejects host-absolute reparse targets,
junctions and unknown tags. Strict traversal and recursive removal never
descend through reparse points. Some rooted mutations require ordinary
parent directories. Use a UTF-8 representable link target with the byte
readlink API.

Removal is synchronous even when a larger parallelism limit is supplied.
The backend does not promise a snapshot across concurrent namespace
changes. The raw `WindowsIo` convenience methods operate directly on
process paths and do not use a rooted client.

## Run the examples

From the checkout root in PowerShell, run the following commands. The batch example creates temporary files, writes and flushes them, reads them back and cleans up.

```powershell
cargo run --locked -p vfsi-windows --example windows_batch
cargo doc --locked -p vfsi-windows --open
cargo test --locked -p vfsi-windows --all-features
```

The full filesystem tests require permission to create hard links, symbolic links and junctions.
