# Rust API architecture

The Rust-native VFSI application API is intentionally separated from backend
implementation contracts and the C ABI. Start with the
[crate README](../crates/vnfs/README.md) and [canonical examples](../crates/vnfs/examples).

## Application execution

### Option naming

Value-style options and resource/recovery policies use
`with_<property>(value)` for fluent setters and `<property>()` for existing
getters. For example, `ReadOptions::new().with_max_total_bytes(limit)` sets the
override, while `options.max_total_bytes()` returns it. `None` means inherit
the client's budget, not unlimited; `max_total_bytes_or(default)` resolves it.
This is a naming convention, not a change to defaults, zero-value rules,
resource limits, or packed layouts. Existing getters keep their return types.
Dedicated builders such as `OpenOptions` and `NfsBuilder` retain builder-style
names such as `.with_read(true)` and `.root("/export")`. Python keyword names are
unchanged.

### Referral support

Direct NFS and SMB clients do not follow referrals. SMB connection setup rejects
shares advertising DFS membership before file operations, and automatic DFS
resolution is disabled (there is no `dfs_enabled` option). Connect directly to
the destination server/share instead. A server merely advertising DFS capability
does not prevent access to its ordinary, non-DFS shares.

NFSv4 referrals are discovered lazily: `NFS4ERR_MOVED` (which can also indicate
filesystem migration) returns `ErrorKind::Unsupported` with a descriptive
message. SMB `STATUS_PATH_NOT_COVERED` errors receive the same classification.
Both retain the original protocol status. A vector outcome identifies its input
by position, and strict helpers attach that position to indexed errors.
These semantic errors do not authorize automatic replay.
Earlier operations or chunks may already have completed; a vector is not atomic.
Connect directly to the destination NFS server/export to access a referred tree.

### Application traits

`vfsi_core::api` owns `Vfsi`, `VfsiExt`, `ScalarExt`, `OpenedFile`, and their portable
requests, results, options, and traversal helpers. It depends on no backend,
RPC library, or async runtime. `vnfs` re-exports these same types; its concrete
NFS and mounted clients implement the core contract. `vfsi-sync` implements
that contract for its generic backend client and owns optimized execution
machinery. Application read/write types are under `vfsi_core::api`, separate
from the native backend operation types at the core crate root.

The prelude exports `Vfsi` for primitives and `VfsiExt` for batches and
traversals. Import `ScalarExt` explicitly for individual operations such as
`read`, `attrs`, and `list`. Both extensions are implemented for every `Vfsi`.
Generic code needs only a `Vfsi` bound.

| Inputs | Aggregate | One outcome per input |
| --- | --- | --- |
| Paths | `vread` | `vread_each` |
| Paths and shared options | `vread_with` | `vread_each_with` |
| Read descriptors and options | `vread_ops` | `vread_ops_each` |
| Open paths | `vopen` | `vopen_each` |
| Open paths with shared options | `vopen_with` | `vopen_each_with` |

Use `_each_with` when you need both per-input outcomes and shared options.

Concrete clients do not duplicate these helpers as inherent methods. Native
open and streaming execution hooks are private; directory collection uses the public page visitor. Method syntax
and explicit `VfsiExt` calls therefore share helper semantics, including error
indices, rather than selecting different implementations based on receiver type.

Choose the directory helper by the result you need. All of these share the
client's traversal limits unless you override them.

| Result | Helper |
| --- | --- |
| Immediate children of one directory | `list(path)` or `list_with(path, options)` |
| One shallow listing per root, all required | `vlist(paths)` or `vlist_with(paths, options)` |
| Independent shallow outcomes with selected fields | `vlist_each(paths, options)` |
| Recursive listings for one root | `tree(path)` or `tree_with(path, options)` |
| Recursive listings grouped by root | `vtree(paths)` or `vtree_with(paths, options)` |
| One page per directory with explicit cursors | `Vfsi::vlist_pages_each` |
| Bounded owned pages or borrowed entries | `walk_pages`, `walk_entries` |
| Events for one root, with optional sorting or pruning | `walk`, `walk_by`, `walk_with_errors` |
| Complete directory listings in depth-first order with custom sorting | `walk_ordered` |

`vlist_each` always returns shallow listings. Duplicate inputs get separate slots.
A failed root discards its partial pages. On `VfsiExt`, use
`with_fields(requested).with_required_fields(required)` to request both
sets and reject missing required metadata before delivering the affected page.
Use `.with_fields(requested).require_all()` on `AttrsOptions` or `ListDirOptions`
to require the full current selection, including implicit listing fields.
Raw `Vfsi` operations request the union and leave checks to `Attrs::require`.
Use `options.remaining_after(fs.limits(), pending_entries, pending_bytes)`
to reserve space for a traversal stack. Pass the original options each time.

Use `vattrs_nofollow` to inspect final symlinks in a batch. Combine
changes with `SetAttrs::new().permissions(mode).gid(group)` and pass them to
`set_attrs` or `vset_attrs`. Use `vset_attrs_ops` when changes differ.

`list_from_cursor(path, cursor, options)` returns a `CursorListing`. Pass
`None` to start. Use `take_cursor(path)` for a child, `into_entries()` to
release the cursors, or `into_entries_with_cursors()` to move each entry
and its optional cursor together, even after sorting.
If a child has no cursor, a fresh lookup can follow a replacement symlink.
Use `ListDirOptions::new().with_allow_symlink_components(false)` to reject it.

The hidden strict batch aliases have been removed. Use `vattrs` for
`getattrs_all` and `vcopy_with` for `copies_all`. Use `walk`, `walk_with_errors`, `walk_pages` and
`walk_entries` for the former `listdir`, `listdir_with_errors`,
`listdirs_all` and `visit_entries_with_options` respectively.

`Vfsi::vwalk_pages_each` handles both shallow and recursive visits through
`ListDirOptions`. Shallow is the default; `.with_recursive(true)` enables descent.
Depth 0 lists root children, and depth 1 also lists immediate subdirectories.
Recursive depth limits fail on deeper directories unless intentional truncation
is enabled. Callbacks receive owned `DirectoryListing` pages, including pages for empty
directories, run outside locks, and can cancel the entire vector. First pages
and continuation pages use vector waves; pages may interleave across roots.
Cancellation returns one outcome per root. Unfinished and unvisited roots are
`Stopped`, while known successes and failures are retained. A directory may
produce several pages, each with the same parent path. The visitor uses
bounded cohorts (up to 32 directories for NFS) and at most 128 delivered entries
per page, starting with one entry to preserve early cancellation. Fallback
backends consume one directory snapshot before starting another.
`VfsiExt::walk_entries` adapts pages to borrowed per-entry callbacks. Budgets are shared across roots; unspecified limits inherit the
client policy. Metadata selection is pushed into paged enumeration, without
per-entry stat requests. Recursive traversal does not follow entry symlinks.

Use `rename_with(source, destination, mode)` for a single conditional
rename and `vrename_with(pairs, mode)` to apply the same
`RenameMode` to several pairs.

Use `vremove(paths)` for nonrecursive removal. To choose a different
scope, pass a `RemoveMode` directly or use `RemoveOptions::new().with_mode(mode)`
to configure retries too. Use `remove_with(path, options)` for one input,
`vremove_with(paths, options)` for a single indexed error or
`vremove_each(paths, options)` to keep each outcome.

| Remove | One path | Batch mode |
| --- | --- | --- |
| File, symlink or empty directory | `remove` | `RemoveMode::Entry` |
| File or symlink | `remove_file` | `RemoveMode::File` |
| Empty directory | `remove_dir` | `RemoveMode::Directory` |
| Directory and descendants | `remove_tree` | `RemoveMode::Tree` |
| Mixed files, symlinks and trees | `remove_with` | `RemoveMode::EntryOrTree` |
| Descendants only | `empty_tree` | `RemoveMode::Contents` |

`remove(path)` submits one nonrecursive removal without a separate type check.
Use `remove_file` to reject directories or `remove_dir` to require an empty
directory. `vremove_tree` and `vempty_tree` require directory roots just like
their single-path counterparts. For mixed batches,
`EntryOrTree` also accepts files and symlinks. `Contents` rejects final symlinks.
An error can follow partial removal.

`Nfs`, `NfsFile`, `NfsDir`, and their borrowed vector requests are opaque
application handles. `Posix` provides the corresponding local/kernel-backed
handles. Clients do not dereference to backend owners, expose locks, accept raw
backends, or provide backend extraction. Builder operations return application
clients, not protocol implementations. Cloning remains cheap and shares the
connection; files retain their existing ownership, cleanup, and error semantics.

Custom backend implementers use `vfsi-sync` for `FsClient`, `OpenFile`,
`FsDir`, and `backend::{HandleBackend, VectorBackend}`, plus the corresponding
protocol crate. Construction/extraction of backend owners and protocol
conversion belong there, not on application handles, attributes, flags,
results, or errors. See [Backend implementation](BACKENDS.md) for execution
hooks and binding boundaries. The Rust API may change before 1.0.

## Application and backend boundary

### Namespace and route selection

Application paths are relative to the client's namespace root, including
paths beginning with `/`. For example, `NfsBuilder::root("/export/project")`
maps `/a` to the NFS-visible `/export/project/a`; `Posix::new("/work")`
maps `/a` to the host path `/work/a`. A mount-derived client rooted at
`/mnt/nfs/project` maps `/a` into that remote project directory. Namespace
rooting is not a race-resistant security sandbox.

`Auto` and mount-derived direct NFS connections are independent clients:
they neither share nor invalidate the kernel NFS client's caches. Mixing
direct and kernel accesses, including through aliases, can expose stale reads
or delayed writes. Use `Posix` when kernel cache coordination is required.

On Linux, `Nfs::from_mount(path)` constructs the same concrete `Nfs`
from an existing NFS-mounted directory. `NfsBuilder::from_mount(path)` supports
additional tuning. Shared discovery in `vfsi_nfs::mount` also serves nfs4fs's
`mount=` constructor and the existing `Auto` router. It selects the actual
covering mount ID, pins its TCP endpoint and root, verifies directory identity,
and faithfully reproduces supported AUTH_SYS credentials. Read-only mounts
reject mutations in the backend. Connection root, version, and authentication
cannot be overridden on a mount-derived builder. Ordinary TCP NFSv4.1/4.2
`sec=sys` mounts are supported; other security modes, bind-root mappings, and
roots containing nested mounts return an explicit error. Discovery adds no
per-operation mount lookups to the resulting direct NFS client.

`Auto` shares a filesystem client across equivalent endpoint/export/version/
credential mount aliases. Each opened `AutoFile` retains its selected client
and route. Cross-client link and rename return `EXDEV`; cross-client native
COPY returns unsupported so helpers can stream through the resolved clients.
Operations keep their selected route through execution. Unsupported mounts,
symlinks, and nested-mount tree roots can select the POSIX route during
initial discovery. A link or rename may use POSIX for both operands when
one requires kernel path resolution on their shared mount.

### Application contracts and backend types

`vnfs` exposes the application API through its `files`, `directory`, `nfs`,
`posix`, `uring`, and `mounted` modules, subject to the selected backend features. Native
`HandleBackend` and `VectorBackend` contracts, `FileOperand`, `Fd`, `VfAttrs`,
raw libc flags, and NFS protocol modules live in the corresponding `vfsi-*`
implementation crates; they are not republished by `vnfs`. Application code
can start with:

```rust
use vnfs::prelude::*;
```

Application-owned file handles never expose their backend descriptors. Vector
requests made through `Nfs` verify that every file belongs to that same
client, preventing accidental cross-session descriptor use.

`Nfs::builder(host)` returns an application `NfsBuilder`; `connect()` creates the
concrete `Nfs`. `NfsVecFs` and `NfsClientBuilder` remain in `vfsi-nfs`
for backend embedding. Configure access and creation flags with
`vnfs::files::OpenOptions`. The same value works for one file or several files
and can be reused with different clients. File handles expose lifecycle operations and
I/O runs through `Vfsi` vectors. Use `fs.std_io(&file)` for an explicit
`std::io::{Read, Write, Seek}` adapter with an independent cursor. Its concrete
type is private; use `Seek::stream_position` to query the cursor. Prepare
vector requests without issuing I/O using
`ReadOp::range(&file, offset, length)`, `ReadOp::into(&file, offset, &mut buffer)`,
and `WriteOp::at(&file, offset, data)`.

Pass arrays or vectors directly to `vread_ops`, `vread_ops_each`, `vwrite_ops`, and
`vwrite_ops_each`. Reads consume operations so they can fill borrowed mutable buffers
and also accept iterators. Writes borrow the payloads and also accept slices.
Pass `ops.as_slice()` to reuse a vector of write operations after the call.

`vread` and `vread_to_strings` retain opened file identities through EOF
and batch OPEN, READ, and CLOSE across paths.
`vwrite` batches OPEN, WRITE, and CLOSE. `vread` inherits a 16 MiB
aggregate allocation limit by default. `vclose` batches closes for
an owned collection or a mutable borrow. For example, pass `&mut files`
to keep handles for cleanup after an error.

Real application ports also need metadata-rich traversal and namespace
operations without constructing `VfAttrs` or calling backend traits directly.
`Attributes` selects only needed attributes; `Attrs` reports optional
fields such as size, permissions, allocated blocks, device ID, full mode,
and named-attribute presence as `Option`, so missing values are not confused
with zero. Use `attrs_with(path, fields)` to follow the final symlink,
`attrs_with(path, AttrsOptions::nofollow(fields))` for a no-follow query, and `vwalk_pages_each`
to visit pages for several directory operands, with
`ListDirOptions::with_recursive(true)` for bounded recursive trees. Use `VfsiExt::tree` or
`VfsiExt::vtree` when you need to keep the listings. `DirectoryListing`
carries paths and already-fetched entry metadata.

Use `replace` when readers must see either the old contents or the complete
new file. `vreplace` takes `(path, contents)` pairs and batches exclusive
creation, writing, optional sync, close and rename. Each destination changes
atomically. A batch can publish only some files if a rename fails.

The temporary files live alongside their destinations. Their names include
a timestamp, process ID where available, counter, random salt and input index.
Exclusive creation prevents a collision from overwriting an existing entry.
The parent directories must remain stable and trusted during the operation.

The new file requests mode `0o600` by default. Existing permissions and other
metadata are not copied. Use `vnfs::files::ReplaceOptions` with
`replace_with` or `vreplace_with` to set permissions,
request `SyncMode::All` before renaming, or disable overwrites on backends
supporting atomic no-replace. File sync does not sync the parent directory.
A lost rename reply can leave the outcome uncertain. Check destinations
before retrying. Cleanup of temporary files is best effort.

Use `vchmod` for permissions, `vchown` for ownership, and
`vtruncate` for file length. Each applies one change to multiple paths
or open handles. Paths follow the final symlink. With `vchown`, pass
`None` to leave the owner or group unchanged. Use `vset_attrs_ops` for
different changes per target. These helpers report the first error in input
order. Other changes may have succeeded, so use `vset_attrs_ops_each` when you need
each outcome.

Use `touch` for one existing file or `vtouch` for several. Both follow
symlinks and update only the modification time. Each batch uses one timestamp
from the client's clock. Missing files are left uncreated.

Use `copy` for one file or `vcopy` for independent `(source, destination)`
pairs. Both follow source symlinks by default. To recreate the links, pass
`CopyOptions::new().with_follow_source_symlinks(false)` to `copy_with`
or `vcopy_with`. For recursive copies, use `helpers::copy_tree`
for one tree or `helpers::copy_items` for mixed sources going into one directory.

`vcopy_each` and `vremove_each` retain input-positioned outcomes without imposing execution
order or promising transactionality.

### Build a directory tree

Use `fs.tree_builder("report")` to combine files, directories and copies.
Adding `docs/title` creates its parent under `report`. Pass the destination
first to `add_copy(destination, source)`. Only the destination is relative
to the tree root. Use `build_tree` for a complete manifest or
`build_tree_each` for one outcome per entry.

`add_file`, `add_copy` and `add_reader` defer work to `build()`.
`add_stream` and `add_writer` can start I/O immediately, so set the build
mode before adding entries. The default `MergeStrict` rejects existing files.
See the [build mode table](../crates/vnfs/src/guides/create_tree.md#choose-a-build-mode)
for conflict handling, atomicity and backend requirements.

### Reuse positional reads on Linux

Use the same cache client to open files and read ranges. Each open checks
access. A hit can avoid reading the same block from the source again.
Whole-file path reads and streams bypass the disk cache.

| Workload | Starting point |
| --- | --- |
| Immutable local dataset with stable file IDs | [vfsi-cache with vfsi-posix](../crates/vfsi-cache/README.md#read-an-immutable-dataset) and `Consistency::Immutable` |
| Direct NFS with changes between opens | [vfsi-nfs with the cache feature](../crates/vfsi-nfs/README.md#reuse-positional-reads-on-linux) and `Consistency::CloseToOpen` |
| One-pass scans or concurrent changes during an open | Start with uncached reads. Close-to-open validation does not provide a snapshot. |

The `cache` feature belongs to `vfsi-nfs`. The `vnfs` facade does not enable
a disk cache. Keep the cache directory private and separate from the dataset.

### Object IDs, open instances, and mount routes

An **object ID**, an **open instance**, and an **operation target** answer
different questions: which object is this, which open owns its state and
cleanup, and how should an operation address it?

The tables distinguish exact protocol mappings from analogies. GCS (Google
Cloud Storage) is a conceptual comparison: vNFS has no GCS backend, and its
numeric `FsObjId` does not encode a GCS resource key.

#### Object identity and attributes

Application imports are in `vnfs::directory`; native types are in `vfsi_core`.
`vnfs::directory::Attributes` is the application name for `AttrMask`.

| vNFS object or field | Meaning and scope | Linux equivalent | GCS equivalent / analogy | NFSv4 equivalent |
|---|---|---|---|---|
| `FsObjId`; `Attrs::fs_obj_id()` | `(fs_id: u128, file_id: u64)` identifies an underlying object within one backend/server identity namespace. Not an open instance or a content version. | `(st_dev, st_ino)`: filesystem/device plus inode number. | Closest version-qualified resource key: `(bucket, object name, generation)`. Unlike an inode ID, this selects a data version; there is no direct numeric mapping. | `(FATTR4_FSID, FATTR4_FILEID)` within the server namespace, not the opaque filehandle. |
| `fs_id`; `Attrs::fs_id()`; `AttrMask::FS_ID` | Filesystem component of the object ID. Not a mount ID or a special device's number. | `st_dev`, not `st_rdev`. | Bucket is the nearest namespace boundary, not a filesystem ID. | `FATTR4_FSID`; vNFS packs its major/minor components into `u128`. |
| `file_id`; `Attrs::file_id()` | File number, meaningful only with its filesystem and backend namespace. | `st_ino`. | No inode-number equivalent; object name identifies a resource within a bucket, with generation selecting a version. | `FATTR4_FILEID`. |
| `Attrs`; native `VfAttrs` | Returned metadata, including which requested fields are available. An attribute snapshot is not an owning handle. | Results of `stat`, `lstat`, or `fstat`. | Object metadata response. | Attributes returned by `GETATTR` or `READDIR`. |
| `Attrs::change_id()` | Optional change token, separate from object identity. | No universal portable inode change token. `ctime` is not an object ID. | `generation` identifies a data version; `metageneration` tracks metadata changes within that generation. Neither is an open handle. | `FATTR4_CHANGE`, not `FATTR4_FILEID`. |
| `Attrs::device_id()` | Device represented by a special file; not the filesystem containing it. | `st_rdev` for a block/character device. | No direct equivalent. | `FATTR4_RAWDEV`, not FSID. |

Linux field meanings are documented in
[inode(7)](https://man7.org/linux/man-pages/man7/inode.7.html).
The NFS mappings follow
[RFC 8881, section 5](https://www.rfc-editor.org/rfc/rfc8881.html#section-5).
GCS distinguishes [objects](https://docs.cloud.google.com/storage/docs/objects)
from their [generation and metageneration metadata](https://docs.cloud.google.com/storage/docs/metadata#generation-number).

#### Open instances, operands, and routing

Application code imports `OpenedFile`, `FsObjHandle`, and `Target` from `vnfs::files`, `OpenedDir`
from `vnfs::directory`, and concrete owned wrappers from the selected backend
module, such as `vnfs::nfs::NfsFile`. Native operands and protocol records
belong to backend implementation layers. Their inclusion in this reference
does not make them the preferred application API.

| vNFS type | Role and ownership | Linux equivalent | GCS equivalent / analogy | NFSv4 equivalent |
|---|---|---|---|---|
| `FsObjHandle` | Cloneable object reference scoped to its issuing client and clones. Has no cursor. | Pinned `O_PATH` descriptor on Linux. | Version-qualified key if supported by an adapter. | Opaque filehandle without OPEN state. |
| `OpenedFile`; `vfsi_sync::OpenFile<F>`; wrappers such as `NfsFile`, `PosixFile`, `UringFile`, `AutoFile` | Portable owned-open contract, generic implementation, and application wrappers. Own cleanup of one open instance. | An owning wrapper around an fd referencing an open file description (`struct file`). | Client-side reader/writer state; no general POSIX-style server OPEN descriptor. | Client-owned open resource backed by a filehandle and OPEN state. |
| `Fd` (`vfsi_core`) | Backend-assigned numeric file descriptor, represented as a C `int`. Scoped to its owning backend; the number does not own cleanup. | Numeric process fd is the nearest analogy, but a vNFS `Fd` is not necessarily an OS fd. | Client-side handle-table index, if an adapter provides one. | Client descriptor-table slot, not a wire field. |
| `Target<'a, F>` | Borrowed application operation target: a path, opened file, or object handle. Does not transfer cleanup ownership. | Path operand or borrowed fd. | Object resource key or borrowed client reader/writer. | Resolved to path lookup or the open instance's retained reference. |
| `FileOperand`; `FileOperand::Fd(fd)` (`vfsi_core`) | Native backend operand: path, object handle, numeric descriptor, or special directory target. Cloning it neither duplicates an open nor owns cleanup. | Path/fd/current-directory operand. | Resource key or client handle-table lookup. | Client resolves it to a protocol object reference and, when needed, open state. |
| `vfsi_nfs::client::NfsFh` | Opaque bytes addressing an NFS object independently of OPEN state. Cloning copies the reference, not an open. | Closest analogy is an exportfs filehandle, not an fd or inode number. | Version-qualified object resource key is the nearest analogy. | `nfs_fh4`, used by operations such as `PUTFH`. |
| Private `NfsOpenState` | Filehandle, `stateid4`, cursor, append policy, and optional retained open policy. Not a public portable identifier. | Backend bookkeeping around an open file description. | Client stream/upload bookkeeping; not an object generation. | OPEN state plus client bookkeeping. A stateid is not an object ID or a globally unique open-instance ID. |
| `vfsi_sync::backend::OpenObjectRef` | Borrowed scheduler grouping reference: `Id(FsObjId)` or `Opaque(&[u8])`. Describes object aliasing, not OPEN state. | Comparison of the opened objects' identities. | A canonical, version-qualified key could serve this role; no implementation exists here. | Complete FSID/FILEID or a suitable opaque filehandle reference; never a stateid. |
| `OpenedDir`; `vfsi_sync::FsDir<F>`; directory wrappers | Owned directory resource for handle-rooted operations; its saved pathname is diagnostic. | Owning directory fd. | No general POSIX directory-fd equivalent; a listing prefix is not an owned directory handle. | Retained directory filehandle/client resource, not regular-file OPEN state. |
| `AutoRoute`, `NfsMount`, `MountInfo`, `NfsMountSession` | Mount discovery and route/connection selection. Not an object's identity. | Mount ID and mount namespace select a path route. | Configured bucket/endpoint/prefix is the nearest routing analogy. | Server/export/session selection; server FSID is distinct from a Linux client mount ID. |

Linux distinguishes a descriptor from its
[open file description](https://man7.org/linux/man-pages/man2/open.2.html).
NFS separately defines [filehandles](https://www.rfc-editor.org/rfc/rfc8881.html#section-4)
and [stateids](https://www.rfc-editor.org/rfc/rfc8881.html#section-8.2).
The GCS open/descriptor entries are client-side analogies, not protocol mappings.

### Identity, ownership, and recovery

Request `Attributes::identity()` before comparing objects.
`Attrs::fs_obj_id()` returns `None` unless both components are available;
missing values are unknown, not zero. The local backend reports
`st_dev`/`st_ino`, and NFS reports FSID/FILEID. The current SMB backend cannot
supply the complete pair and returns no `FsObjId`.

Compare IDs only within a shared backend/server identity namespace. For paths
within one client/router, `Vfsi::same_object_namespace(left, right)` checks
this boundary; it is not an object-equality or existence check. It does not
establish comparability between arbitrary independent clients. Equal
`file_id` values alone prove nothing, and IDs can be reused after deletion.
`FsObjId` is not a permanent globally unique identifier. Linux's view of a
mounted NFS file and a direct NFS client's numeric IDs need not match.

Two independent opens of one object can have equal `FsObjId` values but
separate state and cleanup lifetimes. On Linux, `dup()` instead shares the
same open file description. Copying a vNFS `Fd` or `FileOperand` does not
perform a `dup()` or extend the owning handle's lifetime; descriptor slots
can be reused after close. An open resource is not a snapshot of its contents.

Owned-handle operations continue to address the opened resource after rename,
unlink, or path replacement; the saved path is diagnostic. NFS reconnect uses
batched `OPEN(CLAIM_FH)` on retained `NfsFh` references, with independent owners
for each open instance. Stale or expired references fail rather than reopen
a replacement pathname. Create/truncate effects are never replayed. A
mount-derived client also verifies its pinned remote root identity and
credentials, retaining read-only policy without rediscovering the kernel mount.

Python reader restoration is different: it creates a new open instance by
name after replacing a session. Metadata exposes optional `fs_id` alongside
`fileid`; restoration requires the complete pair and fails closed when either
is missing or the object differs. Rename/unlink can therefore make restoration
fail. Neither ctime nor a change token substitutes for this identity check.

For NFS, equal filehandles from one server identify the same object, but unequal
handles need not identify different objects. Scheduler grouping must establish
canonical identity or conservatively assume possible aliasing. Filehandles
can be persistent or volatile; neither a filehandle nor a stateid is a portable
open-instance identifier.

A GCS generation selects an object version; metageneration is meaningful only
with its corresponding generation. A future adapter must define its identity
semantics rather than hash a resource name into `file_id` and assume
collision-free identity. See GCS
[request preconditions](https://docs.cloud.google.com/storage/docs/request-preconditions).
Neither mount discovery nor object-ID equality adds cache coherence or
transactional guarantees.

Implementation references:

- [Core identities and native operands](../crates/vfsi-core/src/types.rs),
  [borrowed targets](../crates/vfsi-core/src/api/mod.rs), and
  [owned file/directory contracts](../crates/vfsi-core/src/api/handles.rs).
- [Sync owned resources](../crates/vfsi-sync/src/client/handles.rs) and
  [backend object-reference contract](../crates/vfsi-sync/src/backend/mod.rs).
- [NFS opaque filehandle](../crates/vfsi-nfs/src/client.rs),
  [open-state record](../crates/vfsi-nfs/src/nfs.rs), and
  [object grouping](../crates/vfsi-nfs/src/nfs/handle_backend.rs).

Implementation-specific layouts, allocation choices, and scheduling tradeoffs
are documented in [Rust performance notes](RUST_PERFORMANCE.md). They are not
portable API or ABI guarantees.

## Durability and failure rules

### Per-operation metadata results

`Vfsi::vfilesystem_stats_each` returns `EachResult<FilesystemStats>` and
`Vfsi::vattrs_each` returns `EachResult<Attrs>`. The call can fail before
dispatch. Once accepted, it returns one `OpResult` per input in input order.
A missing path or invalid handle does not suppress independent siblings.
Each `OpError` retains its cause and records whether the operation was
`NotAttempted`, `Failed`, or had an `Unknown` outcome.

`VfsiExt::vfilesystem_stats` and `VfsiExt::vattrs` collect all values or return the
first error in input order after execution finishes. Use the vector methods
when recovery depends on the other outcomes or completion information. For one
target, use `attrs` for file metadata or `filesystem_stats` for capacity and limits.

### Filesystem capacity and limits

`Vfsi::vfilesystem_stats_each` accepts paths and open handles. Paths follow the final symlink,
and handle queries retain object identity after a rename. `FilesystemStats`
reports total, free, and caller-available space and file counts, along with
limits and flags the backend can determine. Unknown fields are `None`. These
values describe the filesystem at query time. `ResourceLimits` controls the
client’s resource budgets separately.

The Linux local backend queries anchored descriptors with `fstatvfs` and
`fpathconf`. Byte counts use `f_frsize`. `file_size_bits` exposes POSIX
`_PC_FILESIZEBITS`, which describes the width of a file size rather than an
exact maximum. NFS batches GETATTR for the capacity and limit attributes and
respects the server’s returned attribute bitmap. Block sizes and mount flags
are generally unavailable on NFS. A client constructed from an explicit
read-only mount reports `read_only = Some(true)`. Auto dispatches queries
through their retained routes. Backends that lack this operation report an
unsupported error for nonempty requests.

### Per-input outcomes and strict conveniences

Methods ending in `_each` return `EachResult<T>`, equivalent to
`IoResult<Vec<OpResult<T>>>`. You get one owned value or `OpError` per
accepted input after dispatch. An outer standard error rejects the complete call
before dispatch and carries no input index. Ordinary item failures do not
suppress independent siblings. No operation promises atomicity or rollback.

Aggregate helpers return `VResult` and select one error. For whole-file
opens, use `vopen_each` to keep successful handles or `vopen` to require
every open to succeed. The same choice applies to descriptors.

```rust,no_run
use vnfs::{files::OpenOp, prelude::*};

fn open_group<C: Vfsi>(fs: &C, requests: &[OpenOp]) -> EachResult<C::File> {
    fs.vopen_ops_each(requests)
}
fn open_all<C: Vfsi>(fs: &C, requests: &[OpenOp]) -> VResult<Vec<C::File>> {
    fs.vopen_ops(requests)
}
```

On OPEN failure, the collector attempts cleanup of every confirmed successful
handle, including successes after a failed item on concurrent backends. It
selects the lowest request-position failure among reported outcomes, not the
first completion in wall-clock time. The original error remains primary when
cleanup fails; failed cleanup retains ownership for later draining. Cleanup
does not undo creation/truncation, and a lost reply can leave unconfirmed effects.

### Attribution and retry safety

The input position is the authoritative vector index. `OpError` owns an
index-free `std::io::Error`, completion certainty and optional confirmed progress.
Lossy multi-input helpers select the first failed slot in input order and return
`IndexedError`; its `index()` is `Some(n)` for a selected input or `None` for
unattributed rejection/malformed cardinality. `IndexedError` does not preserve
certainty or progress. Never interpret `None` as zero or as evidence that no
work occurred. Backend wire operation numbers,
split compounds, and chunk-local offsets must be translated to logical request
positions. An index does not describe completed bytes; a failure within one
request can follow successful chunks of that same request.

NFS COMPOUND executes operations in order and stops at its first failure.
Splitting one vector across compounds does not add rollback, and concurrent
backends may complete later requests before reporting a strict error. Mutations
need operation-specific reconciliation or established idempotence before retry;
status codes alone do not prove that nothing happened. Potentially mutating
opens such as exclusive creation are not blindly replayed after a lost reply.
Native partial outcomes and fault-testing requirements are described in the
[backend guide](BACKENDS.md#strict-results-and-resource-ownership).

### Durability and cleanup

The standard-I/O adapter's `flush` delegates to `vfsync_each` with `SyncMode::Data`;
scalar `sync_data` and `sync_all` select the corresponding mode. Current NFS
writes request `FILE_SYNC4`, so its synchronization hook validates the live
descriptor without issuing a separate COMMIT. SMB issues `FLUSH`; the local
backend calls the corresponding `std::fs::File` synchronization method.

A lost transport response leaves dispatched mutations indeterminate; they
are not replayed automatically.
`vnfs::IoError` is `std::io::Error`; `vnfs::IoResult<T>` is the corresponding
standard result. Match `kind()` for portable categories. Use
`vnfs::error::native_status(&error)` for an optional typed errno/NFS/SMB status
and `transport_kind(&error)` for known transport provenance. A local timeout
alone does not imply an RPC failure. Native protocol codes are not OS errno.
Library-managed standard-error payloads and context contain no logical index.

Construct an actual OS error with `std::io::Error::from_raw_os_error(errno)`, a
category-only error with `std::io::Error::from(ErrorKind::Unsupported)`, or retain
an existing standard error by moving it. `raw_os_error()` may return `None` after
context wrapping; `native_status` recognizes library-owned wrappers. Unknown
foreign payloads remain valid errors without invented native facts. Diagnostics
and original sources remain available through Display/source; messages are not
parsed to classify failures. The C/Python adapters alone maintain historical
numeric encodings.

`std::io::Error`, `OpError`, and `IndexedError` are not `Clone`/`Eq`. Move causes
with `into_cause()` or move all fields with `into_parts()`. `IndexedError` has no
implicit conversion to `std::io::Error`: deliberately discard helper attribution
with `IndexedError::into_cause` only when the caller needs a scalar error.
Applications needing all input outcomes or progress should keep `EachResult`.

Prefer `try_close()` and `vclose_each(&mut files)` when cleanup errors matter.
The vector returns one outcome per input and retires every confirmed success,
including siblings after a failure. `vclose(&mut files)` selects the
first error in input order and preserves that cleanup bookkeeping.
Unsuccessful inputs retain local cleanup ownership. After an ambiguous reply,
use the retained handle for cleanup only. A successful retry can retire the
local handle after cleanup transfers to the backend for session teardown.
Consuming `close` and `vclose` perform best-effort cleanup on error.
`Drop` queues cleanup while a client remains alive. Use `drain_cleanup` to
observe queued failures; final-owner teardown remains synchronous.

Scalar client/file methods return standard I/O errors. The standard-I/O adapter
reports a failed read immediately. After a write acknowledges bytes and then
fails, the adapter saves the cause to report before further I/O.

The asynchronous facet is deliberately deferred to a separate future crate;
the synchronous core does not depend on Tokio.

## Resource-bounded reads

Use `VfsiExt::vread` for bytes or `VfsiExt::vread_to_strings` for UTF-8
text. Both return complete files in input order. Invalid UTF-8 fails the
text batch with `InvalidData`, the file index, and the path. Use
`Vfsi::vread_ops_each` with `ReadOp::whole` to keep per-file outcomes or combine
whole files and ranges. All three use the same vectorized read path.

These methods and `ScalarExt::read_to_string` inherit a 16 MiB client budget
by default. To change the limit for one call, pass a `NonZeroUsize` to
`ReadOptions::with_max_total_bytes`. Pass the resulting options to
`vread_ops_each`, `vread_with`, `read_to_string_with`, or
`vread_to_strings_with`.

Native backend whole-file collection uses
the separate `ReadAllOptions` type on `VectorBackend::vread_all_with_options_impl`.
`ResourceLimits` sets client defaults through `NfsBuilder::limits`,
`Nfs::with_limits`, or `Auto::with_limits`. Existing clones retain their
configured policy. Scalar and vector whole-file reads share the optimized
backend path. `vread_ops_each` with `ReadOp::into` reports byte counts, offsets and EOF,
with no owned data in those results, and also enforces the aggregate policy
because a backend may use an owned-buffer fallback. The same `ReadOptions`
selects an explicit per-call buffer budget. `Auto`
updates cached connection policies when its limits change and uses its current
policy even for previously opened handles. `Auto` traversal quotas count paths
after translation into the public namespace, including mount prefixes.

`vread_ops_each` range requests are bounded by their caller-supplied lengths and the
aggregate budget. Applications processing larger or untrusted files can use
`ScalarExt::stream` for one file, `VfsiExt::vstream` for several, or
`Vfsi::vstream_each` for per-file outcomes. Scalar callbacks take `|chunk|`
and vector callbacks take `|index, chunk|`. Both receive a borrowed
`StreamChunk`. Process `chunk.data` at `chunk.offset` before checking
`chunk.eof`. An empty EOF chunk is possible even for nonempty files.
Check the returned outcome for errors during delivery or close.

Other options include
`fs.std_io(&file)` and repeated positional vectors. The adapter uses singleton `vread_ops_each`, `vwrite_ops_each`, `vattrs_each`,
and `vfsync_each` calls against the retained handle; rename does not redirect it.
Each adapter has an independent cursor. Its `read_to_end` and `read_to_string`
limit newly collected bytes to the client's read budget. On overflow,
`read_to_end` retains the appended bytes. `read_to_string` appends the collected
prefix if it is valid UTF-8, and returns the overflow error in either case.
A failed read leaves the cursor at that read's starting position. Earlier
successful reads, including a one-byte overflow probe, advance the cursor. These limits bound logical payloads,
not process RSS or collection performed by arbitrary standard-I/O wrappers.

Directory operations share the same default metadata selection, with or without
explicit default options: mode, size, link count, file ID, and filesystem ID.
Select UID/GID, timestamps, change IDs, or other additional fields explicitly
with ListDirOptions::with_fields to request their backend and decoding work.

Allocating directory APIs are bounded for the same reason. `ScalarExt::list`
uses finite entry and combined-path-byte defaults; `list_with` and
`ListDirOptions` select tighter limits or explicitly opt into unlimited
collection. `vlist_with` applies these limits across the entire
returned vector. Use `tree(root)` to collect a directory and its descendants
with the default depth limit. `vtree(roots)` returns one group of listings
per root in input order. Both `tree_with` and `vtree_with`
enable recursion automatically and preserve the other traversal settings.

NFS multi-directory listing delivers each bounded READDIR page before requesting
continuation pages, so early-stop callbacks can finish after one page.
Use `walk` with `WalkOptions::shallow()` for immediate children or
`WalkOptions::tree()` for descendants. The callback receives a `WalkEvent`
and returns a `WalkControl`. To reuse an existing listing policy, pass
`ListDirOptions` directly or wrap it in `WalkOptions::new(listing_options)`.
Add `.with_enter_leave(true)` for lifecycle events or `.with_sort_by_name(true)`
for sorted siblings. Both modes retain bounded directory buffers. The default entry-only
mode stays paged and retains native anchored child cursors and batching.
Return `SkipSubtree` on a directory entry or `Enter` to prevent descent.
Use `with_include_root(true)` for root-inclusive depth-first order,
`with_contents_first(true)` for postorder, and `walk_by` for a custom comparator.
`with_min_depth` filters events and `with_max_entry_depth` stops descent at
an inclusive boundary. Both use root depth zero. A separate `with_max_depth`
budget can still fail the walk.

Root and descendant links are independent opt-ins through
`with_follow_root_links` and `with_follow_links`. Following links can leave
the starting tree. The latter requires filesystem and file IDs for directories.
`with_same_file_system(true)` prunes directories with a different filesystem
ID. `with_max_open` bounds retained child cursors, so some paths may need
reopening after rename. See [the walkdir comparison](../benchmarks/walk/README.md).

For pruning with native recursive sibling batching, return
`ListDirControl::Prune(paths)` from `Vfsi::vwalk_pages_each`. Each path must be a
directory entry in the current page; admission happens before descendant I/O.
This separates admission from presentation, so applications can reduce totals
in post-order without speculative reads of excluded directories. Ordinary
`ControlFlow<()>` page callbacks continue to work.

`walk_ordered` enables recursion automatically, with a comparator for
sibling order and a predicate for choosing which directories to visit.
It delivers a complete listing per directory. For individual events, `walk`
lets you stop or prune a subtree. Use `ListDirOptions` for raw pages. The collecting
helpers also accept a bare `Attributes` mask. All `list` helpers stay shallow,
including `list_from_cursor`. The `tree`
helpers and `walk_ordered` always recurse within the configured limits.
Other walks honor the recursion flag.
`vattrs_each` accepts paths and retained handles through `AsTarget`, including
mixed vectors of `Target::path(...)`, `Target::opened(...)`, and `Target::handle(...)`. Handle queries
retain object identity; unsupported backends return an error instead of
resolving the original path. `vfsync_each` batches retained handles with
`SyncMode::Data` or `SyncMode::All`; scalar `sync_data` and `sync_all` delegate
to it. Ownership queries must explicitly request `Attributes::UID` and
`Attributes::GID`.
The application visitor starts with one entry, then delivers at most 128 entries per page
and releases its backend lock before invoking the application callback, which
may safely reenter the same client or drop its files. NFS retains a resolved
directory handle and READDIR continuation; the local backend retains its
directory iterator. Other backends take one bounded listing snapshot rather
than re-enumerating for each page. Directory mutation during iteration does
not provide a snapshot and can invalidate continuation or change which entries
are observed.
Directory visitors return `TraversalCompletion::Complete` on exhaustion and
`Stopped` when their callback returns `ControlFlow::Break(())`, even for the
last entry. `ControlFlow::Continue(())` requests another entry; callback
errors propagate. This replaces the previous boolean directory callbacks.

Synchronization returns `EachResult<()>`. A rejected or closed handle does
not suppress valid siblings. Known failures, uncertain replies and unattempted
inputs remain distinct; successful synchronization of another input is retained.
`VfsiExt::vfsync` selects one error only after the vector finishes.
The existing singular `sync_data` and `sync_all` conveniences delegate to
that vector engine.

Use `ensure_empty_tree` to create a missing directory or recursively empty
an existing one. Its parent must exist. Files and final symlinks are rejected.

Use `remove_tree_with` and `empty_tree_with` to customize
removal. `RemoveOptions::with_parallelism` sets an upper bound on concurrent
POSIX workers (default one, maximum 32) or sibling READDIRs in an NFS compound
(default and maximum eight). Passing one disables sibling read-ahead.
NFS also supports a batch size, retry limit and continuation policy.
See the [NFS comparison](../benchmarks/remove-tree/README.md).
By default, an entry error stops further work within that root once submitted
work finishes. Independent roots can still succeed. Backends using the generic
remover reject non-default options.

Path calls resolve the current name. Use trusted ancestors because a rename
can redirect removal even after a type check. To empty previously opened
directories, pass handles from `Vfsi::vopen_dirs_each` to
`Vfsi::vempty_open_dirs_each`. Each directory has its own outcome.
POSIX and NFS retain the opened directory across renames. A path-only backend
can return `Unsupported`.

The NFS path remover holds resolved directory filehandles for the call;
the scalar extension does not collect directory contents itself.
Each NFS READDIR page is limited to 32 KiB. After removing entries, the
client scans again from the beginning if it kept the directory root or used
multiple pages. For a single-page directory scheduled for deletion, the final
REMOVE checks that it is empty. If a server invalidates a continuation cookie
after a mutation in the same pass, the client restarts the scan.

The SMB backend exposes `SmbConnectOptions` through
`SmbVecFs::connect_with_options`. Connect setup and ordinary requests have
separate deadlines; the request deadline is also applied to sends, response
waiting, and SMB credit acquisition.

Metadata queries use `AttrsOptions::with_follow_final_symlink` to control the
last component. Ancestors retain ordinary resolution.

Both `VectorBackend::listdir_page_impl` and `VectorBackend::vlistdir_pages_impl`
take `vfsi_sync::backend::DirectorySymlinkPolicy`. The vector default forwards
the policy to the single-directory hook for each input.

| Policy | Ancestor symlinks | Final symlink |
| --- | --- | --- |
| `Follow` | Follow | Follow |
| `FollowParents` | Follow | Reject |
| `NoFollow` | Reject | Reject |

Use `ListDirOptions::with_allow_symlink_components(false)` to require
`NoFollow`. Recursive listings that allow ancestor symlinks use `FollowParents`
for the root. A retained cursor continues on its original directory.
SMB and the whole-listing fallback return `Unsupported` for fresh opens
that require either no-follow guarantee.

Backend authors can use `copy_tree_batches_with` to copy contiguous batches
of files during paged traversal. Use `copy_tree_batches_with_pages` for a
custom page reader. A failed copy batch is never replayed.

## Lifecycle and read results

File and directory Drop queues cleanup without acquiring the backend mutex or
issuing RPCs while a client remains alive. Later operations drain the queue;
`client.drain_cleanup()` explicitly reports failures and retains failed targets.
Use `try_close`/`vclose_each` to observe close failures immediately. Dropping the
final backend owner still performs synchronous teardown and can wait on request
timeouts; this is not a cancellation mechanism.

Lifecycle observers are delivered after the backend lock is released. They may
reenter the client. Keep callbacks short and avoid strong observer/client cycles.

`Vfsi::vread_ops_each` returns `EachResult<ReadOutput>`: an outer rejection before
input dispatch, or one independent outcome per input. Successful siblings remain
available when another read fails. A read's slot identifies its input.
The error carries its cause and failure state. A caller buffer is valid through
`bytes_read()` on success, and its contents are unspecified on failure.
The vector does not imply execution order.

`VfsiExt::vread_ops` is the explicit all-success convenience. It submits the
vector once, then selects the first failed input in input order and discards
other outcomes. Short reads remain short; the helper does
not provide stop-on-error, rollback or retry safety.

`ReadOutput` has private fields. Use `offset()`, `bytes_read()`, `eof()`, `data()`,
`is_buffered()`, and `into_data()`. Backend implementers construct owned results
with `ReadOutput::owned`, which derives the byte count, or use
`ReadOutput::buffered` for caller-owned storage. Results never retain buffer borrows.

## Port adapters and fallback

Keep command ordering, filters, prompts and output formatting in the application.
Use a command-scoped NFS mount session for discovery and path mapping; a
connection cache must also respect credentials, mount policy and root identity.
Use filesystem-scoped object IDs only within their backend/server namespace.

An adapter may return an unhandled result before submission, or discard buffered
read/listing results before delivering any of them and use the kernel path.
Once output, side-effectful callbacks or mutations have started, report the
error instead of replaying through another backend. An error index identifies
an operand; it does not prove a completed prefix or a safe suffix to retry.
In particular, batching removal requires preserving all per-operand diagnostics;
connection reuse alone does not justify changing that contract.

Required sparse attributes can be checked with Attrs::require before projecting
them into concrete application values. Preserve optional fields as absent rather
than inventing ownership, sizes or timestamps. Direct NFS and kernel accesses
retain separate caches; session reuse and staging do not establish coherence.

## Migrating existing applications

| Former type | Current type |
| --- | --- |
| `vnfs::Result<T>`, `vfsi_core::api::Result<T>`, `VfResult<T>` | `IoResult<T>` (an alias for `std::io::Result<T>`) |
| `vnfs::Error`, `vnfs::error::Error`, `vfsi_core::api::Error` | `IoError` (a re-export of `std::io::Error`) |
| `VfRes` | `IoResult<()>` |
| `BatchResult<T>` | `VResult<T>` |
| `VecResult<T>` | `EachResult<T>` |

With `use vnfs::prelude::*;`, the unqualified name `Result<T, E>` now refers to
Rust's standard result type. The error types and partial success behavior are unchanged.

Import `vnfs::prelude::*` for vector calls and traversal. Add
`use vnfs::ScalarExt;` only where you need single operations. Rename
`create_dir` to `mkdir` and shorten `_with_options` to `_with` on paired helpers.
Keep `tree`, `walk`, and `remove_tree` in the prelude.

| Former call | Current call |
| --- | --- |
| `vread_with_each`, `vopen_with_each` | `vread_each_with`, `vopen_each_with` |
| `Nfs::discover_mount(path)` | `vnfs::nfs::mount::NfsMount::discover(path)` on Linux |
| `vfsi_ioring::local()`, `vfsi_ioring::Local` | `vfsi_ioring::new()`, `vfsi_ioring::Client` |
| `read_files(paths)` | `vread(paths)` or `vread_each(paths)` to keep individual outcomes |
| `read_batch(ops, options)` | `vread_ops(ops, options)` |
| `vread(ops, options)` | `vread_ops_each(ops, options)` |
| `write_files`, `open_files`, `create_dirs` | `vwrite`, `vopen`, `vmkdir` |
| `vwrite`, `vopen`, `vmkdir`, `vsetattrs` | `vwrite_ops_each`, `vopen_ops_each`, `vmkdir_ops_each`, `vset_attrs_ops_each` |
| `attrs_targets`, `vgetattrs` | `vattrs`, `vattrs_each` |
| `list_dirs`, `list_dirs_each` | `vlist`, `vlist_each` |
| `vclose`, `vsymlink`, `vfsync` | Append `_each` to preserve the old error handling even where the call still compiles. |

Use typed flags such as `Capabilities::SERVER_COPY` and
`Capabilities::UNIX_SEMANTICS` in place of Rust’s `VF_CAP_*` constants.
Use `.contains(flag)` to test support and `flag.bits()` for a raw integer.
C and Python keep their existing names and bit values.

### Backend implementations

Replace the boolean argument of `listdir_page_impl` and `vlistdir_pages_impl`
with `DirectorySymlinkPolicy`. Move any `vlistdir_pages_with_policy_impl`
override to `vlistdir_pages_impl`. A backend that pages one directory at a
time can implement just `listdir_page_impl`. Preserve `FollowParents` as a
distinct policy when opening a new directory.

Replace `copy_tree_with` with `copy_tree_batches_with` and process the entire
slice of copy requests in each callback. To migrate `copy_tree_with_listdir`,
use `copy_tree_batches_with_pages` and return entries, a continuation cursor
and one optional child cursor per entry.

### Client construction

Replace `vnfs::nfs::NfsClient` with `vnfs::nfs::Nfs`, the client returned
by `Nfs::builder(...).connect()`. Replace any use of the old empty `Nfs` value or `Nfs::default()`
with a connected client. Clone the client to share its session. On Linux,
`session.paths()` borrows the same mapper used by `session.map` and
`session.map_many`.

Use `vattrs_with(paths, AttrsOptions::follow(fields))` or
`AttrsOptions::nofollow(fields)` to choose final symlink handling.
Strict batch helpers select the first error by input index. Keep the vector
methods when you need sibling outcomes or progress.

### Path and target arguments

`VfsiExt` and `Vfsi` use `impl Trait` for path, target and byte inputs.
Pass a slice such as `fs.vopen(&["a", "b"])`. For an empty batch,
give the slice a type, for example `let paths: &[&str] = &[];` followed by
`fs.vopen(paths)`. Remove explicit input types such as `::<&str>`
from method calls.

When implementing `Vfsi`, match the trait signature, including
`paths: &[impl AsRef<Path>]`. The callback result in `vwalk_pages_each` and
`walk_pages` still has a named type parameter `C` so callers can choose
any type that converts to `ListDirControl`.

### Shortcuts and explicit options

`open` and `vopen` open existing files for reading. `create` and `vcreate`
are shortcuts for `open_with` and `vopen_with` using `WRITE | CREATE_NEW`.
An existing name fails with `AlreadyExists` and keeps its contents. A failed
batch can still create files at other paths.

**Migration:** If you relied on the previous create-or-truncate behavior,
use explicit options. Omit `.with_create(true)` to require an existing file.

```rust
use vfsi_core::api::{OpenedFile, IndexedError, OpenOptions, ScalarExt, Vfsi, VfsiExt, VResult};

fn reset_outputs(fs: &impl Vfsi) -> VResult<()> {
    let options = OpenOptions::new()
        .with_write(true)
        .with_create(true)
        .with_truncate(true);
    let file = fs.open_with("output", options).map_err(IndexedError::unattributed)?;
    file.close().map_err(IndexedError::unattributed)?;
    let files = fs.vopen_with(&["a", "b"], options)?;
    fs.vclose(files)
}
```

Use `fs.vopen_with(paths, options)` for shared flags or `vopen_ops`
for per-file flags. Construct `options` with
`OpenOptions::new().with_read(true).with_write(true)` or
`OpenOptions::from_flags(flags)`. The `with_*` methods return a new value. Use `vmkdir(paths)` for independent
directories whose parents exist.

| Former call | Current call |
| --- | --- |
| `fs.open_options().read(true)` | `OpenOptions::new().with_read(true)` |
| `open_with(request)` or `open_op(request)` | `fs.open_with(path, OpenOptions::from_flags(flags).with_mode(mode))` |
| `options.open(path)` | `fs.open_with(path, options)` |
| `options.vopen(paths)` or `options.open_files(paths)` | `fs.vopen_with(paths, options)`. Use `Vfsi::vopen_ops_each(requests)` to keep individual outcomes. |
| `MkDirOp::new(path, mode)` | `CreateDirOp::new(path, mode)` |
| `read_dir_with_cursors` or `list_with_cursors` | `list_from_cursor` returns a `CursorListing`. Use `listing.entries` and `listing.take_cursor(path)` in place of the tuple. |
| `WalkOptions::recursive()` | `WalkOptions::tree()` |
| `walk_tree_ordered` | `walk_ordered` |
| `visit_entries` | `walk_entries` |
| `symlink_attrs(path)` | `attrs_nofollow(path)` |
| `symlink_attrs_with(path, fields)` | `attrs_with(path, AttrsOptions::nofollow(fields))` |
| `attrs_targets(targets, options)` | `vattrs_with(targets, options)` or `vattrs(targets)` for defaults |
| `remove_paths(paths, mode, options)` | `vremove_with(paths, options.with_mode(mode))` or `vremove(paths)` for ordinary nonrecursive removal |
| `vremove(paths, mode, options)` | `vremove_each(paths, mode)` or `vremove_each(paths, options.with_mode(mode))`. Implementations accept `impl Into<RemoveOptions>` and read `options.into().mode()`. |

### Multi-object method renames

The `v` prefix marks a vector. Use `_ops` for descriptors, `_with` for shared
options, and `_each` for per-input outcomes. Old calls to `vclose`, `vfsync`,
and `vsymlink` must switch to `vclose_each`, `vfsync_each`, and `vsymlink_each`
to preserve their result semantics even if the old code still compiles.

| Former `VfsiExt` method | Replacement |
| --- | --- |
| `attrs_batch` | `vattrs_with` or `vattrs` for defaults |
| `touch_files` | `vtouch` for paths, open files or both |
| `statfs` | `filesystem_stats` for the containing filesystem |
| `statfs_targets` or `statfs_batch` | `vfilesystem_stats` for paths, open files or both |
| `rename_batch(pairs, mode)` | `vrename_with(pairs, mode)`, or `vrename(pairs)` for ordinary replacement |
| `symlink_batch` | `vsymlink` |
| `hard_link_batch` | `vhard_link` |
| `read_link_batch` | `vread_link` |
| `sync_batch` | `vfsync` |
| `close_files_mut(&mut files)` | `vclose(&mut files)`. For owned iterators, specify `collect::<Vec<_>>()` when needed. |
| `close_batch(&mut files)` | `vclose(&mut files)` to retain failed handles, or `vclose(files)` to consume all handles |

### Streaming and listing renames

For per-input results, migrate `vstream`, `vlistdirs`, and `vlistdir_pages`
to `vstream_each`, `vwalk_pages_each`, and `vlist_pages_each`. Pass the page
size hint through `ListDirOptions::with_page_size`. The separate
`NfsReadPool::read_stream` method is unchanged.

| Former name | Current name |
| --- | --- |
| `read_stream` | `stream` |
| `read_stream_with_options` | `stream_with` |
| `stream_batch` | `vstream_with`, or `vstream` to use the client's chunk size |
| `read_dir` | `list` |
| `read_dir_with_options` | `list_with` |
| `read_dirs` | `vlist` |
| `read_dirs_batch` | `vlist_with` |
| `read_dirs_each` | `vlist_each` |
| `read_trees` | `vtree_with`, or `vtree` for client defaults |
| `visit_dir_pages` | `walk_pages` |
| `visit_dirs_ordered` | `walk_ordered` |
| `dir_pages_batch` | `Vfsi::vlist_pages_each` for manual pagination |

For manual pagination, import `Vfsi`. After the call succeeds, check each
directory's outcome. Successful pages keep their cursors even if another
directory fails. To enforce a metadata requirement, call
`entry.attrs().require(options.required_fields())?` on each entry before
using the page. `VfsiExt::walk_pages` handles pagination and required-field
checks automatically.

For the former hidden `read_dirs_with_options` helper, use
`vlist_with` for shallow listings and `vtree_with` for
recursive ones. Shallow results are flat, so `listings[i][0]` becomes `listings[i]`.
Recursive results remain grouped by root.

### Removal renames

The renamed methods keep their arguments. The new `remove(path)` accepts
files, symlinks and empty directories. Keep `remove_file` or `remove_dir`
when the type check matters.

| Former name | Current name |
| --- | --- |
| `RemoveMode::DirectoryTree` | `RemoveMode::Tree` (requires a directory) |
| `RemoveMode::Tree` | `RemoveMode::EntryOrTree` (also accepts files and symlinks) |
| `remove_dir_all` | `remove_tree` |
| `remove_dir_all_with_options` | `remove_tree_with` |
| `remove_dir_contents` | `empty_tree` |
| `remove_dir_contents_with_options` | `empty_tree_with` |
| `remove_batch` | `vremove_with` |
| `Vfsi::vremove_dir_contents` | `Vfsi::vempty_open_dirs_each` |
| `remove_contents_batch` | `Vfsi::vempty_open_dirs_each` with per-directory outcomes |

For open directories, import `Vfsi`. The outer `Result` reports a failure
of the call itself. To propagate the first directory error, check the
returned outcomes in order.

```rust
for outcome in fs.vempty_open_dirs_each(&handles, options)? {
    outcome?;
}
```

### Earlier renames

| Former name | Current name |
| --- | --- |
| `listdirs_all` | `walk_pages` |
| `listdir` | `walk` |
| `listdir_with_errors` | `walk_with_errors` |
| `visit_entries_with_options` | `walk_entries` |
| `getattrs_all` | `vattrs_with` |
| `setattrs_all` | `vset_attrs_ops` |
| `statfs_all` | `vfilesystem_stats` |
| `mkdirs_all` | `vmkdir_ops` |
| `copies_all` or `copy_batch` | `vcopy_with`, or `vcopy` with default options |
| `renames_all` | `vrename_with` |
| `removes_all` | `vremove_with` |
| `hardlinks_all` | `vhard_link` |
| `symlinks_all` | `vsymlink` |
| `readlinks_all` | `vread_link` |
| `streams_all` | `vstream_with` |
| `dir_pages_all` | `Vfsi::vlist_pages_each` with per-directory outcomes |
| `remove_contents_all` | `Vfsi::vempty_open_dirs_each` with per-directory outcomes |
