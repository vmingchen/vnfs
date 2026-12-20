# vfsi-sync

`vfsi-sync` turns a filesystem backend into a synchronous client. Wrap a
backend in `FsClient` to use the same file handles, directory operations,
and batched I/O across local and remote filesystems.

[API documentation](https://docs.rs/vfsi-sync/) · [Source](https://github.com/vmingchen/vnfs/tree/main/crates/vfsi-sync)

## Wrap a local backend

The examples use the unreleased vector API. Adjust the path to your checkout.

```toml
[dependencies]
vfsi-sync = { path = "../vnfs/crates/vfsi-sync" }
vfsi-posix = { path = "../vnfs/crates/vfsi-posix" }
```

```rust,no_run
use vfsi_sync::{FsClient, VfsiExt};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let backend = vfsi_posix::backend(".")?;
    let fs = FsClient::new(backend);
    for listing in fs.vlist(&["/"])? {
        println!("{} entries", listing.entries.len());
    }
    Ok(())
}
```

Here `/` refers to the current directory. If you only need a local client,
[vfsi_posix::connect](https://docs.rs/vfsi-posix/latest/vfsi_posix/fn.connect.html)
combines the two setup calls.

## Implementing a backend

Start with `backend::HandleBackend` for handle operations and
`backend::VectorBackend` for batched requests. The `backend::helpers` module
provides shared implementations. Enable `test-support` to reuse the backend
test utilities.
