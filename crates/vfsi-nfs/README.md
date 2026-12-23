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
vfsi-nfs = "0.8.6"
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

## Creating a directory tree

Use `fs.tree_builder(root)` to queue directories, byte slices, readers,
copies and moves. Call `build()` once to create missing parents and batch
independent entries. For a new tree under an existing parent, select
`TreeCreateMode::Fresh`. It writes directly and can leave partial output.
Only destinations are relative to the root. Both `add_copy(destination, source)`
and `add_rename(destination, source)` require an unused name. Moves also
require no-replace rename support.

Use `VfsiExt::build_tree_with` for a batch or `VfsiExt::tree_writer` for
incremental input. Import `TreeEntry`, `TreeOptions` and `TreeCreateMode` from
`vfsi_nfs::api`. This backend lacks the no-replace rename needed to publish
new files in merge modes and whole trees in atomic mode.

Use `Replace` only for a disposable destination. Opening the writer clears
an existing root immediately. A failure can leave a partial tree. Finish
each open file, then call `finish()` on the writer.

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
