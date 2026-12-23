`vnfs` is a vectorized Rust client for NFSv4.1 and NFSv4.2. It reduces
network round trips by packing multiple filesystem operations into a single
NFS COMPOUND RPC. This is especially useful for reading many small files
or listing directories with metadata.

[GitHub repository](https://github.com/vmingchen/vnfs)

## Start here

Read two files from `/export/application` on an NFS server.

```no_run
use vnfs::nfs::Nfs;
use vnfs::VfsiExt;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let fs = Nfs::builder("nfs.example.com")
        .root("/export/application")
        .connect()?;

    let paths = ["/config.toml", "/defaults.toml"];
    let files = fs.vread(&paths)?;
    for (path, contents) in paths.iter().zip(files) {
        println!("{path}: {} bytes", contents.len());
    }
    Ok(())
}
```

`vread` returns the contents in the same order as the paths. Passing
both paths together lets the client batch work across files. Larger batches
can span several RPCs to respect the server's limits.

[`Nfs`](nfs::Nfs) connects directly to the server without a kernel mount.
Calls are synchronous. See the [installation instructions](https://github.com/vmingchen/vnfs/tree/main/crates/vnfs#try-it)
for build prerequisites.

## Choose the API by task

Use `vnfs::prelude::*` for vector calls and traversal. Pass several paths to
`vread` when you need every file, or use `vread_each` to keep successful reads
when another file is missing. For one file, import `vnfs::ScalarExt` explicitly
and call `read`. A single root can drive a whole traversal, so `tree`, `walk`,
`remove_tree`, and `empty_tree` are available through the prelude.

| Task | Multiple paths | One path |
| --- | --- | --- |
| [Read bytes](files/index.html#bulk-files) | [`vread`](VfsiExt::vread) | [`read`](ScalarExt::read) |
| Read UTF-8 text | [`vread_to_strings`](VfsiExt::vread_to_strings) | [`read_to_string`](ScalarExt::read_to_string) |
| Write directly to files | [`vwrite`](VfsiExt::vwrite) | [`write`](ScalarExt::write) |
| Publish each file by atomic rename | [`vreplace`](VfsiExt::vreplace) | [`replace`](ScalarExt::replace) |
| Read file attributes (`stat(2)`) | [`vattrs`](VfsiExt::vattrs) | [`attrs`](ScalarExt::attrs) |
| Inspect final symlinks without following them | [`vattrs_nofollow`](VfsiExt::vattrs_nofollow) | [`attrs_nofollow`](ScalarExt::attrs_nofollow) |
| Collect immediate children | [`vlist`](VfsiExt::vlist) | [`list`](ScalarExt::list) |
| Collect directory listings recursively | [`vtree`](VfsiExt::vtree) | [`tree`](VfsiExt::tree) |
| [Process directory entries or pages incrementally](directory/index.html#runnable-example) | [`walk_entries`](VfsiExt::walk_entries), [`walk_pages`](VfsiExt::walk_pages) | [`walk`](VfsiExt::walk) |
| Open files for reading | [`vopen`](VfsiExt::vopen) | [`open`](ScalarExt::open) |
| Create new files exclusively | [`vcreate`](VfsiExt::vcreate) | [`create`](ScalarExt::create) |
| [Process file contents in chunks](files/index.html#bounded-streaming) | [`vstream`](VfsiExt::vstream) | [`stream`](ScalarExt::stream) |
| Create directories | [`vmkdir`](VfsiExt::vmkdir) | [`mkdir`](ScalarExt::mkdir) |
| Copy file contents | [`vcopy`](VfsiExt::vcopy) | [`copy`](ScalarExt::copy) |
| Move or rename entries | [`vrename`](VfsiExt::vrename) | [`rename`](ScalarExt::rename) |
| Delete directory trees | [`vremove_tree`](VfsiExt::vremove_tree) | [`remove_tree`](VfsiExt::remove_tree) |
| Empty directories recursively | [`vempty_tree`](VfsiExt::vempty_tree) | [`empty_tree`](VfsiExt::empty_tree) |
| [Remove files or directories](nfs/index.html#recursive-removal-and-races) | [`vremove`](VfsiExt::vremove) | [`remove`](ScalarExt::remove) |
| Apply several metadata changes | [`vset_attrs`](VfsiExt::vset_attrs) | [`set_attrs`](ScalarExt::set_attrs) |
| Set modification time to now | [`vtouch`](VfsiExt::vtouch) | [`touch`](ScalarExt::touch) |
| Set file length | [`vtruncate`](VfsiExt::vtruncate) | [`truncate`](ScalarExt::truncate) |
| Change permissions | [`vchmod`](VfsiExt::vchmod) | [`chmod`](ScalarExt::chmod) |
| Change owner or group | [`vchown`](VfsiExt::vchown) | [`chown`](ScalarExt::chown) |
| Create symbolic links | [`vsymlink`](VfsiExt::vsymlink) | [`symlink`](ScalarExt::symlink) |
| Read symbolic link targets | [`vread_link`](VfsiExt::vread_link) | [`read_link`](ScalarExt::read_link) |
| Create hard links | [`vhard_link`](VfsiExt::vhard_link) | [`hard_link`](ScalarExt::hard_link) |
| Query filesystem capacity and limits | [`vfilesystem_stats`](VfsiExt::vfilesystem_stats) | [`filesystem_stats`](ScalarExt::filesystem_stats) |

### Create a directory tree

Use [`VfsiExt::build_tree`] to batch [`directory::TreeEntry`] values or
[`VfsiExt::tree_builder`] when entries arrive one at a time. Both create missing
parents. [Choose a publication mode](directory/index.html#creating-a-tree)
before writing. The default `MergeStrict` rejects conflicts. `MergeSkip` skips
existing regular files. Both publish completed writes and copies using
hard links on standard NFS when the export supports them.
`MergeReplace` atomically replaces individual files, including copies.
`MergeOverwrite` writes in place to preserve hard links and can leave partial data.
On direct NFS, start with [`VfsiExt::tree_builder`] and select
[`directory::TreeBuildMode::Fresh`] for an absent root under an existing parent.

### Reading method names

| Pattern | Meaning | Example |
| --- | --- | --- |
| `v` prefix | Submit several inputs together | `vread`, `vlist`, `vremove` |
| `_ops` | Supply individual operation descriptors | `vopen_ops` |
| `_with` | Choose shared options | `vcopy_with` |
| `_each` | Keep a result for every input | `vread_each`, `vread_ops_each` |

Use [`files::OpenOptions`] with [`ScalarExt::open_with`] for one path or
[`VfsiExt::vopen_with`] for several paths with shared flags.

[`attrs`](ScalarExt::attrs) follows the final symlink. Use
[`attrs_nofollow`](ScalarExt::attrs_nofollow) to inspect the link itself,
even when its target is missing.

Pass a field mask to [`ScalarExt::attrs_with`], [`ScalarExt::list_with`]
or [`VfsiExt::tree_with`] to select metadata. For example,
`fs.tree_with("/src", Attributes::SIZE)` requests sizes as part of the
listing. Use [`directory::SetAttrs`] to combine changes and [`files::Target`]
to mix paths and handles. Use [`VfsiExt::vset_attrs_ops`] when the changes
differ by target.

Use [`ScalarExt::rename_with`] with [`directory::RenameMode::NoReplace`]
to avoid overwriting an existing destination.

`vcopy` takes `(source, destination)` pairs. For a directory, use
[`helpers::copy_tree`] to copy the whole tree to an exact destination path.
Use [`helpers::copy_items`] to copy a mix of files and directories into one directory.

`remove` deletes a file, a symlink or an empty directory. For a nonempty
directory, [`remove_tree`](VfsiExt::remove_tree) deletes the whole tree and
[`empty_tree`](VfsiExt::empty_tree) deletes all descendants but keeps the root.
Both require directory roots. Use [`ensure_empty_tree`](VfsiExt::ensure_empty_tree)
to create the directory if missing or empty it if present. For mixed inputs pass [`directory::RemoveMode::EntryOrTree`]
to [`VfsiExt::vremove_with`]. This unlinks a final symlink without
descending into its target.

Start a recursive event walk with [`directory::WalkOptions::tree`].
Use [`VfsiExt::walk_by`] to order individual entries or
[`VfsiExt::walk_ordered`] to receive a sorted listing per directory.
For metadata queries and directory listings, call `require_all()` after
selecting fields if a missing field should fail the operation.

The prelude exports three result types.

| Return type | Example | What you get |
| --- | --- | --- |
| [`IoResult<T>`](IoResult) | `read` | A value or a standard I/O error. |
| [`VResult<T>`](VResult) | `vread` | The combined result or one error with the input index when known. |
| [`EachResult<T>`](EachResult) | `vread_each` | One outcome per input, or an I/O error if the call was rejected before dispatch. |

A batch can partially succeed. For example, [`vread_each`](VfsiExt::vread_each) keeps [per-file read
results](nfs/index.html#keep-per-file-read-results), and [`vstream_each`](Vfsi::vstream_each)
tracks [streaming progress per file](nfs/index.html#large-files-and-parallelism).
Use [`chunk.eof`](files::StreamChunk::eof) to finish processing each file
as soon as its last bytes arrive.

For [ranges on open handles](files/index.html#open-handles), use
[`VfsiExt::vread_ops`] and [`VfsiExt::vwrite_ops`].
To connect through a Linux NFS mount, use
[`Nfs::from_mount`](nfs/index.html#existing-mounts).

`use vnfs::prelude::*;` brings both traits into scope. Where their examples
import types from `vfsi_core::api`, you can use [`files`] for I/O requests
and options, [`directory`] for metadata and traversal, and [`error`] for errors.

## Working with batches

- By default, [`VfsiExt::vread`], [`VfsiExt::vread_to_strings`], and
  [`Vfsi::vread_ops_each`] can read up to 16 MiB per batch. [Set a different limit](nfs/index.html#bound-allocations)
  or [stream large files](nfs/index.html#large-files-and-parallelism).
- A batch can succeed in part. [`VfsiExt::vread`] returns
  one error if any read fails. [`VfsiExt::vread_each`] keeps the successful results.
  See [handling partial failures](nfs/index.html#failure-partial-progress-and-recovery)
  before retrying a write.
- Clones share a session. For parallel work, use
  [`nfs::NfsClientPool`] for independent batches or [`nfs::NfsReadPool`]
  for ranges of one large file.

The [`nfs`] guides cover [standard Rust I/O](nfs/index.html#standard-rust-io-and-handle-lifecycle),
[authentication](nfs/index.html#optional-kerberos-authentication), and
[working with existing mounts](nfs/index.html#existing-mounts).

## Cargo features

| Feature | Purpose |
| --- | --- |
| `nfs` (default) | Direct NFSv4 client |
| `server-copy` (default) | NFS server-side copy when supported |
| `auto` (default) | Linux mounted clients and conservative direct-NFS routing |
| `rpcsec-gss` | Optional Kerberos authentication or integrity protection |
| `posix` | Rooted kernel filesystem access through ordinary POSIX syscalls |
| `uring` | Rooted local filesystem access with batched Linux io_uring I/O |
| `test-faults` | Fault injection for tests, not normal application use |

For SMB, use the separate `vfsi-smb` library.
The public API is pre-1.0 and may change between releases.
