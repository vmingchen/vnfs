# vfsi-smb

`vfsi-smb` connects directly to an SMB2 or SMB3 share using the Rust
`smb2` client. It combines related operations into SMB compound requests
and can send independent requests concurrently within a batch.

[API documentation](https://docs.rs/vfsi-smb/) · [Source](https://github.com/vmingchen/vnfs/tree/main/crates/vfsi-smb)

See the full client API for
[batch operations (VfsiExt)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.VfsiExt.html),
[low-level operations (Vfsi)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.Vfsi.html)
and [single-file helpers (ScalarExt)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.ScalarExt.html).

## List two directories in a share

```toml
[dependencies]
vfsi-smb = "0.8.6"
```

```rust,no_run
use vfsi_smb::{FsClient, SmbVecFs, VfsiExt};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let backend = SmbVecFs::connect(
        "files.example.com",
        "share",
        &std::env::var("SMB_USER")?,
        &std::env::var("SMB_PASSWORD")?,
        "",
    )?;
    let fs = FsClient::new(backend);
    for listing in fs.vlist(&["/reports", "/archive"])? {
        println!("{} has {} entries", listing.path.display(), listing.entries.len());
    }
    Ok(())
}
```

Replace the server and share names and set `SMB_USER` and `SMB_PASSWORD`.
The last argument is the domain. Connect directly to the destination share
because DFS referrals are unsupported.

Replace the sample paths with directories in your share. A single `vlist`
call returns one listing per directory in input order. Import `vfsi_smb::ScalarExt` for
single-path operations such as `list` and `read`.

This synchronous client owns a Tokio runtime. In an async application,
create, use, and drop the client inside a blocking worker such as
`tokio::task::spawn_blocking`. Dropping it in an async task can panic.

Enable the `server-copy` feature to let the server copy file data when
supported. The default build copies through the client.

## Creating a directory tree

Use `fs.tree_builder(root)` to queue directories, byte slices, readers,
copies and moves. Call `build()` once to create missing parents and batch
independent entries. For a new tree under an existing parent, select
`TreeCreateMode::Fresh`. It writes directly and can leave partial output.
Only destinations are relative to the root. Both `add_copy(destination, source)`
and `add_rename(destination, source)` require an unused name. Moves also
require no-replace rename support.

Use `VfsiExt::build_tree_with` for a batch or `VfsiExt::tree_writer` for
incremental input. Import `TreeEntry`, `TreeOptions` and `TreeCreateMode` from
`vfsi_smb::api`. This backend lacks the no-replace rename needed to publish
new files in merge modes and whole trees in atomic mode.

Use `Replace` only for a disposable destination. Opening the writer clears
an existing root immediately. A failure can leave a partial tree. Finish
each open file, then call `finish()` on the writer.

## Path and permission semantics

Paths must be valid UTF-8. Non-UTF-8 paths return `EILSEQ`. The server
controls access through its security descriptors. The reported modes
(`0666` for files and `0777` for directories) are synthetic and cannot
tell you whether the current user has write access.
