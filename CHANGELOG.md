# Changelog

This project follows [Semantic Versioning](https://semver.org/) for the
`nfs4fs` package. Rust crate and C ABI versions are tracked independently.

## Unreleased

- Opt into Rust read-ahead, header, byte-range, snapshot, block and listing
  caches on direct Linux NFS
  with `cache_engine="native"` and
  matching nfs4fs and vfsi-fsspec builds. Configure `cache_memory_bytes`
  and inspect `buffer_stats()`. Sparse reads now fetch only missing ranges
  when cached fragments can be safely reused. Native persistent blockcache
  reads and writes the same backing files and JSON index as the Python engine.

## 2027-01-02 — vnfs 0.0.61, VFSI 0.8.10, vfsi-cache 0.1.4, vfsi-seaweedfs 0.1.3, nfsv41-sys 0.1.33 and vfsi-c 0.3.45

- Add opt-in TRY_GROUP support for independent reads and metadata lookups
  on compatible NFSv4.2 servers. See [the wire contracts](docs/NFS_EXTENSIONS.md).
- Share mount-root discovery, path mapping and command diagnostics across
  application ports. Avoid a second lookup when indexing tree destinations.
- Validate required metadata and name lengths before publishing C directory
  snapshots. Initialize only active listing slots and retain C ABI v4.
- Update the SMB backend for smb2 0.45.

## 2026-12-28 — vnfs 0.0.60, VFSI 0.8.9, vfsi-cache 0.1.3, vfsi-seaweedfs 0.1.2, nfsv41-sys 0.1.32 and vfsi-c 0.3.44

- Bound traversal and file prefetch work, share backend selection across
  applications and support recursive inventory on SeaweedFS.
- C ABI v4 requires rebuilding consumers. Replace `vfsi_read_paths` and
  `vfsi_read_paths_with_limit` with `vfsi_vread_each`. Pass `SIZE_MAX`
  for unrestricted limits. Use the input index to recover the path and inspect
  per-file statuses. Replace `vfsi_nfs_open_mount(host, mount, out)` with
  `vfsi_nfs_open_mount_export(host, "/", mount, out)`. Use the ABI version
  and required function pointers in place of SDK feature macros.
  Replace `vfsi_dummy_open` and `vfsi_dummy_open_mount` with `vfsi_local_open`
  and `vfsi_local_open_mount`. Use `vfsi_vlist` for owned shallow listings
  and `vfsi_vvisit` for callbacks,
  selecting child cursors and object identities independently.

## 2026-12-27 — vnfs 0.0.59, VFSI 0.8.8, vfsi-cache 0.1.2, nfsv41-sys 0.1.31 and vfsi-c 0.3.43

- Add the experimental Linux SeaweedFS backend (`vfsi-seaweedfs` 0.1.1)
  and NFSv4.2 inter-server COPY with streaming fallback.
- Share stable filename sorting through `DirEntry::sort_by_file_name`
  and validate descendant paths without allocating display names through
  `OperandPaths::relative`. Stage buffered reads in one pass.
- Rename the Rust I/O error re-export to `IoError` alongside `IoResult`.
  Use typed `Capabilities` flags, `vread_each_with`, `vopen_each_with`,
  `Nfs`, `NfsMount::discover` and the Windows I/O Ring `Client` and `new()`.
  The [Rust migration guide](docs/RUST_API.md#migrating-existing-applications)
  lists the removed names. C and Python capability values are unchanged.
- Use `DirectorySymlinkPolicy` for both single-directory and vector paging
  hooks in `vfsi-sync`. Recursive copy helpers now take batched callbacks.

## 2026-12-25 — vnfs 0.0.58, VFSI 0.8.7, vfsi-cache 0.1.1, nfsv41-sys 0.1.30 and vfsi-c 0.3.42

- Preserve native errors during cached reads and reject ambiguous mutation
  results before publishing tree entries. Bound concurrent SMB path I/O
  and preserve the cursor on positioned writes.
- Add [vfsi-cache](crates/vfsi-cache/) for opt-in sparse read caching on
  Linux. Use immutable datasets with POSIX or close-to-open validation with
  direct NFS. The [nfs4fs adapter](adapters/nfs4fs/README.md) exposes cache
  configuration, counters and explicit eviction.
- Rename Rust `FileHandle` and `DirHandle` to `OpenedFile` and `OpenedDir`,
  and `Target::File` to `Target::Opened`. Replace `Target::file(&file)` with
  `Target::opened(&file)`. Use `Target::Handle` for a captured `FsObjHandle`
  from the same client. A handle can become stale.

- Add opt-in NFSv4.2 [RENAME2](docs/NFS_EXTENSIONS.md) to vfsi-nfs and
  vnfs-test-server. TreeBuilder can publish new roots atomically and exchange
  existing roots after checking their identity. Stored `RenameMode<'a>` values
  now carry a lifetime for borrowed destination guards.

- Support final file, directory and root metadata, symbolic links, hard links
  and native Unix names in TreeBuilder. Add copy_files_between for bounded
  transfers of regular files between two clients.

- Remove `TreeBuilder::add_rename` and `TreeEntry::rename`. Use `add_copy` or
  `TreeEntry::copy` to retain the source, or `VfsiExt::vrename` for separate moves.

- Publish completed `MergeStrict` and `MergeSkip` writes and copies on NFS
  exports supporting hard links.

- Rename Rust `TreeCreateMode` to `TreeBuildMode` and default `Merge` to
  `MergeStrict`. `MergeReplace` publishes by replacing rename. `MergeOverwrite`
  now truncates regular files in place, preserving hard links. `MergeSkip`
  leaves existing regular files untouched. These policies also apply to copies.

- Batch NFS tree copies and reuse exclusive destination opens for direct writes.

- Replace `tree_writer`, `TreeWriter` and `TreeFile` with
  `tree_builder(root).add_stream(path, reader).add_writer(path2, producer).build()`.
  Streams and producers run immediately. Use `status()` for early failure
  detection and `build()` to complete the tree. No explicit finish calls are needed.

## 2026-12-23 — vnfs 0.0.57, VFSI 0.8.6, nfsv41-sys 0.1.29 and vfsi-c 0.3.41

- Replace `helpers::TreeBuilder::new().create(fs, root)` with
  `fs.tree_builder(root).with_mode(TreeCreateMode::Fresh).build()`.
  Pass byte slices or vectors. Use unique relative names without dot
  components. Configure separate content and name budgets with `TreeOptions`.
- Rename `create_tree*` to `build_tree*`. Both the builder and batch API
  default to Merge. Use `tree_writer` for short-lived, sequential streams.
- Rename `vread_to_string` and `vread_to_string_with` to
  `vread_to_strings` and `vread_to_strings_with`.
- The C SDK retains ABI v3.

## 2026-12-22 — vnfs 0.0.56, VFSI 0.8.5, nfsv41-sys 0.1.28 and vfsi-c 0.3.40

- **Behavior change.** `create` and `vcreate` now fail if the destination
  exists. Use explicit open options to truncate an existing file.
- Use `create_tree` to batch directory and file creation or `tree_writer`
  for incremental input. Publication modes depend on backend rename support.
- Prefer `*_each_with` for per-input outcomes with shared options.
- The C SDK retains ABI v3.

## 2026-12-22 — nfs4fs 0.3.25

- Fix guarded creation of NFS copy destinations.
- Add opt-in metrics, diagnostics and the read-only `python -m nfs4fs doctor` check.
- Require vfsi-fsspec 0.1.24 or later in the 0.1 series.

## 2026-12-22 — vfsi-fsspec 0.1.24

- Add opt-in operation metrics and diagnostics for filesystem clients.
- Improve cache handling and cleanup of retired client pools.

## 2026-12-21 — vnfs 0.0.55, VFSI 0.8.4, vfsi-c 0.3.39 and nfsv41-sys 0.1.27

- **Breaking Rust API change.** Callbacks for `stream`, `vstream`, and
  `vstream_each` now receive a `StreamChunk`. Use its `offset`, `data`, and
  `eof` fields to process each file and detect its final chunk.

- **Breaking Rust API change.** Use standalone functions such as
  `vfsi_posix::vread` or `vfsi_posix::local()` for process paths. Create a
  reusable Linux ring with `vfsi_uring::new()`, `Options::build()` or
  `Options::build_with_telemetry()`. These replace the local `connect`
  functions. For the previous rooted behavior, use `vnfs::posix::Posix::new(root)`
  or `vnfs::uring::Uring::new(root)`.

- **Breaking Rust API change.** Rename `BatchResult` to `VResult` and `VecResult`
  to `EachResult`. Use `IoResult<T>` for `vnfs::Result<T>` and `VfResult<T>`,
  and `IoResult<()>` for `VfRes`. The prelude exports all three aliases.

## 2026-12-20 — vnfs 0.0.54, VFSI 0.8.3, vfsi-c 0.3.38 and nfsv41-sys 0.1.26

- **Breaking Rust API change.** Use `vread` for batches, `vread_each` for
  individual outcomes, and `vread_ops_each` for descriptor outcomes.
  Import `ScalarExt` explicitly for single-file operations. See the
  [migration guide](docs/RUST_API.md#migrating-existing-applications).
- Move the former `vlistdir_pages` page size argument to
  `ListDirOptions::with_page_size` for `vlist_pages_each`. Omit the hint for
  default batching. Native `walk_pages` and `vwalk_pages_each` also honor it
  on continuation requests.

## 2026-12-20 — vnfs 0.0.53, VFSI 0.8.2, vfsi-c 0.3.37 and nfsv41-sys 0.1.25

- Use each POSIX, io_uring, NFS or SMB backend as a single direct dependency.
  Each re-exports `Vfsi`, `VfsiExt`, `FsClient` and the portable `api` module.
- Preserve the original input index for failed NFS lookups and keep valid
  lookups batched. Reduce temporary allocations when paging directories.
- Improve local path handling and report malformed paths per input.
  The C ABI remains v3.

## 2026-12-20 — vnfs 0.0.52, VFSI 0.8.1, vfsi-c 0.3.36 and nfsv41-sys 0.1.24

- Reject empty paths before removal, rename and directory acquisition to avoid
  operating on the working directory. The C ABI remains v3.

- Add `VfsiExt::ensure_empty_tree`, POSIX directory handles for anchored removal,
  and `RemoveOptions::with_parallelism`. Batch NFS sibling directory reads
  and avoid redundant single-page scans when deleting directory trees.

- Extend `walk` with entry pruning, depth filters, postorder, optional link
  following, loop detection, filesystem boundaries and a retained cursor cap.
  Use `walk_by` for custom sibling ordering. Exhaustive matches must handle
  `WalkControl::SkipSiblings` and `WalkEvent` literals must set `path_is_symlink`.

- Pass arrays, vectors, or slices to `VfsiExt::write_batch` and `Vfsi::vwrite`.
  Implementers of `Vfsi` must update `vwrite` to accept
  `ops: impl AsRef<[WriteOp<'a, Self::File>]>` and use `ops.as_ref()` for the slice.
- Read multiple UTF-8 files in input order with `VfsiExt::read_to_strings` or
  set a shared byte budget with `read_to_strings_with_options`.

## 2026-12-19 — vnfs 0.0.51, VFSI 0.8.0, vfsi-c 0.3.35 and nfsv41-sys 0.1.23

The VFSI crates move to 0.8 for the breaking removal and traversal API changes. The C ABI remains v3.

- Rename the old mixed `RemoveMode::Tree` to `EntryOrTree` and the directory-only
  `DirectoryTree` to `Tree`. Pass a mode directly to `remove_with_options`,
  `remove_paths_with_options` or `vremove`. Backend implementations of `vremove`
  now take `impl Into<RemoveOptions>`.
- Combine metadata changes with `SetAttrs`, `set_attrs` and `set_attrs_targets`.
  Inspect multiple links with `attrs_nofollow_paths`.
- Pass field masks to listing and tree helpers. Use `WalkOptions::tree()` in
  place of `WalkOptions::recursive()` and `walk_ordered` in place of the
  deprecated `walk_tree_ordered`. Use `list_from_cursor` for a named
  `CursorListing` with optional child cursors.

## 2026-12-18 — vnfs 0.0.50, VFSI 0.7.0, vfsi-c 0.3.34 and nfsv41-sys 0.1.22

The VFSI crates move to 0.7 because the Rust API removes methods and adds
removal modes. The C ABI remains v3.

- Look up strict walk roots without listing siblings on POSIX and NFS.
- Finish recursive NFS removals in input order and scope retries to each root.
- Reject conflicting compound and operation statuses in NFS callback replies.

- Accept attribute masks directly in `attrs_with_options` and
  `attrs_targets_with_options`. Add `rename_with_options` for one pair.
- Replace `close_files_mut(&mut files)` with `close_files(&mut files)`.
  Passing an owned collection still consumes it.
- Keep all `list` helpers shallow even when given recursive options.
  Tree collectors always recurse. Walk callbacks retain their traversal settings.
- Avoid retrying existing ancestors in `create_dir_all` and reduce temporary
  allocations for single-path listings, writes and replacements.

- Rename `VfsiExt::symlink_attrs` to `attrs_nofollow` to match its `lstat(2)` behavior.
- Add `BatchResult<T>` for batches reporting one indexed error and
  `require_all()` for attribute queries and directory listings.
- Rename `walk_tree_ordered` to `walk_ordered`. Keep the old spelling for
  the pinned coreutils port and retire the deprecated 0.0.47 helpers.
- Add `remove_trees` and `empty_trees` for directory roots. New `RemoveMode`
  variants `File`, `Directory` and `DirectoryTree` require backend support.
  `Tree` continues to accept mixed roots.

- Add `VfsiExt::chmod_targets`, `chown_targets`, and `truncate_targets` to apply
  the same change to multiple paths or open files. Rename `touch_files` to
  `touch_targets` to reflect the same support for mixed targets.

## 2026-12-16 — vfsi-c 0.3.33 and vfsi-smb 0.6.0

The C SDK now uses VFSI 0.6.0 for NFS, SMB, and POSIX. The C ABI remains v3.

## 2026-12-16 — vnfs 0.0.49

This release includes vfsi-core, vfsi-sync, vfsi-posix, vfsi-nfs, and
vfsi-uring 0.6.0. The 0.6 series keeps the new POSIX backend types separate
from the 0.5 types required by vnfs 0.0.48.

- Require libntirpc-sys 0.3.9 for NFS and refresh Rust dependencies.
- Preserve per-operation errors in mixed batches and reuse parent path
  mappings for sibling paths when the final symlink is left unresolved.
- Rename `VfsiExt::statfs` and `statfs_targets` to `filesystem_stats` and
  `filesystem_stats_targets`. Use `attrs` for file metadata (`stat(2)`).
  The low-level `Vfsi::vstatfs` method is unchanged.
- Consolidated the local filesystem backend in `vfsi-posix`. Replace
  `vfsi-local` dependencies with `vfsi-posix` and use
  `vfsi_posix::PosixBackend` in place of `vfsi_local::LocalBackend`.
  The `vfsi_posix::connect` and `vfsi_posix::backend` functions, the
  `vnfs` feature `posix`, and `vnfs::posix::Posix` are unchanged.

## 2026-12-15 — vnfs 0.0.48

This patch release includes VFSI core and backends 0.5.9 and vfsi-c 0.3.32.
The Rust API is still evolving and includes breaking changes. The C ABI remains v3.

- Validate chunk offsets, sizes and completion reports before accepting stream
  results. Reduce read and write validation passes and skip unnecessary parent
  lookups when creating directories.
- Use kernel-assisted local file copies where supported on Linux. Keep
  positioned I/O as a fallback.
- Expose file type and directory completion constants in the C headers and
  check aggregate read limits before delivering data to C callbacks.

- `VfsiExt::read_to_string` and `read_to_string_with_options` now report
  invalid UTF-8 as `InvalidData`, matching `std::io::Read::read_to_string`.

- Remove `VfsiExt::open_dirs`. Use `Vfsi::vopen_dirs` and check each
  directory's result. To require all opens to succeed, collect the outcomes
  with `.into_iter().collect::<Result<Vec<_>, _>>()?`.

- Use argument-position `impl Trait` in `VfsiExt` and `Vfsi`. Update
  custom `Vfsi` implementations to match and move explicit input types
  from method calls to arguments, e.g. `fs.open_files(&[] as &[&str])`.

- Make `OpenOptions` a reusable, client-independent value. Replace
  `VfsiExt::open_options` and `open_op` with `open_with_options` and
  `open_files_with_options`. Use `OpenOptions::from_flags` for existing flags.

- Add `open_files`, `create_files` and `create_dirs`. Use `attrs_targets` and
  `remove_paths` for defaults or their `_with_options` variants for explicit
  policies. Move the `vremove` mode into `RemoveOptions`. Rename the open,
  directory cursor and entry helpers and `MkDirOp`. See the
  [migration table](docs/RUST_API.md#shortcuts-and-explicit-options).

- Add `VfsiExt::replace` and `replace_files` for atomic publication per file.
  Their `_with_options` variants accept `ReplaceOptions` for permissions,
  file synchronization and overwrite policy.

- Rename multi-object `VfsiExt` methods to `attrs_targets`, `statfs_targets`,
  `rename_paths_with_options`, `symlinks`, `hard_links`, `read_links`, `sync_files`
  and `close_files_mut`. Add `rename_paths` for ordinary replacement.
  See the [migration table](docs/RUST_API.md#multi-object-method-renames).

- Add `VfsiExt::touch` and `touch_files` to update modification times on
  existing files. A batch uses one client timestamp for all targets.
- Replace `VfsiExt::copy_batch(pairs, options)` with `copy_files_with_options(pairs, options)`.
  Use `copy_files(pairs)` for the default behavior of following source symlinks.

- Remove `VfsiExt::dir_pages_batch`. Use `Vfsi::vlistdir_pages` for manual
  pagination with individual results or `VfsiExt::walk_pages` for automatic
  pagination.
- Rename `VfsiExt::visit_dirs_ordered` to `walk_tree_ordered` and
  `Vfsi::vremove_dir_contents` to `vempty_trees`. Both operations are recursive.
- Add `VfsiExt::remove(path)` for files, symlinks and empty directories.
  Rename the recursive and batch helpers to `remove_tree`, `empty_tree`
  and `remove_paths`. For open directories, replace `remove_contents_batch`
  with `Vfsi::vempty_trees` and check each outcome.
  See the [removal migration table](docs/RUST_API.md#removal-renames).
- Rename the Rust `VfsiExt` streaming and directory helpers to `stream`,
  `stream_files`, `list`, `list_dirs`, `tree_dirs` and `walk_pages`.
  Use `tree` or `tree_with_options` to collect a single tree directly.
  See the [migration table](docs/RUST_API.md#streaming-and-listing-renames)
  for option variants and changes to shallow directory results.

## 2026-12-13 — vnfs 0.0.47

This release includes VFSI core and backends 0.5.8 and vfsi-c 0.3.31.
The C ABI remains v3.

- Simplify batch, traversal and mount APIs. Remove hidden forwarding aliases
  and share path mapping, operand display and directory cursor helpers across ports.
- Preserve independent results and stop callback delivery after a consumer
  requests it. Reject contradictory stream and directory outcomes.
- Reduce directory path copies and share NFS, SMB and C response handling.

## 2026-12-13 — Rust batch APIs and transfer reliability

This patch release includes vnfs 0.0.46, nfsv41-sys 0.1.21, VFSI core and
backends 0.5.7, and vfsi-c 0.3.30. The C ABI remains v3.

- Simplify the unstable Rust batch, traversal and NFS client APIs. See
  [the Rust API guide](docs/RUST_API.md) for updated call patterns.
- Preserve move sources on incomplete transfers and improve error context.
- Check NFS request budgets before dispatch and preserve the SMB cursor
  on empty writes.
- Reuse Auto connections across matching routes and credentials.

## 2026-12-12 — read failures, transfer safety, and NFS test coverage

Rust releases include vnfs 0.0.45, nfsv41-sys 0.1.20, the VFSI core and
backends 0.5.6, and vfsi-c 0.3.29. Python releases include nfs4fs 0.3.24,
vfsi-fsspec 0.1.23, vsmb 0.1.18, and vsmbfs 0.1.17. The C ABI remains v3.

- Keep short reads successful and return errors without partial data for
  failed vector reads.
- Preserve file identity across pooled NFS reads and split large reader
  batches to respect negotiated limits.
- Protect move sources after incomplete transfers and coordinate Python
  reader shutdown with prefetch and reconnects.
- Test NFS replay and recovery with a standalone fault-injection server.

## 2026-12-07 — documentation and native dependency refresh

Rust releases include vnfs 0.0.44, nfsv41-sys 0.1.19, the VFSI core and
backends 0.5.5, and vfsi-c 0.3.28. Python releases include nfs4fs 0.3.23,
vfsi-fsspec 0.1.22, vsmb 0.1.17, and vsmbfs 0.1.16. The C ABI remains v3.

- Use libntirpc-sys 0.3.7, which bounds incoming RPC record sizes.
- Showcase batched home-directory reads and record the current NFS du benchmark.
- Keep the Rust API and backend guides focused on the current interface.

## 2026-12-05 — transfer identity, recovery, and bounded traversal

Rust releases include vnfs 0.0.43, nfsv41-sys 0.1.18, the VFSI core and
backends 0.5.4, and vfsi-c 0.3.27. Python releases include nfs4fs 0.3.22,
vfsi-fsspec 0.1.21, vsmb 0.1.16, and vsmbfs 0.1.15. The C ABI remains v3.

- Bound NFS XDR bitmap processing and preserve confirmed progress on
  interrupted writes and server-side copies.
- Preserve directory intent in C path operations and keep no-follow
  traversal anchored. Verify NFS server identity during recovery.
- Protect mounted transfers from aliases, retain cleanup ownership after
  interruption, and batch persistent block-cache metadata updates.
- Add a selective Parquet benchmark for grouped NFS opens and projected reads.

## 2026-11-27 — copy safety and Python I/O contracts

Rust releases include vnfs 0.0.42, the VFSI backend and core crates 0.5.3,
and vfsi-c 0.3.26. Python releases include nfs4fs 0.3.21, vfsi-fsspec
0.1.20, vsmb 0.1.15, and vsmbfs 0.1.14. The C ABI remains v3.

- Keep no-follow copies anchored through source OPEN. Require writable NFS
  handles for size changes, and preserve SMB timestamps outside the update.
- Preserve indeterminate write outcomes without replay and report confirmed
  copy lengths, including short copies at EOF.
- Bound Python whole-file reads and streamed downloads, validate block-cache
  sizes before replacing generations, and preserve transaction writers on
  rejected nested transactions.

## 2026-11-22 — metadata acknowledgements and cache recovery

Rust releases: vnfs 0.0.41, vfsi-core and the sync, local, POSIX, io_uring,
NFS, and SMB crates 0.5.2, and vfsi-c 0.3.25. Python releases: nfs4fs
0.3.20, vfsi-fsspec 0.1.19, vsmb 0.1.14, and vsmbfs 0.1.13.
The C ABI remains v3.

- Verify NFS SETATTR acknowledgements and unstable server-side COPY writes.
  Keep combined local and SMB metadata updates on the same open object.
- Reject SMB copy aliases before writing, and invalidate directory listings
  across SMB pathname aliases.
- Recover persistent block caches with JSON metadata, preserve descriptor
  ownership during interrupted reads, and stream downloads that outgrow
  their batch budget.
- Keep rejected C vector slots unattempted and report indeterminate results
  after a submitted backend panics.

## 2026-11-20 — transfer safety and reader recovery

Rust releases: vnfs 0.0.40, vfsi-core and the sync, local, POSIX, io_uring,
NFS, and SMB crates 0.5.1, and vfsi-c 0.3.24. Python releases: nfs4fs
0.3.19, vfsi-fsspec 0.1.18, vsmb 0.1.13, and vsmbfs 0.1.12.
The C ABI remains v3. nfsv41-sys and libntirpc-sys retain their versions.

- Guard recursive transfers and file replacement across symlink ancestors,
  bind mounts, and NFS subtree aliases. Preserve skip behavior and reuse
  metadata for shared symlink ancestors.
- Verify retained reader identities when reconnecting and keep stale
  descriptor failures from retiring healthy siblings.
- Preserve C stat projection and validate SMB reply commands before
  applying operation-specific error handling.

## 2026-11-18 — pinned reads, recovery, and copy routing

Rust releases: vnfs 0.0.39; vfsi-core/vfsi-sync and the local, POSIX,
io_uring, NFS, and SMB backends 0.5.0; vfsi-c 0.3.23. Python releases:
nfs4fs 0.3.18, vfsi-fsspec 0.1.17, vsmb 0.1.12, and vsmbfs 0.1.11.
The C ABI remains v3. nfsv41-sys and libntirpc-sys keep their versions.

- Use the 0.5.x Rust dependency cohort together. The native directory visitor
  now distinguishes following parent components from following the final
  symlink. The 0.4.x cohort remains compatible with published 0.0.38 clients.
- Retain file identity and confirmed progress across path reads, grouped reads,
  and reconnects. Bound the number of open stream descriptors and preserve a
  healthy reader when a sibling cannot reopen.
- Keep copy results aligned with their input pairs and route Auto copies
  according to the source and destination symlink policies.
- Validate eager reader caches before mutating existing files. A grouped writer
  can still create a file for a later reader.
- Verify wheel layout, native dependencies, and the minimum supported Python
  engine in release CI.

## 2026-11-15 — buffered I/O and failure-boundary fixes

Rust releases: vnfs 0.0.38; vfsi-core/vfsi-sync and local/POSIX/io_uring/NFS/SMB
backends 0.4.0; vfsi-c 0.3.22. Python: nfs4fs 0.3.17, vfsi-fsspec 0.1.16,
vsmb 0.1.11 and vsmbfs 0.1.10. C ABI remains v3; nfsv41-sys and
libntirpc-sys retain their existing versions.

- Breaking Rust API: rename ReadResult/WriteResult payloads to
  ReadOutput/WriteOutput. Use the 0.4.x core/backend cohort together; the
  preliminary 0.3.1, vnfs 0.0.37 and vfsi-c 0.3.21 releases are superseded
  because their dependency ranges can break older Rust clients.
- Reject byte progress in metadata/statistics failures and preserve primary
  callback and transaction failures during cleanup.
- Protect configured NFS namespace roots from directory-entry mutations.
- Pin sparse persistent-cache reads to opened identities, retain bounded vector
  fetches, and support Unix filenames containing undecodable bytes.
- Prevent local staging failures from replaying buffered writes; preserve
  original input indices through preflight, recovery and mixed transfer cohorts.
- Honor bulk-transfer compression and file-open options while retaining vector
  fast paths for ordinary transfers and recursive traversal controls.
- Enforce cached traversal depth limits and closed-file/shutdown checks.
- Default local test runners to fast unit/fault coverage, preserving explicit
  full CI coverage and focused tests for other layers.

## 2026-11-15 — standard I/O error causes

Rust releases: vnfs 0.0.36; vfsi-core/vfsi-sync and local/POSIX/io_uring/NFS/SMB
backends 0.3.0; vfsi-c 0.3.20. Python: nfs4fs 0.3.16 and vsmb 0.1.10.
The unchanged nfsv41-sys and pure-Python helper packages retain their versions.
C ABI remains v3 with existing optional-symbol fallback.

- Breaking Rust API: replace VfError with owned std::io::Error. Keep independent
  per-input outcomes, certainty and confirmed progress in OpError; use IndexedError
  only for lossy multi-input helpers.
- Preserve arbitrary source ownership, native status and transport provenance
  without blanket error cloning. Preserve caller-selected ErrorKind when sharing
  recategorized native or shared payloads.
- Keep parallel descriptor batching and standard-I/O nonreplay behavior.
- Avoid dense local read staging and move single-chunk SMB response buffers.
  Integrated allocation/wire evidence and remaining timing costs are documented
  under docs/benchmarks/error-integration.
- Ports adopt the published standard-error API with explicit indexed-error
  extraction. The compatibility gate tests their updated committed source
  directly, without transitional source patches.

## 2026-11-14 — coordinated maintenance patches

Coordinated patches: vnfs 0.0.35; vfsi-nfs 0.2.4; vfsi-core/vfsi-sync,
local/POSIX/io_uring/SMB backends 0.2.2; nfsv41-sys 0.1.17; vfsi-c 0.3.19.
Python patches: nfs4fs 0.3.15, vfsi-fsspec 0.1.15, vsmb/vsmbfs 0.1.9.
C ABI remains v3.

- Retain Python parallel-open cleanup ownership across cancellation, failed
  submission, interrupted shutdown, and late worker completion.
- Reject recursive-copy destination aliases using filesystem object identities.
- Keep NFS hard-link and rename operands on their final directory-entry route;
  apply path symlink policies only to path-based attribute updates.
- Validate SMB response commands before accepting EOF, directory termination,
  optional-info fallback, or server-side COPY results.
- Harden pinned-port compatibility checks and adoption benchmark audit tooling.

## 2026-11-12 — coordinated maintenance patches

Coordinated patches: vnfs 0.0.34; vfsi-nfs 0.2.3; vfsi-core/vfsi-sync,
local/POSIX/io_uring/SMB backends 0.2.1; nfsv41-sys 0.1.16; vfsi-c 0.3.18.
Python patches: nfs4fs 0.3.14, vfsi-fsspec 0.1.14, vsmb/vsmbfs 0.1.8.
C ABI remains v3.

- Bound filtered-only READDIR continuations and iterative directory decoding;
  retain cookie verifiers and honor returned attribute masks.
- Preserve dependent cursor I/O ordering, recovery identities and cleanup
  ownership across independent vector outcomes.
- Expose optional C per-input read/write outcomes without extending ABI-v3
  attributes; validate directory names at the C boundary.
- Preserve Python per-file outcomes and acknowledged prefixes, harden buffered
  reads/writes and cache-lock cleanup, and correct vsmbfs build requirements.
- Improve POSIX read allocation and descriptor handling; expose io_uring
  poisoning and retained-resource diagnostics.
- Run all non-ignored backend library regressions in fixture-backed CI and local
  CI, with real server COPY tests isolated to COPY-enabled configurations.

## 2026-11-09 — independent vector outcomes

Published Rust release: vnfs 0.0.33, vfsi-nfs 0.2.2 and the remaining
vfsi-core/vfsi-sync/backend crates 0.2.0.
Published C SDK: vfsi-c 0.3.17, retaining ABI v3 and optional symbols.
Published Python patches: nfs4fs 0.3.13, vfsi-fsspec 0.1.13, vsmb/vsmbfs 0.1.7.

- Change every canonical Vfsi vector directly to VecResult, with one outcome
  per input and explicit failure certainty and acknowledged I/O progress.
  Update implementors to vfsi-* 0.2.0 together; older 0.1.x trait identities
  cannot be mixed with the new clients.
- Preserve backend concurrency and healthy siblings after ordinary failures;
  keep strict conveniences in VfsiExt without implicit mutation replay.
- Retain NFS OPEN cleanup identities and retire unaddressable client identities.
  Retain session-pinned SMB CLOSE ownership without replaying ambiguous closes.
- Acknowledge standard-I/O write prefixes without losing their pending error,
  and reject stale SMB descriptors before they can address a new session's IDs.
- Consume Python small-copy WRITE outcomes without replaying truncating suffixes;
  preserve confirmed SMB read prefixes instead of splicing an unverified
  replacement pathname after reconnect. Validate metadata before mutation and
  retain accurate submission certainty after local or session rejection.
- Preserve C ABI v3 and legacy Python return/exception conventions through
  deliberate compatibility adapters. Require vfsi-fsspec 0.1.13 for the new
  Python wheels and vsmb 0.1.7 for vsmbfs.
- Document the NFS GETFH wire-cost increase and paired local/NFS/SMB controls,
  including known timing/storage costs rather than claiming universal speedup.


## vnfs 0.0.31 (2026-11-08)

The matching C SDK, `vfsi-c 0.3.15`, updated its locked backend dependencies
to include `vfsi-core 0.1.20`. The public C API and ABI v3 remained unchanged.

- Add `helpers::copy_to_writers` to stream multiple sources into caller-owned
  writers, with ordered delivery by default and opt-in round-robin reads.
- Bound round-robin cohorts by the configured payload budget and at most 32
  open sources, retaining indexed errors and cleanup after partial failures.
- Reject singleton read replies that report more bytes than requested, including
  caller-provided buffers with spare aggregate read budget.

## vfsi-c 0.3.14 (2026-11-07)

The SDK bundled retained directory cursors, inline listing identities,
validated mount discovery, the optional-symbol loader, native POSIX field
projection, and the SDK installer. Existing ABI-v3 clients remained compatible.

## vnfs 0.0.29 (2026-11-07)

Supporting Rust releases: `vfsi-core 0.1.18`, `vfsi-sync 0.1.19`,
`vfsi-local 0.1.16`, and `vfsi-nfs 0.1.17`.

- Ship the current NFS session recovery, mount-policy validation, sparse
  attribute projection, and safe recursive-copy fixes with updated dependency
  minimums.
- Reduce repeated path mapping and NFS removal allocations, and preserve
  bounded directory paging and streaming callbacks outside backend locks.
- Add validated attribute requirements and reusable path helpers for application
  ports, plus reproducible directory-cohort, copy, allocation, and rsync
  benchmark evidence in the repository.

## SMB patch release (2026-11-03)

Rust: `vfsi-core 0.1.17`, `vfsi-sync 0.1.18`, and `vfsi-smb 0.1.15`.
Python: `vsmb 0.1.6` and `vsmbfs 0.1.6`.

- Include the current shared result-allocation and contiguous append-write fixes,
  plus the directory-pruning conformance and fault-injection support.
- Require `vsmb>=0.1.6` in `vsmbfs` so installations receive the updated backend.
- Upgrade the Rust and Python SMB backend to `smb2 0.39.0`, retaining disabled
  DFS referral following and classifying its new referral errors as unsupported.

## Coordinated Rust patch release (2026-11-01)

Rust: `nfsv41-sys 0.1.15`, `vfsi-core 0.1.16`, `vfsi-sync 0.1.17`,
`vfsi-local 0.1.15`, `vfsi-posix 0.1.6`, `vfsi-uring 0.1.6`,
`vfsi-nfs 0.1.16`, `vfsi-smb 0.1.14`, `vnfs 0.0.28`, and `vfsi-c 0.3.12`.

- Add page-level recursive directory pruning while retaining anchored child
  cursors, sibling batching, shared traversal budgets, and cancellation.
- Publish the supporting Rust/C dependency graph together; C ABI remains v3.
- Retain reproducible du traversal profiles, raw RPC captures, frozen-release
  comparisons, and regression tests for candidate builds and report sampling.
- Keep the vnfs 0.0.27 benchmark baseline and Python package versions unchanged.

## vfsi-c 0.3.11 — scoped object identity (2026-11-01)

- Add versioned `vfsi_object_id` scalar, descriptor, and vector queries with
  complete filesystem IDs and process-local namespace scope. Optional stat
  output comes from the same GETATTR response. Keep ABI v3 and the existing
  `vfsi_attrs` layout unchanged; identity exports remain optional to loaders.
- Cover hard-link/mount aliases, namespace collisions, malformed results, old
  ABI clients, and retained handles after rename and NFS reconnect.
- Advance required dependency floors to `vfsi-core 0.1.15`, `vfsi-sync 0.1.16`,
  `vfsi-local 0.1.14`, `vfsi-nfs 0.1.15`, and `vfsi-smb 0.1.13`. These include
  shared path/ADB helpers, bounded stream collection, and correct POSIX
  short-read EOF and write-stability reporting. Other package versions stay unchanged.

## Coordinated error-handling release (2026-10-28)

Rust: `vfsi-core 0.1.14`, `vfsi-sync 0.1.15`, `vfsi-local 0.1.13`,
`vfsi-posix 0.1.5`, `vfsi-uring 0.1.5`, `vfsi-nfs 0.1.14`,
`vfsi-smb 0.1.12`, `vnfs 0.0.27`, and `vfsi-c 0.3.10`.
Python: `vfsi-fsspec 0.1.12`, `nfs4fs 0.3.12`, `vsmb 0.1.5`,
and `vsmbfs 0.1.5`.

- Preserve SMB NTSTATUS and improve portable quota, stale-handle, busy, timeout,
  authentication, and malformed-response classification. Error categories never
  imply mutation replay safety.
- Replace Rust `Error::failure`/`Error::client` with explicit `errno`,
  `from_kind`, and source-preserving `from_io` constructors. Client-only errors
  no longer invent native status codes. Error/context storage shrinks from
  88 to 32 bytes on 64-bit Linux, keeping status-only errors allocation-free.
- Preserve native status/domain, request indices, and diagnostics in Python
  bulk exceptions. The private native error maps now contain exceptions rather
  than integers; fsspec continues accepting legacy/mock integer maps.
- Native Python timeout, authentication, and invalid-reply exceptions retain
  transport provenance for safe read recovery and write poisoning. C scalar
  errors use OS errno while structured C results retain native codes.
- Require `vfsi-fsspec>=0.1.12` in `nfs4fs` and `vsmbfs`, and
  `vsmb>=0.1.5` in `vsmbfs`. Publish the shared engine and native SMB package
  before their dependent adapters.

## Python SMB/shared-engine patch release (2026-10-25)

- Publish `vsmb 0.1.4` with SMB2 0.35 and its fixed constant-time signing
  dependency, plus the current native metadata and referral handling fixes.
- Publish the current shared fsspec engine as `vfsi-fsspec 0.1.11`.
- Publish `vsmbfs 0.1.4`, requiring `vsmb>=0.1.4,<0.2` and
  `vfsi-fsspec>=0.1.11,<0.2` so fresh installations use these releases.
- Advance the `nfs4fs` source dependency floor to the current shared engine;
  its published 0.3.11 artifacts are unchanged and are not republished.

## nfs4fs 0.3.11 (2026-10-25)

- Bundle `libntirpc-sys 0.3.3`, including its transport cleanup and
  RPCSEC_GSS deadlock/leak fixes, instead of the yanked 0.3.2 release.
- Keep the Python API and the `vfsi-fsspec>=0.1.10,<0.2` requirement unchanged.

## vnfs 0.0.26 (2026-10-25)

- Refresh dependency resolution and verify packaged NFS builds with
  `libntirpc-sys 0.3.3`, replacing the yanked 0.3.2 release.
- Update Cargo examples and the C adapter's vNFS dependency reference.
  Other Rust crate and Python package versions are unchanged.

## Coordinated patch release — vnfs 0.0.25 / nfs4fs 0.3.10 (2026-10-18)

- Publish Rust packages `vnfs 0.0.25`, `vfsi-core 0.1.13`,
  `vfsi-sync 0.1.14`, `vfsi-local 0.1.12`, `vfsi-posix 0.1.4`,
  `vfsi-uring 0.1.4`, `vfsi-nfs 0.1.13`, `vfsi-smb 0.1.11`,
  `nfsv41-sys 0.1.14`, and `vfsi-c 0.3.9`. Advance internal dependency
  minimums together; the external `libntirpc-sys` dependency remains at 0.3.2.
- Publish `nfs4fs 0.3.10` with a `vfsi-fsspec>=0.1.10,<0.2` requirement.
  The shared engine release includes copy-source classification and fail-closed
  destination identity checks. Bump the private native build helper to 0.1.5;
  the Python SMB distribution versions remain unchanged.
- Harden callback error provenance, directory traversal anchoring, descriptor
  cleanup, SMB copy/close behavior, and path timestamp updates. Preserve
  zero-byte transfer budgets for operations that do not read file contents.
- Reduce request projection and attribute allocation overhead; improve
  io_uring overlapping-write scheduling without quadratic dependency storage.
- Add opt-in, scoped NFS RPC telemetry and paired, reproducible benchmark
  tooling. Telemetry remains disabled by default.

## Coordinated patch release - 2026-10-18

- Rust: vnfs 0.0.24, vfsi-core 0.1.12, vfsi-sync 0.1.13,
  vfsi-local 0.1.11, vfsi-posix 0.1.3, vfsi-uring 0.1.3,
  vfsi-nfs 0.1.12, vfsi-smb 0.1.10, nfsv41-sys 0.1.13, and
  vfsi-c 0.3.8. Internal dependency floors advance together;
  the external libntirpc-sys dependency remains at 0.3.2.
- Python: nfs4fs 0.3.9 requires vfsi-fsspec 0.1.9. The private shared
  native build crate advances to 0.1.4; Python SMB distribution versions
  are unchanged.
- Pre-1.0 Rust API cleanup: owned handles use FileHandle, rename choices
  use RenameMode, positional writes use WriteOp::at, and errors are opaque
  with typed status and context accessors. Removed deprecated aliases;
  see docs/RUST_API.md for the current interface and migration notes.
- Compacted filesystem statistics, attributes, read results, and attribute
  update requests. OpenOp borrows paths until ownership is requested, and
  simple read cohorts avoid dispatcher/reordering allocations.
- Read budget overrides require NonZeroUsize. Traversal uses checked finite
  DepthLimit values or an explicitly unlimited limit; invalid Python/C depth
  settings fail before backend I/O.
- Directory operations share stat metadata defaults, distinguish final-symlink
  policies from directory-component policies, and reject unsupported presentation
  flags. Local Rust backends require an existing directory and preserve lookup
  errors. C smoke tests now create their fixtures explicitly.
- Updated PyO3 to 0.30.1, SMB2 to 0.30.0, Tokio to 1.53.3, and proptest to
  1.12.0, with regression coverage for SMB negotiation deadlines and metadata decoding.

## NFS and dependency patch release - 2026-10-17

- Rust: vnfs 0.0.23, vfsi-core 0.1.11, vfsi-sync 0.1.12,
  vfsi-local 0.1.10, vfsi-posix 0.1.2, vfsi-uring 0.1.2,
  vfsi-nfs 0.1.11, vfsi-smb 0.1.9, and nfsv41-sys 0.1.12.
  Dependency floors advance together. libntirpc-sys and C/Python SMB
  distribution versions are unchanged by this release.
- Python: nfs4fs 0.3.8 requires vfsi-fsspec 0.1.8; the private shared
  native build crate advances to 0.1.3.
- Hardened no-follow attribute updates, symlink-aware NFS traversal,
  local self-copy overlap checks, C vector result validation, and deferred
  descriptor cleanup. NFS symlink setattr continuation uses bounded stack space.
- SMB traversal and deletion no longer follow final reparse points. DFS shares
  are explicitly unsupported; NFSv4 referrals/migration and SMB path referrals
  retain protocol statuses and report clear unsupported errors, including Python.
- Renamed NFS authentication types to `Auth` and removed scalar retained-directory
  extension helpers in favor of path-based workflows.
- Refreshed Rust guides and object-reference documentation. Archive verification
  refreshes normalized source timestamps to avoid reusing stale same-version APIs.
- The separate Ganesha symlink-timestamp server fix is not bundled or deployed
  by these client releases; unsupported server behavior remains a live-test risk.

## C adapter patch release - 2026-10-17

- vfsi-c 0.3.7 uses vnfs 0.0.22 and the current published backend crates.
  Local filesystem access uses the POSIX backend; the C ABI remains version 3.
- vfsi-smb 0.1.8 updates the backend to the current core request types so
  registry-only C adapter builds resolve compatible implementations.

## NFS patch release - 2026-10-16

- Rust: vnfs 0.0.22, vfsi-core 0.1.10, vfsi-sync 0.1.11,
  vfsi-local 0.1.9, vfsi-posix 0.1.1, vfsi-uring 0.1.1,
  vfsi-nfs 0.1.10, and nfsv41-sys 0.1.11. Dependency floors advance
  together so registry installs include the current implementations.
- Python: nfs4fs 0.3.7 requires vfsi-fsspec 0.1.7. SMB package versions,
  the C binding version, and libntirpc-sys are unchanged by this release.
- Hardened NFS open ownership, short-I/O progress, ordered copies, symlink
  handling, directory replies, and stable client-identity recovery.
- Depth-limited NFS walks no longer fetch children below depth zero or emit
  empty directory records for unvisited descendants.
- Hardened rooted local access and creation permissions; narrowed unsafe
  blocks and enforced safety documentation across Rust backends.
- Fixed Python read budgets, short reads, cache invalidation and cleanup,
  path/error mappings, streamed transfers, and transactional staging.
  Transactional writes require native private-create support; current SMB
  backends reject them before allocating staging resources.
- Path expansion preserves literal glob characters on the minimum supported
  fsspec version as well as current releases, without recursive re-expansion.
- Repaired crate README guide links and documented the request-byte cap
  separately from response limits and Python allocation budgets.
- Gave detached Python native builds distinct artifact names so NFS and SMB
  builds can safely reuse a Cargo target directory; Python imports are unchanged.

## Python release - 2026-10-10

- nfs4fs 0.3.6, vsmb 0.1.3, vsmbfs 0.1.3, and vfsi-fsspec 0.1.6.
  Upgrade the protocol package and
  shared engine together; older native extensions lack per-call read budgets.
- Bounded reads include growth after stat, recovery verifies descriptor
  identity, and disabling automatic reconnect also disables native recovery.
- Shared directory removal uses capability-aware metadata, retaining NFS
  no-follow checks while supporting SMB without scalar lstat.

## Rust release - 2026-10-10

- vnfs 0.0.21, vfsi-core 0.1.9, vfsi-sync 0.1.10, vfsi-local 0.1.8,
  vfsi-nfs 0.1.9, and vfsi-smb 0.1.7. First releases of vfsi-posix 0.1.0
  and vfsi-uring 0.1.0; nfsv41-sys and libntirpc-sys are unchanged.
- Separated shared local filesystem machinery from POSIX and batched Linux
  io_uring executors, with direct caller-buffer reads and bounded ring batches.
- Hardened NFS recovery, descriptor cleanup, bounded reads, and Python
  batching; kept regression and fault-injection coverage across backends.

## Coordinated patch release - 2026-10-05

- Rust: vnfs 0.0.19, vfsi-core 0.1.7, vfsi-sync 0.1.8, vfsi-local 0.1.6, vfsi-nfs 0.1.7, vfsi-smb 0.1.5, and vfsi-c 0.3.5.
- Moved high-level scalar and workflow conveniences onto VfsiExt, keeping Vfsi focused on vectorized backend operations.

## Coordinated patch release - 2026-10-04

- Rust: vnfs 0.0.18, vfsi-core 0.1.6, vfsi-sync 0.1.7,
  vfsi-local 0.1.5, vfsi-nfs 0.1.6, vfsi-smb 0.1.4,
  nfsv41-sys 0.1.10, and vfsi-c 0.3.4. libntirpc-sys remains at 0.3.0.
- Python: nfs4fs 0.3.5, vfsi-fsspec 0.1.5, vsmb 0.1.2, and vsmbfs 0.1.2.
- Consolidated native backend contracts and shared workflows, and exposed
  vectorized ownership, attribute, link, and directory creation operations
  through the portable Vfsi API.
- Added bounded copy/move workflows, atomic no-replace rename, reusable mount
  path mapping, ordered/prunable traversal, and streaming to caller-owned
  writers so application ports can use the high-level API.
- Added indexed C listings that distinguish completion from cancellation,
  preserve duplicate operands, reject missing returned metadata, and bound
  first-page fetch cohorts before enforcing aggregate quotas. Callbacks run
  outside backend locks and no partial snapshot is delivered on failure.
- Updated package dependency floors together and added local/live application
  compatibility checks, including fault-injection coverage for listing limits
  and missing metadata.

## Coordinated patch release - 2026-10-02

- Rust: vnfs 0.0.16, vfsi-core 0.1.4, vfsi-sync 0.1.5,
  vfsi-local 0.1.4, vfsi-nfs 0.1.4, vfsi-smb 0.1.3,
  nfsv41-sys 0.1.8, libntirpc-sys 0.2.7, and vfsi-c 0.3.2.
- Python: nfs4fs 0.3.4, vfsi-fsspec 0.1.4, vsmb 0.1.1, and vsmbfs 0.1.1.
- Added bounded pruning-aware traversal with selective metadata, shared Linux
  mount discovery, and bounded C directory and whole-file adapters. Fixed
  late thread-local NFS client cleanup while retaining compound byte checks.
- Application ports now avoid eager subtree scans and unbounded object
  prefetch. Overflow is never treated as a complete Git/rsync listing;
  legacy rsync adapters use POSIX enumeration to preserve deletion safety.
- Dependency floors advance together so published adapters resolve the new
  high-level API rather than historical incompatible implementations.

## Previous unreleased changes

### Changed

- nfs4fs now requires an explicit `auth=` selection at construction. Use
  `auth="auth_sys"` for legacy AUTH_SYS, or `auth="krb5"`/`auth="krb5i"` for
  RPCSEC_GSS. The old `authentication=` spelling and implicit AUTH_SYS fallback
  are no longer accepted. nfs4fs 0.3.3 requires vfsi-fsspec 0.1.3, which
  carries the matching native constructor and process-safe block-cache locks.
- Made nfs4fs reconnects session-scoped and lifecycle-safe: healthy pooled
  sessions remain usable, writable handles are never destructively reopened,
  and failed setup cleanup retains retryable descriptor ownership. Whole-file
  copies keep the vectorized small-file fast path while files beyond the read
  allocation budget use server-side or fallback `copyv` in 16 MiB extents.
  The shared `vfsi-fsspec` engine is versioned independently so protocol
  adapters cannot resolve to an older implementation at install time.
- Hardened nfs4fs for production use: every bytes-returning read now obeys a
  configurable allocation budget, shallow walks stop before traversing deeper
  namespaces, failed CLOSE operations retain retryable ownership, optional
  session pools remove filesystem-wide thread serialization, and the native
  seam rejects malformed backend result cardinality, identity, offsets, and
  lengths without panicking. Python now exposes optional `krb5`/`krb5i`
  RPCSEC_GSS with fail-closed configuration; CI covers Python recovery across
  a live Ganesha restart and both supported Kerberos protection levels.
- Added NFS COMPOUND-response and attribute-list fuzz targets, randomized
  offset-boundary checks for every backend, and CI coverage under Rust ASan
  plus UBSan-instrumented native NFS/XDR shims. Existing fault-injection tests
  cover stalled reads, malformed operation results, cleanup failures,
  post-prefix failures, and local-backend symlink swaps.
- Hardened backend lifecycle and deep-tree behavior: local clients now offer
  fallible construction, SMB clients offer fallible shutdown, and local, NFS,
  and SMB recursive listing/copy/removal use iterative traversal. NFS identity
  lookup is reentrant, bounded, and preserves qualified identity domains; SMB
  concurrent writes verify server file identities to serialize hard-link and
  reparse aliases without disabling vectorization for independent files.
- Added opt-in Kerberos RPCSEC_GSS support to the Rust NFS client behind the
  non-default `rpcsec-gss` feature. Connection options select `krb5` or
  `krb5i`, use the process credential cache without accepting passwords,
  and preserve authentication across automatic reconnects; AUTH_SYS remains
  the compatible default.
- Made native Rust builds use the system `libntirpc` instead of cloning and
  compiling Git sources from `build.rs`; documented Linux, Rust 1.88, native
  package, authentication, and synchronous-API requirements. Wheel builds use
  a checksum-pinned source archive in the explicit release job and retain the
  upstream binary-redistribution notice.
- Added an idiomatic RAII file handle implementing `Read`, `Write`, and `Seek`,
  plus guidance for combining per-worker NFS sessions with vector batches.
- Added bounded automatic recovery for side-effect-free NFS operations after
  transport/session failures. Live path-backed descriptors are reopened in a
  vector with their numeric identities and offsets preserved; mutations are
  never replayed after an ambiguous failure.
- Documented ordered COMPOUND partial-success behavior and the recovery limits
  applications must account for.
- Added reproducible cold- and warm-cache small-file benchmarks for the Rust
  `vnfs` API and Python `nfs4fs` adapter, comparing vectorized operations with
  scalar access through a kernel NFS mount under simulated network latency.
- Made `vnfs` an NFS-focused package by moving Rust SMB ownership and
  integration coverage to `vfsi-smb`; cross-protocol bindings now compose the
  backend crates directly. Package descriptions and registry keywords reflect
  these boundaries.
- Added the `vfsi` discovery keyword to every first-party Rust and Python
  package. The published `vnfs`, `nfs4fs`, and `nfsv41-sys` packages receive
  metadata-release version bumps.
- Split Python SMB support into `vsmb`, a low-level vectorized client with no
  fsspec dependency, and `vsmbfs`, the fsspec adapter. `nfs4fs` is now NFS-only
  and shares its backend-neutral fsspec engine through `vfsi-fsspec`. The Rust
  SMB backend retains the `vfsi-smb` crate name.
- Reorganized the platform by architectural boundary: shared types and sync
  interfaces now live in `vfsi-core` and `vfsi-sync`; NFS, SMB, and local
  implementations live in dedicated backend crates; `vnfs` remains the
  backwards-compatible published facade; and the C and Python packages now
  live under `bindings/` and `adapters/`.
- Added a versioned ecosystem registry, pinned Git and rsync compatibility
  checks, and an approval-gated, fast-forward-only workflow for promoting
  canonical releases to the future `vfsi/vfsi` public mirror.
- Documented the VFSI umbrella identity, `sfsi`/`vfsi`/`afsi`/`tfsi` API
  facets, repository classes, application-port naming, dependency direction,
  and release policy.

## [0.3.0] - 2026-09-12

### Added

- Complete fsspec progress callbacks for vectorized reads, writes, local
  transfers, and server-side copies, including per-file byte progress and
  parent completion tracking.
- Opt-in fsspec directory-listing caching with TTL and LRU limits, forced
  refreshes, cache-aware vectorized traversal, and mutation-safe invalidation.
- Per-open fsspec read buffering with every registered cache type, bounded
  cross-file prefetch for vectorized `OpenFiles` reads, and opt-in buffered
  write/append waves with disk-spooled memory limits.
- A shrinkable Hypothesis state-machine suite that differentially checks
  randomized nfs4fs operation histories against fsspec's local implementation.
- A cache-composition state machine covering listing expiry and invalidation,
  persistent block-cache generations and eviction, long-lived readers,
  `readinto`, and vectorized `OpenFiles` reads against the local oracle.

### Fixed

- nfs4fs now matches `LocalFileSystem` for direct-open path validation,
  existing-directory `mkdir`, timestamp-preserving `touch`, non-recursive
  directory removal errors, negative seeks, and the `read(-1)` range boundary.
- Per-open and persistent fsspec block caches now honor whole-file reads,
  exclusive block boundaries, and clean cache generations after source UID or
  expiry invalidation, preventing sparse zero-fill, mixed generations, stale
  shrink reads, and mmap failures after file growth. Persistent cache entries
  now also remain active for vectorized `OpenFiles` reads instead of being
  bypassed by fsspec's wrapper traversal. Same-client writes, renames, deletes,
  and recursive subtree mutations invalidate future persistent-cache opens
  while preserving already-open handle semantics. Persistent scalar and group
  reopens now reuse generation block sizes, explicit eviction cannot resurrect
  deleted metadata, and open cached handles retain descriptor semantics across
  unlink while ordinary reads remain lazy.
- `rm_file()` now dispatches through nfs4fs's single-file removal path.
- NFS vector lookup batches now distinguish the item that failed from the
  suffix that the server never executed, and safely continue independent
  read-only suffix items in a new compound.
- Compound response validation now rejects malformed or truncated replies,
  adaptively splits batches rejected for server resource limits, and reports
  lost mutating replies as ambiguous without silently replaying them.

## [0.2.0] - 2026-09-09

### Added

- Automatic `fsspec` entry-point discovery for `nfs4` and `vfsi`.
- The protocol-neutral `vfsi` import alias in built wheels.
- URL authority support, including `nfs4://server/path`.
- Python 3.9 through 3.14 compatibility and wheel-install checks in CI.
- Reproducible libntirpc source pinning for Python builds.
- Complete PyPI metadata, license files, operational guidance, and a hardened
  tag-based release workflow.
- Disk-spooled staged fsspec transactions with same-directory temporary files.
- Configurable NFS connection/RPC timeouts, safe read reconnects, process-fork
  recovery, deterministic filesystem shutdown, and context-manager support.
- Public type stubs for the Python and native APIs.
- CPython 3.14 free-threaded build/test coverage, installed-wheel smoke tests,
  dependency audits, and generated CycloneDX Python/Rust SBOMs in CI.

### Changed

- `nfs4fs` now requires `fsspec>=2024.12.0`.
- Missing-path probes no longer hide authentication or transport failures.
- Invalid roots, compound limits, minor versions, and backends fail fast.
- File identity prefers NFS `change` attributes and otherwise uses nanosecond
  timestamps, preventing stale checksums after immediate same-size writes.
- Bulk reads, writes, uploads, and downloads now have explicit item/byte bounds;
  oversized files use bounded streaming chunks.
- Append handles report the real end-of-file position, exclusive creates are
  atomic, negative byte ranges follow fsspec slice semantics, and blocking
  native I/O releases the CPython interpreter lock.

## [0.1.0] - 2026-08-31

- Initial `nfs4fs` release with a vectorized NFSv4.1 backend.

[Unreleased]: https://github.com/vmingchen/vnfs/compare/nfs4fs-v0.3.2...HEAD
[0.3.0]: https://pypi.org/project/nfs4fs/0.3.0/
[0.2.0]: https://pypi.org/project/nfs4fs/0.2.0/
[0.1.0]: https://pypi.org/project/nfs4fs/0.1.0/
