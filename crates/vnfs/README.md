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

See the full client API for
[batch operations (VfsiExt)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.VfsiExt.html),
[low-level operations (Vfsi)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.Vfsi.html)
and [single-file helpers (ScalarExt)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.ScalarExt.html).

For direct SeaweedFS access on Linux, enable the experimental
`seaweedfs` feature in a source checkout. Use `default-features = false`
for SeaweedFS alone. See the [backend guide](https://github.com/vmingchen/vnfs/tree/main/crates/vfsi-seaweedfs)
for read-only configuration, TLS and cache behavior.

## Try it

```toml
[dependencies]
vnfs = "0.0.60"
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
    let files = fs.vread(&paths)?;
    for (path, contents) in paths.iter().zip(files) {
        println!("{path}: {} bytes", contents.len());
    }
    Ok(())
}
```

`vread` returns the contents in the same order as the paths. Passing
both paths together lets the client batch work across files. Larger batches
can span several RPCs to respect the server's limits.

## Choose your workflow

Use `vnfs::prelude::*` for vector calls and traversal. Pass several paths to
`vread` when you need every file, or use `vread_each` to keep successful reads
when another file is missing. For one file, import `vnfs::ScalarExt` explicitly
and call `read`. A single root can drive a whole traversal, so `tree`, `walk`,
`remove_tree`, and `empty_tree` are available through the prelude.

| Task | Multiple paths | One path |
| --- | --- | --- |
| Read bytes | `vread` | `read` |
| Read UTF-8 text | `vread_to_strings` | `read_to_string` |
| Write directly to files | `vwrite` | `write` |
| Publish each file by atomic rename | `vreplace` | `replace` |
| Read file attributes (`stat(2)`) | `vattrs` | `attrs` |
| Inspect final symlinks without following them | `vattrs_nofollow` | `attrs_nofollow` |
| Collect immediate children | `vlist` | `list` |
| Collect directory listings recursively | `vtree` | `tree` |
| Process directory entries or pages incrementally | `walk_pages` | `walk` |
| Open files for reading | `vopen` | `open` |
| Create new files exclusively | `vcreate` | `create` |
| Truncate on open with explicit options | `vopen_with` | `open_with` |
| Process file contents in chunks | `vstream` | `stream` |
| Create directories | `vmkdir` | `mkdir` |
| Copy file contents | `vcopy` | `copy` |
| Move or rename entries | `vrename` | `rename` |
| Remove files or directories | `vremove` | `remove` |
| Apply several metadata changes | `vset_attrs` | `set_attrs` |
| Set modification time to now | `vtouch` | `touch` |
| Set file length | `vtruncate` | `truncate` |
| Change permissions | `vchmod` | `chmod` |
| Change owner or group | `vchown` | `chown` |
| Create symbolic links | `vsymlink` | `symlink` |
| Read symbolic link targets | `vread_link` | `read_link` |
| Create hard links | `vhard_link` | `hard_link` |
| Query filesystem capacity and limits | `vfilesystem_stats` | `filesystem_stats` |

### Choosing a result type

The prelude exports three result aliases. Use `IoResult<T>` for a
standard I/O result with `IoError` (`std::io::Error`), `VResult<T>` for a batch that reports one error, and `EachResult<T>` to keep
each input’s outcome. For example, `vwrite` returns `VResult<()>` and
`vwrite_each` returns `EachResult<()>`. A failed batch can still change files.

### Reading method names

| Pattern | Meaning | Example |
| --- | --- | --- |
| `v` prefix | Submit several inputs together | `vread`, `vlist`, `vremove` |
| `_ops` | Supply individual operation descriptors | `vopen_ops` |
| `_with` | Choose shared options | `vcopy_with` |
| `_each` | Keep a result for every input | `vread_each`, `vread_ops_each` |

- **Copying** — `vcopy` takes `(source, destination)` pairs.
  Use `helpers::copy_tree` for a directory tree or `helpers::copy_items`
  for a mix of files and directories going into one directory.
- **Removal** — `remove` deletes a file, symlink or empty directory.
  Use `remove_tree` to delete a whole tree or `empty_tree` to keep its root.
  For mixed inputs, use `vremove_with(&paths, RemoveMode::EntryOrTree)`.
- **Per-file outcomes** — `vread_each` keeps successful reads available if another
  input fails. Use `vread_ops_each` to mix whole files and ranges.
- **Opening files** — pass a reusable `OpenOptions` value to `open_with`
  or `vopen_with`. Use `vopen_ops` for per-file flags.
- **Repeated I/O** — open handles with `vopen_ops_each`, then use `ReadOp::range` or
  `ReadOp::into` with `vread_ops_each` and `WriteOp::at` with `vwrite_ops_each`.
- **Large files** — see [streaming and resource limits][operations] for
  pipelined reads.

Import `vnfs::VfsiExt` for helpers such as `vread` and `vnfs::Vfsi` for
the underlying vector operations. Both are in `vnfs::prelude::*`. See the
[compiled examples][examples] and [API overview][api].

## Build a directory tree

Describe the layout once and let `TreeBuilder` create missing directories
and batch independent operations. Here, adding `docs/title` creates
`report/docs` automatically. Only the empty `images` directory needs its
own entry.

```rust
use vnfs::directory::TreeBuildMode;
use vnfs::prelude::*;

fn report(fs: &impl VfsiExt) -> VResult<()> {
    fs.tree_builder("report")
        .with_mode(TreeBuildMode::Fresh)
        .add_file("docs/title", b"Summary")
        .add_directory("images")
        .build()
}
```

This example queues the work until `build()`. Use `add_copy(destination, source)`
to include an existing file or `add_reader` to read data at build time.
For a short-lived input, `add_stream` consumes the reader immediately.
Likewise, `add_writer` runs its callback immediately. Already have a list
of entries? Pass it to `fs.build_tree`.

### Choose a build mode

Set the mode with `.with_mode(...)` before adding entries. The example uses
`Fresh` because it builds a new report under an existing directory.

| Goal | `TreeBuildMode` | What readers see |
| --- | --- | --- |
| Add files without replacing any | `MergeStrict` (default) | Each completed file appears separately. An existing file causes an error. |
| Fill gaps | `MergeSkip` | Existing regular files stay untouched and count as successes. |
| Update files one at a time | `MergeReplace` | Each old file stays visible until its replacement is ready. |
| Preserve hard links | `MergeOverwrite` | Writes change the existing file in place. Partial data can be visible. |
| Build a new tree directly | `Fresh` | The root must be absent under an existing parent. Files appear as work proceeds. |
| Show a new tree all at once | `Atomic` | The root must be absent. One rename makes the finished tree visible. |
| Replace the whole tree | `Replace` | Backends with directory exchange swap trees atomically. Others clear the root first and can leave partial output. |

On standard NFS, `MergeStrict` and `MergeSkip` need hard links for writes
and copies. `Atomic` requires the experimental [RENAME2 extension](https://github.com/vmingchen/vnfs/blob/main/docs/NFS_EXTENSIONS.md).
See the [tree guide](https://github.com/vmingchen/vnfs/blob/main/crates/vnfs/src/guides/create_tree.md) for examples, backend support and recovery.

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
- [Cached range reads on Linux](https://github.com/vmingchen/vnfs/blob/main/crates/vfsi-nfs/README.md#reuse-positional-reads-on-linux)
  shows how to reuse blocks across opens with the separate `vfsi-nfs` and
  `vfsi-cache` crates. Whole-file reads and streams bypass this disk cache.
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
