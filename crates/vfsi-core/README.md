# vfsi-core

`vfsi-core` defines the vectorized filesystem interface (VFSI). Use it to
write functions that work across local filesystems, NFS, and SMB without
depending on a particular backend or runtime.

[API documentation](https://docs.rs/vfsi-core/) · [Source](https://github.com/vmingchen/vnfs/tree/main/crates/vfsi-core)

## Read files from any VFSI client

The examples use the unreleased vector API. Adjust the path to your checkout.

```toml
[dependencies]
vfsi-core = { path = "../vnfs/crates/vfsi-core" }
```

```rust,no_run
use vfsi_core::{BatchResult, Vfsi, VfsiExt};

pub fn load_parts(fs: &impl Vfsi) -> BatchResult<Vec<Vec<u8>>> {
    fs.vread(&["/part-1", "/part-2"])
}
```

Pass a client from [vfsi-posix](https://docs.rs/vfsi-posix/) or
[vnfs](https://docs.rs/vnfs/) to `load_parts`. The backend sees both
paths together and can batch the work.

## Choosing an interface

- `VfsiExt` provides helpers such as `vread`. On success you get the
  contents in input order. On failure, `IndexedError::index()` identifies
  the failed input when known. A batch-wide error can have no index.
  Other operations may already have succeeded.
- Use `VfsiExt::vread_each` to keep successful reads alongside individual errors.
- Import `vfsi_core::ScalarExt` explicitly for single-file calls such as `read`.
- `Vfsi` exposes the underlying vector operations. Use methods returning
  `VecResult` when you need each input's outcome, including successful
  results alongside failures. The outer error covers the batch as a whole.
