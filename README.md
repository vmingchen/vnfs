# VFSI: Vectorized Filesystem Interfaces

[![CI](https://github.com/vmingchen/vnfs/actions/workflows/ci.yml/badge.svg)](https://github.com/vmingchen/vnfs/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/vnfs.svg)](https://crates.io/crates/vnfs)
[![PyPI](https://img.shields.io/pypi/v/nfs4fs.svg)](https://pypi.org/project/nfs4fs/)
[![Python](https://img.shields.io/pypi/pyversions/nfs4fs.svg)](https://pypi.org/project/nfs4fs/)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

VFSI batches filesystem operations to cut network round trips for small files
and directory metadata. Connect directly to NFS from Rust, Python, or C without
a kernel mount.
For SeaweedFS, the experimental [Rust backend](crates/vfsi-seaweedfs/)
batches filer lookups and reads chunks directly from volume servers.
The [Python adapter](adapters/vseaweedfs/) exposes batched reads and
opt-in authenticated writes through fsspec.
For local files on Windows, [choose a native Rust backend](#choosing-a-windows-backend).

The project builds on my FAST ’17 paper,
[vNFS: Maximizing NFS Performance with Compounds and Vectorized I/O](https://www.usenix.org/conference/fast17/technical-sessions/presentation/chen).

See the full client API for
[batch operations (VfsiExt)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.VfsiExt.html),
[low-level operations (Vfsi)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.Vfsi.html)
and [single-file helpers (ScalarExt)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.ScalarExt.html).

## Read three files in one round trip

The [vNFS paper’s home-directory example](https://www.usenix.org/sites/default/files/fast17_full_proceedings.pdf#page=313)
reads three shell configuration files in one NFSv4 COMPOUND. Try it with
`python -m pip install nfs4fs` on Linux with CPython 3.9 or newer. Set the
server and the remote directory where all three files exist.

```python
import fsspec

paths = ["/.bashrc", "/.bash_profile", "/.bash_login"]
with fsspec.filesystem(
    "nfs4", host="nfs.example.com", root="/home/Bob", auth="auth_sys"
) as fs:
    contents = fs.cat_ranges(paths, 0, 4096, on_error="raise")

for path, data in zip(paths, contents):
    print(f"{path}: {len(data)} bytes")
```

`cat_ranges` reads up to 4 KiB per file. For regular files and within the
server’s negotiated limits, vNFS reuses the home directory’s filehandle and
packs the OPEN, READ, and CLOSE operations for all three files into one NFS
COMPOUND. The batch takes one network round trip after connection setup.

See the [nfs4fs guide](adapters/nfs4fs/) and [vsmbfs guide](adapters/vsmbfs/)
for installation and configuration.

In the [Rust API](crates/vnfs/README.md), pass known paths together
to let the client batch whole-file reads. Use `vread_each` to keep successful
reads when another file is missing. Import `vnfs::ScalarExt` explicitly for
single-file calls such as `read`.

```rust
use vnfs::prelude::*;

fn load_config(fs: &impl Vfsi) -> VResult<Vec<Vec<u8>>> {
    fs.vread(&["/.bashrc", "/.bash_profile", "/.bash_login"])
}
```

The [uutils `du` port](docs/du-benchmark-0.0.43.md) produced identical totals
on an NFS tree with 1,555 directories and 12,440 files. With 1 ms added
round-trip latency, it used **81 vs. 4,668 RPCs** and took **157 ms vs. 5.75 s**
compared with the same binary over a kernel NFS mount. The kernel was faster
on a single flat directory.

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
See the [tree guide](crates/vnfs/src/guides/create_tree.md) for examples, backend support and recovery.

## Libraries and ports

- [Rust](crates/vnfs/) · NFSv4.1 and NFSv4.2, with local executors and a
  separate [SMB backend](crates/vfsi-smb/). Start with the
  [Rust API guide](docs/RUST_API.md) and [compiled examples](crates/vnfs/examples/).
- [Linux read cache](crates/vfsi-cache/) · Reuse positional reads across opens on immutable POSIX datasets or direct NFS.
- [Native Windows](#choosing-a-windows-backend) · [vfsi-windows](crates/vfsi-windows/) for general file I/O and
  [vfsi-ioring](crates/vfsi-ioring/) for Windows I/O Ring batches.
- [Python](docs/PROJECT_ORGANIZATION.md) · [nfs4fs](adapters/nfs4fs/) for
  NFS, [vsmbfs](adapters/vsmbfs/) for SMB, and [vsmb](adapters/vsmb/)
  for direct SMB access.
- [C SDK](bindings/c/) · Versioned ABI for native applications.

Development, issues, and releases live in [vmingchen/vnfs](https://github.com/vmingchen/vnfs).
[vfsi/vfsi](https://github.com/vfsi/vfsi) is its promoted public mirror.
The [version manifest](ecosystem/versions.toml) records published packages and
the four pinned application ports; see the [repository policy](docs/PROJECT_ORGANIZATION.md).

## Choosing a Windows backend

**Start with [vfsi-windows](crates/vfsi-windows/README.md)** for local file
I/O. Both backends run natively on Windows with Rust 1.88 or newer, without
WSL or an async runtime. Both return batch results in input order.

| Choose | When to use it | Create a client |
| --- | --- | --- |
| [vfsi-windows](crates/vfsi-windows/README.md) | General file operations, small reads and writes, or deployment to machines without I/O Ring support. | `vfsi_windows::local()` |
| [vfsi-ioring](crates/vfsi-ioring/README.md) | Windows 11 applications that batch independent positioned reads and writes or reuse registered 4 KiB buffers. | `vfsi_ioring::new()?` |

Keep the ring client alive across batches to reuse its queue. The executable
requires the Windows I/O Ring read API at load time. The client can use
ordinary Windows calls if ring writes or flushes are unavailable. Benchmark
your workload before switching, especially for small cached requests.

### Try a batch in PowerShell

From the checkout root, run the example for your chosen backend. Each writes
two temporary files, flushes them, reads them back and prints `hello world`.

```powershell
cargo run --locked -p vfsi-windows --example windows_batch
cargo run --locked -p vfsi-ioring --example ioring_batch
```

Both crates are unpublished. In your application's `Cargo.toml`, add only
the chosen backend under `[dependencies]` using a path to the checkout.
For example, use `vfsi-windows = { path = "C:/dev/vnfs/crates/vfsi-windows" }`.
Each guide above includes a complete quick start and shows how to anchor
file access to a directory with `rooted_client`.

## Project status

VFSI is beta. The Rust API may change before 1.0. Local Rust backends support
Linux and Windows through synchronous APIs. Read-only NFS operations can recover
from transport and session failures. If a mutation loses its reply and its
outcome is unknown, the client reports the uncertainty without replaying it.
See [Using vNFS in an application](crates/vnfs/README.md#using-vnfs-in-an-application)
and the [documentation index](docs/README.md).

Issues and focused pull requests are welcome. Start with
[CONTRIBUTING.md](CONTRIBUTING.md); security reports follow
[SECURITY.md](SECURITY.md).

## License

Licensed under either [Apache License 2.0](LICENSE-APACHE) or
[MIT](LICENSE-MIT), at your option.
