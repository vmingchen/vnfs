# vfsi-uring

`vfsi-uring` batches independent reads, writes, and file syncs with Linux
`io_uring`. You make one synchronous call and get results in input order,
even when the kernel completes requests out of order. No async runtime is
required.

Import `Vfsi` and `VfsiExt` from `vfsi_uring` and portable types such as
`ReadOptions` from `vfsi_uring::api`. Import `vfsi_uring::ScalarExt` explicitly
for single-file calls such as `read`.

[API documentation](https://docs.rs/vfsi-uring/) · [Source](https://github.com/vmingchen/vnfs/tree/main/crates/vfsi-uring)

## Read two local files and inspect ring usage

The examples use the unreleased vector API. Adjust the path to your checkout.

```toml
[dependencies]
vfsi-uring = { path = "../vnfs/crates/vfsi-uring" }
```

```rust,no_run
use vfsi_uring::{Options, VfsiExt, connect_with_telemetry};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (fs, telemetry) = connect_with_telemetry(".", Options::default())?;
    let files = fs.vread(&["/Cargo.toml", "/README.md"])?;
    let stats = telemetry.snapshot();
    println!("{} files, {} submissions", files.len(), stats.submissions);
    Ok(())
}
```

Run this from a directory containing both files. Use `connect` instead of
`connect_with_telemetry` if you only need the client.

## When to use it

The ring helps when several independent file operations can run together.
Opening files, renaming entries, appending data, and writing overlapping
ranges still use ordinary system calls. By default, each submission wave
is limited to 256 requests and 2 MiB of transfer data. Tune these limits
with `Options::with_queue_depth` and `Options::with_max_batch_bytes`.

The backend shares [vfsi-posix](https://docs.rs/vfsi-posix/) path handling
and requires Linux 5.6 or newer, a mounted `/proc`, and permission to create
an `io_uring` instance. If a container or system policy blocks ring setup,
`connect` returns an error. Choose `vfsi-posix` for those environments.
