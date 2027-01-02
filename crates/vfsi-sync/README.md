# vfsi-sync

Use `vfsi-sync` to give a filesystem backend a synchronous Rust API.
Wrap the backend in `FsClient` to manage open handles, list directories,
and read or write multiple files in one call. You can supply your own
backend or use an existing one.

[API documentation](https://docs.rs/vfsi-sync/) · [Source](https://github.com/vmingchen/vnfs/tree/main/crates/vfsi-sync)

See the full client API for
[batch operations (VfsiExt)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.VfsiExt.html),
[low-level operations (Vfsi)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.Vfsi.html)
and [single-file helpers (ScalarExt)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.ScalarExt.html).

## Wrap a local backend

```toml
[dependencies]
vfsi-sync = "0.8.10"
vfsi-posix = "0.8.10"
```

```rust,no_run
use vfsi_sync::{FsClient, VfsiExt};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let backend = vfsi_posix::backend(".")?;
    let fs = FsClient::new(backend);
    for listing in fs.vlist(&["/src", "/tests"])? {
        println!("{} has {} entries", listing.path.display(), listing.entries.len());
    }
    Ok(())
}
```

Run this from a project containing `src` and `tests`. The backend holds
the project directory as `/`, so one call lists both directories in input
order. For ordinary process paths, use the standalone functions in [vfsi-posix](https://docs.rs/vfsi-posix/).

## Implementing a backend

Start with `backend::HandleBackend` for handle operations and
`backend::VectorBackend` for batched requests. The `backend::helpers` module
provides shared implementations. Enable `test-support` to reuse the backend
test utilities.

## Build a directory tree

Describe the layout once and let `TreeBuilder` create missing directories
and batch independent operations. Here, adding `docs/title` creates
`report/docs` automatically. Only the empty `images` directory needs its
own entry.

```rust
use vfsi_sync::{api::TreeBuildMode, VfsiExt, VResult};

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
