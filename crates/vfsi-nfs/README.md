# vfsi-nfs

`vfsi-nfs` connects directly to NFSv4.1 and NFSv4.2 servers without a
kernel mount. It packs filesystem operations into NFS COMPOUND requests
to reduce network round trips.

For most applications, start with [vnfs](https://docs.rs/vnfs/). Use
`vfsi-nfs` directly to integrate the NFS backend with other VFSI backends
or work with NFS sessions and RPCs.

Import `Vfsi` and `VfsiExt` from `vfsi_nfs` and portable types such as
`ReadOptions` from `vfsi_nfs::api`. Import `vfsi_nfs::ScalarExt` explicitly
for single-file calls such as `read`.

[API documentation](https://docs.rs/vfsi-nfs/) · [Source](https://github.com/vmingchen/vnfs/tree/main/crates/vfsi-nfs)

## Read two files from an export

The examples use the unreleased vector API. Adjust the path to your checkout.

```toml
[dependencies]
vfsi-nfs = { path = "../vnfs/crates/vfsi-nfs" }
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
start at the configured export root.

## Build requirements

The default `ffi` feature builds the native RPC and NFS dependencies on Linux.
The bundled RPC library currently supports Linux only.
On Ubuntu, install the build tools and headers with

```sh
sudo apt-get install build-essential cmake clang libclang-dev pkg-config liburcu-dev
```

Enable `server-copy` for NFSv4.2 COPY support or `rpcsec-gss` for
RPCSEC_GSS authentication. On Ubuntu, install `libkrb5-dev` for `rpcsec-gss`.
