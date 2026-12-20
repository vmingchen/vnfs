# vnfs

[![crates.io](https://img.shields.io/crates/v/vnfs.svg)](https://crates.io/crates/vnfs)
[![docs.rs](https://docs.rs/vnfs/badge.svg)](https://docs.rs/vnfs)
[![CI](https://github.com/vmingchen/vnfs/actions/workflows/ci.yml/badge.svg)](https://github.com/vmingchen/vnfs/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

`vnfs` is a vectorized Rust client for NFSv4.1 and NFSv4.2. It reduces
network round trips by packing multiple filesystem operations into a single
NFS COMPOUND RPC. This is especially useful for reading many small files
or listing directories with metadata.

Connect directly to the server from Rust without a kernel mount.

The vector API builds on the FAST'17 paper
[vNFS: Maximizing NFS Performance with Compounds and Vectorized I/O][fast].

## Try it

```toml
[dependencies]
vnfs = "0.0.52"
```

On Ubuntu 24.04 or newer, install the Linux native build prerequisites:

```console
sudo apt-get install build-essential cmake clang libclang-dev pkg-config liburcu-dev
```

Read two files from `/export/application` on an NFS server.

```rust,no_run
use vnfs::nfs::Nfs;
use vnfs::VfsiExt;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let fs = Nfs::builder("nfs.example.com")
        .root("/export/application")
        .connect()?;

    let paths = ["/config.toml", "/defaults.toml"];
    let files = fs.read_files(&paths)?;
    for (path, contents) in paths.iter().zip(files) {
        println!("{path}: {} bytes", contents.len());
    }
    Ok(())
}
```

`read_files` returns the contents in the same order as the paths. Passing
both paths together lets the client batch work across files. Larger batches
can span several RPCs to respect the server's limits.

## Choose your workflow

| Task | One path | Multiple paths |
| --- | --- | --- |
| Read bytes | `read` | `read_files` |
| Read UTF-8 text | `read_to_string` | `read_to_strings` |
| Write directly to files | `write` | `write_files` |
| Publish each file by atomic rename | `replace` | `replace_files` |
| Read file attributes (`stat(2)`) | `attrs` | `attrs_targets` |
| Inspect final symlinks without following them | `attrs_nofollow` | `attrs_nofollow_paths` |
| Collect immediate children | `list` | `list_dirs` |
| Collect directory listings recursively | `tree` | `tree_dirs` |
| Process directory entries or pages incrementally | `walk` | `walk_pages` |
| Open files for reading | `open` | `open_files` |
| Create or truncate files for writing | `create` | `create_files` |
| Process file contents in chunks | `stream` | `stream_files` |
| Create directories | `create_dir` | `create_dirs` |
| Copy file contents | `copy` | `copy_files` |
| Move or rename entries | `rename` | `rename_paths` |
| Remove files or directories | `remove` | `remove_paths` |
| Apply several metadata changes | `set_attrs` | `set_attrs_targets` |
| Set modification time to now | `touch` | `touch_targets` |
| Set file length | `truncate` | `truncate_targets` |
| Change permissions | `chmod` | `chmod_targets` |
| Change owner or group | `chown` | `chown_targets` |
| Create symbolic links | `symlink` | `symlinks` |
| Read symbolic link targets | `read_link` | `read_links` |
| Create hard links | `hard_link` | `hard_links` |
| Query filesystem capacity and limits | `filesystem_stats` | `filesystem_stats_targets` |

### Reading method names

| Pattern | Meaning | Example |
| --- | --- | --- |
| Verb alone | One input | `read` |
| `_files`, `_dirs`, `_paths` | Several files, directories, or paths | `read_files`, `list_dirs`, `remove_paths` |
| `_targets` | Paths, open files, or a mix of both | `set_attrs_targets` |
| `_batch` | A separate operation descriptor for each input | `open_batch` |
| `_with_options` | A shared policy for the call | `copy_files_with_options` |
| `_each` | Keep a result for every input | `list_dirs_each` |

- **Copying** — `copy_files` takes `(source, destination)` pairs.
  Use `helpers::copy_tree` for a directory tree or `helpers::copy_items`
  for a mix of files and directories going into one directory.
- **Removal** — `remove` deletes a file, symlink or empty directory.
  Use `remove_tree` to delete a whole tree or `empty_tree` to keep its root.
  For mixed inputs, use `remove_paths_with_options(&paths, RemoveMode::EntryOrTree)`.
- **Per-file outcomes** — `vread` keeps successful reads available if another
  input fails. It also accepts a mix of whole files and ranges.
- **Opening files** — pass a reusable `OpenOptions` value to `open_with_options`
  or `open_files_with_options`. Use `open_batch` for per-file flags.
- **Repeated I/O** — open handles with `vopen`, then use `ReadOp::range` or
  `ReadOp::into` with `vread` and `WriteOp::at` with `vwrite`.
- **Large files** — see [streaming and resource limits][operations] for
  pipelined reads.

Import `vnfs::VfsiExt` for helpers such as `read_files` and `vnfs::Vfsi` for
the underlying vector operations. Both are in `vnfs::prelude::*`. See the
[compiled examples][examples] and [API overview][api].

## Small-file benchmark

The [benchmark driver][benchmark] compares the public Rust API with
`std::fs` over a kernel NFS mount. It excludes connection setup and payload
verification from both timings, alternates client order, and records actual
COMPOUND/RPC counts. Fresh-path trials and warmed, reused-path trials are separate.

```console
cargo run --release -p vnfs --example small_files_benchmark -- \
  --host 127.0.0.1 --direct-root /export --mount-root /mnt/nfs \
  --files 20 --bytes 4096 --rounds 30 --api both
```

`--api both` reports the public API and native backend separately; the default
is `public`. Add `--reuse-paths` for warm trials. The direct root and kernel mount
must address the same export. vNFS retains no file data between these calls.
Use the recorded timings and RPC counts to compare clients on your workload.
Results depend on server limits, cache policy, and network latency.

## Using vNFS in an application

The API is pre-1.0. The crate supports Linux and Rust 1.88 or later. It
includes the ntirpc sources needed for the native build. Calls are synchronous.
In async applications, run them on a bounded pool of blocking workers.

- [Standard Rust I/O][scalar] explains how to use `Read`, `Write`, and `Seek`
  with an open file and when to sync and close it.
- [Failure and recovery][failure] explains how to handle a batch that only
  partly succeeds.
- [Authentication][auth] covers the default AUTH_SYS mode for trusted networks
  and how to enable Kerberos.
- [Resource limits and mount routing][operations] covers the default 16 MiB
  read budget per batch and connecting through an existing Linux mount.
  Direct clients and the kernel maintain separate caches.

## License

MIT OR Apache-2.0, at your option.

[api]: https://docs.rs/vnfs/latest/vnfs/
[examples]: https://github.com/vmingchen/vnfs/tree/main/crates/vnfs/examples
[scalar]: https://docs.rs/vnfs/latest/vnfs/nfs/#standard-rust-io-and-handle-lifecycle
[failure]: https://docs.rs/vnfs/latest/vnfs/nfs/#failure-partial-progress-and-recovery
[auth]: https://docs.rs/vnfs/latest/vnfs/nfs/#optional-kerberos-authentication
[operations]: https://docs.rs/vnfs/latest/vnfs/nfs/#streaming-resource-limits-and-mount-routing
[benchmark]: https://github.com/vmingchen/vnfs/blob/main/crates/vnfs/examples/small_files_benchmark.rs
[fast]: https://www.usenix.org/conference/fast17/technical-sessions/presentation/chen
