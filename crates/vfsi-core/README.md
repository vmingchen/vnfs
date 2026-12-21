# vfsi-core

Use `vfsi-core` to write Rust libraries that operate on batches of files.
Your library accepts a filesystem through the `Vfsi` trait. The caller
chooses the implementation, so your library can work with a local directory
or a remote filesystem without depending on either implementation.

[API documentation](https://docs.rs/vfsi-core/) · [Source](https://github.com/vmingchen/vnfs/tree/main/crates/vfsi-core)

## Read files from any VFSI client

```toml
[dependencies]
vfsi-core = "0.8.3"
```

```rust,no_run
use vfsi_core::{IndexedError, Vfsi, VfsiExt};

pub fn load_parts(fs: &impl Vfsi) -> Result<Vec<Vec<u8>>, IndexedError> {
    fs.vread(&["/part-1", "/part-2"])
}
```

Pass a client from [vfsi-posix](https://docs.rs/vfsi-posix/) or
[vnfs](https://docs.rs/vnfs/) to `load_parts`. The backend sees both
paths together and can batch the work.

On `main`, `VResult<T>` is shorthand for `Result<T, IndexedError>`.
Version 0.8.3 calls this type `BatchResult<T>` and uses `VecResult<T>`
for what is now `EachResult<T>`.

## Choosing an interface

- `VfsiExt` provides helpers such as `vread`. On success you get the
  contents in input order. On failure, `IndexedError::index()` identifies
  the failed input when known. A batch-wide error can have no index.
  Other operations may already have succeeded.
- Use `VfsiExt::vread_each` to keep successful reads alongside individual errors.
- Import `vfsi_core::ScalarExt` explicitly for single-file calls such as `read`.
- `Vfsi` exposes the underlying vector operations. Use methods returning
  `EachResult` when you need each input's outcome, including successful
  results alongside failures. The outer error covers the batch as a whole.
