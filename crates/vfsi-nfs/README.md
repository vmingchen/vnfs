# vfsi-nfs

`vfsi-nfs` connects directly to NFSv4.1 and NFSv4.2 servers without a
kernel mount. It packs filesystem operations into NFS COMPOUND requests
to reduce network round trips.

[API documentation](https://docs.rs/vfsi-nfs/) · [Source](https://github.com/vmingchen/vnfs/tree/main/crates/vfsi-nfs)

See the full client API for
[batch operations (VfsiExt)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.VfsiExt.html),
[low-level operations (Vfsi)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.Vfsi.html)
and [single-file helpers (ScalarExt)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.ScalarExt.html).

## Read two files from an export

```toml
[dependencies]
vfsi-nfs = "0.8.10"
```

```rust,no_run
use vfsi_nfs::{FsClient, NfsVecFs, VfsiExt};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let backend = NfsVecFs::builder("nfs.example.com")
        .root("/export/application")
        .connect()?;
    let fs = FsClient::new(backend);
    let files = fs.vread(&["/config.toml", "/defaults.toml"])?;
    println!("{} config bytes", files[0].len());
    Ok(())
}
```

Replace the host and export with your server's values. Both file paths
start at the configured export root. `FsClient` and `VfsiExt` come with
`vfsi-nfs`. Use `vread_each` if you want to keep the contents of one file
when the other is missing.

## Copy between NFS servers

Enable the `server-copy` Cargo feature to let the destination fetch a file
directly from the source. Each path is relative to its own client's export.

```rust,no_run
use vfsi_nfs::{FsClient, NfsVecFs};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let source = FsClient::new(NfsVecFs::connect_minor("source.example.com", 2)?);
    let archive = FsClient::new(NfsVecFs::connect_minor("archive.example.com", 2)?);
    let bytes = source.copy_to_client("/report", &archive, "/report.bak")?;
    println!("Copied {bytes} bytes");
    Ok(())
}
```

For unwrapped connections use `NfsVecFs::copy_to`. With two different
NFSv4.2 servers the client requests a source grant with `COPY_NOTIFY`,
forwards the grant and source addresses in synchronous `COPY` requests,
then sends `OFFLOAD_CANCEL` to release the grant. Both servers must allow
the transfer and the destination must be able to reach the source.

Without offload support, or after a definite rejection before progress,
the client streams bounded chunks. A partial or uncertain COPY is never
restarted automatically. This copies file contents and resizes the target
on success. The source size is sampled before opening the target. An early
EOF fails the copy, and concurrent writes can change the data read. A failure
may leave a created or partially updated file.

## Build a directory tree

Describe the layout once and let `TreeBuilder` create missing directories
and batch independent operations. Here, adding `docs/title` creates
`report/docs` automatically. Only the empty `images` directory needs its
own entry.
Enable `server-copy` to let `add_copy` use NFSv4.2 COPY when supported.

```rust
use vfsi_nfs::api::{TreeBuildMode, VResult};
use vfsi_nfs::VfsiExt;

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

### Paths and retries

For canonical paths, set `NfsVecFs::builder(host).reject_symlink_traversal(true)`
on a dedicated connection. It refuses symlink expansion during lookup and
recovery. Other writers could still replace directories or hard links.

The client adjusts batch sizes when a server repeatedly rejects compounds
before executing any operation. After an ambiguous transport failure,
later errors on that session include the original transport cause.
Check for partial output before reconnecting and retrying.

### Experimental build modes

For tests with `vnfs-test-server --rw --rename2`, set
`NfsVecFs::builder(host).experimental_rename2(true)` before connecting.
The private [RENAME2 extension](https://github.com/vmingchen/vnfs/blob/main/docs/NFS_EXTENSIONS.md)
enables `Atomic`, guarded `Replace` and no-replace file publication without
hard links. Use a single server with exclusive control of namespace changes.

## Keep references across renames

Use `fs.vobject_handles(&paths)` to capture the server’s filehandles without
keeping files open. On the same client, `fs.vattrs(&handles)` queries the
objects and `fs.vopen_handles(&handles)` opens regular files for reading
with `OPEN(CLAIM_FH)`. The server can reject stale handles or deny access.

## Build requirements

The default `ffi` feature builds the native RPC and NFS dependencies on Linux.
The bundled RPC library currently supports Linux only.
On Ubuntu, install the build tools and headers with

```sh
sudo apt-get install build-essential cmake clang libclang-dev pkg-config liburcu-dev
```

Enable `server-copy` for NFSv4.2 COPY support or `rpcsec-gss` for
RPCSEC_GSS authentication. On Ubuntu, install `libkrb5-dev` for `rpcsec-gss`.

## Related APIs

Use the `client` module for low-level NFS sessions and RPCs. For an application
that also needs automatic routing through Linux mounts, see
[vnfs](https://docs.rs/vnfs/).

## Reuse positional reads on Linux

If you repeatedly read the same ranges, keep the blocks on local disk
between opens. Enable the `cache` feature and add `vfsi-cache`.

```toml
[dependencies]
vfsi-nfs = { version = "0.8.10", features = ["cache"] }
vfsi-cache = "0.1.4"
```

Give each connection a private local directory. Use the returned client
for both opens and I/O.

```rust,no_run
use vfsi_cache::{Cache, Consistency};
use vfsi_nfs::{NfsVecFs, VfsiExt, api::ReadOp};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = NfsVecFs::connect("nfs.example.com")?.cached(
        Cache::builder()
            .directory("/var/cache/my-app/nfs")
            .max_disk_bytes(10 << 30)
            .consistency(Consistency::CloseToOpen),
    )?;
    let files = client.vopen(&["/data/a", "/data/b"])?;
    let ranges = files.iter().map(|f| ReadOp::range(f, 0, 4096));
    let data = client.vread_ops(ranges, Default::default())?;
    client.vclose(files)?;
    println!("{} ranges", data.len());
    Ok(())
}
```

Each open checks access and validates the opened object's persistent filehandle,
filesystem and file IDs, change attribute and size. Missing evidence or
volatile handles bypass caching. Validation can add a batched GETATTR pass.
Complete hits issue no READ or GETATTR. A changed version or reconnect retires
previous entries. An external write during an open can produce a mixed view.
Reopen to observe changes. Use direct reads for stronger freshness requirements.
See [vfsi-cache](https://github.com/vmingchen/vnfs/tree/main/crates/vfsi-cache)
for storage risks and limits.
