# vfsi-core

Use `vfsi-core` to write Rust libraries that operate on batches of files.
Your library accepts a filesystem through the `Vfsi` trait. The caller
chooses the implementation, so your library can work with a local directory
or a remote filesystem without depending on either implementation.

[API documentation](https://docs.rs/vfsi-core/) · [Source](https://github.com/vmingchen/vnfs/tree/main/crates/vfsi-core)

See the full client API for
[batch operations (VfsiExt)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.VfsiExt.html),
[low-level operations (Vfsi)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.Vfsi.html)
and [single-file helpers (ScalarExt)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.ScalarExt.html).

## Read files from any VFSI client

```toml
[dependencies]
vfsi-core = "0.8.10"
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

## Build a directory tree

Describe the layout once and let `TreeBuilder` create missing directories
and batch independent operations. Here, adding `docs/title` creates
`report/docs` automatically. Only the empty `images` directory needs its
own entry.

```rust
use vfsi_core::{api::TreeBuildMode, VfsiExt, VResult};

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

Support depends on the backend. See the [tree guide](https://github.com/vmingchen/vnfs/blob/main/crates/vnfs/src/guides/create_tree.md)
for links, permissions, streaming, per-entry results and backend requirements.
