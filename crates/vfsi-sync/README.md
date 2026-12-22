# vfsi-sync

Use `vfsi-sync` to give a filesystem backend a synchronous Rust API.
Wrap the backend in `FsClient` to manage open handles, list directories,
and read or write multiple files in one call. You can supply your own
backend or use an existing one.

[API documentation](https://docs.rs/vfsi-sync/) · [Source](https://github.com/vmingchen/vnfs/tree/main/crates/vfsi-sync)

## Create a directory tree

Use `tree_writer` for a sequence of files or a large input stream. It keeps
entry names for duplicate detection and writes each chunk directly to the
open file. Call `finish` on each file to catch close errors.

```rust
use std::io::{self, Read};
use vfsi_sync::{TreeOptions, VfsiExt};

fn unpack(fs: &impl VfsiExt, mut input: impl Read) -> io::Result<()> {
    let options = TreeOptions::new().with_max_bytes(64 * 1024 * 1024);
    let mut tree = fs.tree_writer("out", options)?;
    tree.mkdir("empty")?;
    tree.write("docs/title", b"Report")?;
    let mut file = tree.create_file("docs/data.bin")?;
    io::copy(&mut input, &mut file)?;
    file.finish()?;
    tree.finish()
}
```

For in-memory data, pass a slice of `TreeEntry::file` and `TreeEntry::dir` values to `create_tree` or `create_tree_each` on the same client.

Choose a private, stable destination. Use relative entry names such as
`docs/data.bin` with no trailing slash, dot components, or drive prefix.
Existing files are never replaced. Directory checks cannot prevent concurrent
link swaps. Validate untrusted archive names separately and enforce confinement
at the backend. Partial files may remain after errors.

## Wrap a local backend

```toml
[dependencies]
vfsi-sync = "0.8.4"
vfsi-posix = "0.8.4"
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
