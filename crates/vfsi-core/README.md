# vfsi-core

Use `vfsi-core` to write Rust libraries that operate on batches of files.
Your library accepts a filesystem through the `Vfsi` trait. The caller
chooses the implementation, so your library can work with a local directory
or a remote filesystem without depending on either implementation.

[API documentation](https://docs.rs/vfsi-core/) · [Source](https://github.com/vmingchen/vnfs/tree/main/crates/vfsi-core)

## Create a directory tree

### Destination policy

Pass the same options to `create_tree_with`, `create_tree_each_with`, or
`tree_writer`. The default `Merge` reuses directories and rejects existing files.
`CreateNew` requires a missing root. `Replace` empties a named directory,
including unrelated files, even for an empty manifest or when opening a writer.
Before clearing the directory, batch `Replace` rejects invalid paths, duplicates
and files used as parents. A streaming writer cannot validate future entries.
`MergeOverwrite` preserves unrelated entries and truncates regular files in
place, affecting hard links. It rejects symbolic links and directory conflicts.
All modes require a trusted, stable destination. Changes are non-atomic.

```rust
use vfsi_core::{TreeCreateMode, TreeEntry, TreeOptions, VfsiExt, VResult};

fn export(fs: &impl VfsiExt) -> VResult<()> {
    let options = TreeOptions::new().with_mode(TreeCreateMode::CreateNew);
    fs.create_tree_with("export", &[TreeEntry::file("data", b"hello")], options)
}
```

### Batch creation

Use `create_tree` for a manifest that fits in memory. File bytes are borrowed.
Missing parents are created automatically, and explicit directories may be empty.

```rust
use vfsi_core::{TreeEntry, VfsiExt, VResult};

fn install(fs: &impl VfsiExt) -> VResult<()> {
    fs.create_tree("site", &[
        TreeEntry::file("docs/index.html", b"Hello"),
        TreeEntry::dir("cache"),
        TreeEntry::file("robots.txt", b""),
    ])
}
```

Use `create_tree_each` to handle failures separately. The outer result covers
setup and budget errors. Each inner result matches its original entry, even when
the backend groups directories by depth. A failed parent blocks its descendants
while independent siblings can succeed. Neither method rolls back earlier work.

For large inputs, use `tree_writer` and `std::io::copy` instead of loading all file data.

Choose a private, stable destination. Use relative entry names such as
`docs/data.bin` with no trailing slash, dot components, or drive prefix.
By default, existing files are never replaced. Directory checks cannot prevent concurrent
link swaps. Validate untrusted archive names separately and enforce confinement
at the backend. Partial files may remain after errors.

## Read files from any VFSI client

```toml
[dependencies]
vfsi-core = "0.8.4"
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

`VResult<T>` is shorthand for `Result<T, IndexedError>`.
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
