# vfsi-posix

`vfsi-posix` gives a local directory the same vectorized filesystem API
as an NFS or SMB share. It executes operations in order using POSIX system
calls. Use it for local workloads or to test portable code without a server.

Import `Vfsi` and `VfsiExt` from `vfsi_posix` and portable types such as
`ReadOptions` from `vfsi_posix::api`. Import `vfsi_posix::ScalarExt` explicitly
for single-file calls such as `read`.

[API documentation](https://docs.rs/vfsi-posix/) · [Source](https://github.com/vmingchen/vnfs/tree/main/crates/vfsi-posix)

## Read two files from the current directory

The examples use the unreleased vector API. Adjust the path to your checkout.

```toml
[dependencies]
vfsi-posix = { path = "../vnfs/crates/vfsi-posix" }
```

```rust,no_run
use vfsi_posix::VfsiExt;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let fs = vfsi_posix::connect(".")?;
    let files = fs.vread(&["/Cargo.toml", "/README.md"])?;
    println!("{} manifest bytes", files[0].len());
    Ok(())
}
```

Run this in a directory containing both files. Absolute paths start at the
directory passed to `connect`. A `..` at that root stays there.

On Linux, absolute symlink targets also resolve inside the configured root.
This requires Linux 5.6 or newer for `openat2` and a mounted `/proc`.

Writes are buffered. Use `Vfsi::vfsync_each` when you need durable writes.
For concurrent descriptor I/O on Linux, see
[vfsi-uring](https://docs.rs/vfsi-uring/).
