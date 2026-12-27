//! Native synchronous backend contracts.
//! `HandleBackend` supports owned handles; `VectorBackend` adds native vector engines
//! and overridable workflows. Shared algorithms live in [`crate::backend::helpers`].
//!
//! These are execution hooks, not application traits. Use [`crate::Vfsi`] and
//! [`crate::VfsiExt`] on a client for portable filesystem operations.
//! The old root traits and scalar/vector namespace aliases are removed:
//!
//! ```compile_fail,E0432
//! use vfsi_sync::FileSystem;
//! ```
//! ```compile_fail,E0432
//! use vfsi_sync::Backend;
//! ```
//! ```compile_fail,E0432
//! use vfsi_sync::HandleBackend;
//! ```
//! ```compile_fail,E0432
//! use vfsi_sync::VectorBackend;
//! ```
//! ```compile_fail,E0432
//! use vfsi_sync::sfsi;
//! ```
//! ```compile_fail,E0432
//! use vfsi_sync::vfsi;
//! ```
//! ```compile_fail,E0432
//! use vfsi_sync::backend_helpers;
//! ```

/// Private admission evidence. Deliberately neither printable nor serializable.
#[doc(hidden)]
pub struct CacheEvidence {
    pub id: vfsi_core::FsObjId,
    pub size: u64,
    pub change: u64,
    pub incarnation: Box<[u8]>,
}

/// Shared execution defaults for backend implementers.
#[doc(hidden)]
pub mod helpers;

use crate::*;
use std::path::{Path, PathBuf};

/// Object reference borrowed from a backend while grouping writes. Scoped to
/// that backend; opaque references must establish object grouping, never OPEN
/// state. Unequal noncanonical references do not prove distinct objects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OpenObjectRef<'a> {
    Id(FsObjId),
    Opaque(&'a [u8]),
}

/// Symlink resolution required when starting a native directory page.
///
/// Enforce the policy during lookup. Return [`std::io::ErrorKind::Unsupported`]
/// if the backend cannot guarantee it. A continuation retains its open directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectorySymlinkPolicy {
    /// Allow symlinks in all components.
    Follow,
    /// Allow symlinks in ancestors but never follow the final component.
    FollowParents,
    /// Never follow a symlink in any component.
    NoFollow,
}

impl From<vfsi_core::api::ListDirOptions> for DirectorySymlinkPolicy {
    fn from(options: vfsi_core::api::ListDirOptions) -> Self {
        if !options.allow_symlink_components() {
            Self::NoFollow
        } else if options.recursive() || !options.allow_final_symlink() {
            Self::FollowParents
        } else {
            Self::Follow
        }
    }
}

fn unsupported_vector<T>(count: usize) -> vfsi_core::EachResult<T> {
    if count == 0 {
        Ok(Vec::new())
    } else {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

/// Minimum contract for owned handles and descriptor lifecycle.
/// This includes handle-level metadata/statistics and synchronization vectors,
/// but does not require namespace operations, enumeration or read/write vectors.
pub trait HandleBackend {
    /// Whether symlink targets collapse parent components before lookup.
    #[doc(hidden)]
    fn normalizes_symlink_targets_lexically(&self) -> bool {
        false
    }
    /// Reject transfer overlap visible in a client's mounted namespace.
    #[doc(hidden)]
    fn check_transfer_mounts(
        &self,
        _roots: &[vfsi_core::internal::TransferRoot<'_>],
        _max_path_bytes: usize,
    ) -> vfsi_core::VResult<()> {
        Ok(())
    }

    /// Prepare object references in one backend batch when metadata is needed.
    /// Inputs retain request order so failure indices remain attributable.
    /// References returned for the batch must use a consistent, canonical
    /// representation. Return `None` when potentially aliased objects cannot
    /// be compared safely; unequal noncanonical filehandles are insufficient.
    fn prepare_object_refs(&mut self, _files: &[&FileOperand]) -> IoResult<()> {
        Ok(())
    }

    /// Reference to the object pinned by a live File Descriptor, if available.
    /// Completion scheduling conservatively assumes aliasing when unknown.
    /// Saved paths and OPEN stateids must never be used as object references.
    fn open_object_ref(&self, _file: &FileOperand) -> IoResult<Option<OpenObjectRef<'_>>> {
        Ok(None)
    }

    fn vstatfs_impl(&mut self, files: &[FileOperand]) -> vfsi_core::EachResult<FilesystemStats> {
        unsupported_vector(files.len())
    }

    /// Close temporary descriptors whose caller is relinquishing ownership.
    /// Preserve backend cleanup ownership for every unconfirmed CLOSE.
    #[doc(hidden)]
    fn vclose_owned_impl(&mut self, files: Vec<FileOperand>) -> vfsi_core::EachResult<()> {
        Ok(files
            .iter()
            .map(|file| {
                self.close_impl(file)
                    .map_err(|error| vfsi_core::OpError::failed(error, None))
            })
            .collect())
    }

    fn close_deferred(&mut self, file: &FileOperand) -> IoResult<()> {
        self.close_impl(file)
    }

    fn take_notifications(&mut self) -> Vec<Box<dyn FnOnce() + Send>> {
        Vec::new()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::empty()
    }

    fn abs_path(&self, path: &Path) -> PathBuf {
        path.to_path_buf()
    }

    fn open_path_impl(
        &mut self,
        _base: VfPathBase,
        _pathname: &Path,
        _flags: i32,
        _mode: u32,
    ) -> IoResult<FileOperand> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }

    /// Independent synchronization outcomes. Native implementations retain
    /// their batching and distinguish rejected, failed and uncertain inputs.
    fn vfsync_impl(
        &mut self,
        files: &[FileOperand],
        mode: vfsi_core::api::SyncMode,
    ) -> vfsi_core::EachResult<()>;

    fn sync_data(&mut self, file: &FileOperand) -> IoResult<()> {
        vfsi_core::internal::collect_vec_result(
            self.vfsync_impl(std::slice::from_ref(file), vfsi_core::api::SyncMode::Data),
            1,
        )
        .map_err(vfsi_core::IndexedError::into_cause)
        .map(|_| ())
    }

    fn sync_all(&mut self, file: &FileOperand) -> IoResult<()> {
        vfsi_core::internal::collect_vec_result(
            self.vfsync_impl(std::slice::from_ref(file), vfsi_core::api::SyncMode::All),
            1,
        )
        .map_err(vfsi_core::IndexedError::into_cause)
        .map(|_| ())
    }

    fn chdir(&mut self, _path: &Path) -> IoResult<()> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }

    fn getcwd(&self) -> PathBuf {
        PathBuf::from("/")
    }

    fn seek_raw_impl(
        &mut self,
        _tcf: &FileOperand,
        _offset: i64,
        _whence: SeekFrom,
    ) -> IoResult<i64> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }

    fn vf_path(&self, file: &FileOperand) -> IoResult<PathBuf> {
        crate::backend::helpers::vf_path_default(self, file)
    }

    fn open_raw_impl(&mut self, pathname: &Path, flags: i32, mode: u32) -> IoResult<FileOperand> {
        crate::backend::helpers::open_raw_impl_default(self, pathname, flags, mode)
    }

    fn read_raw_impl(
        &mut self,
        file: &FileOperand,
        offset: u64,
        length: usize,
    ) -> IoResult<Vec<u8>> {
        crate::backend::helpers::read_raw_impl_default(self, file, offset, length)
    }

    fn write_raw_impl(&mut self, file: &FileOperand, offset: u64, data: &[u8]) -> IoResult<usize> {
        crate::backend::helpers::write_raw_impl_default(self, file, offset, data)
    }

    fn read_file_impl(&mut self, file: &FileOperand, max_bytes: usize) -> IoResult<Vec<u8>> {
        crate::backend::helpers::read_file_impl_default(self, file, max_bytes)
    }

    fn open_impl(&mut self, request: &OpenOp) -> IoResult<FileOperand>;

    /// Close independent descriptors, retiring confirmed successes and acknowledged cleanup handoffs.
    /// Failure retains the backend's cleanup ownership.
    fn vclose_impl(&mut self, files: &[FileOperand]) -> vfsi_core::EachResult<()>;

    fn close_impl(&mut self, file: &FileOperand) -> IoResult<()>;

    fn read_impl(&mut self, request: &ReadOp) -> IoResult<ReadOutput>;

    fn read_into_impl(&mut self, request: &ReadOp, buffer: &mut [u8]) -> IoResult<ReadIntoResult> {
        crate::backend::helpers::read_into_impl_default(self, request, buffer)
    }

    fn write_impl(&mut self, request: WriteOp<&FileOperand, &[u8]>) -> IoResult<WriteOutput>;

    fn seek_impl(&mut self, file: &FileOperand, position: std::io::SeekFrom) -> IoResult<u64>;

    /// Query a raw backend target with the same field/symlink options used by
    /// the application interface. Returned attributes retain target identity.
    fn metadata_impl(
        &mut self,
        target: Target<'_, FileOperand>,
        options: vfsi_core::api::AttrsOptions,
    ) -> IoResult<VfAttrs>;

    /// Apply one shared attribute operation. Raw timestamps and masks are
    /// converted by the backend, not exposed through a second mutation type.
    fn set_attributes_impl(&mut self, update: &SetAttrsOp<Target<'_, FileOperand>>)
    -> IoResult<()>;

    /// Borrow an attribute vector without transferring request ownership.
    /// Preserve one independent outcome per input. Each operation carries its
    /// own final-symlink policy; native backends retain equal-policy batching.
    /// Outer errors reject the entire call before mutation dispatch.
    fn vsetattrs_impl(
        &mut self,
        updates: &[SetAttrsOp<Target<'_, FileOperand>>],
    ) -> vfsi_core::EachResult<()> {
        crate::backend::helpers::vsetattrs_impl_default(self, updates)
    }
}

/// Native vector engines and backend workflow overrides.
///
/// Vector replies preserve input order and cardinality. Indexed failures may
/// follow partial effects; mutations do not promise rollback or safe replay.
/// Optional operations report `Unsupported` and capability bits conservatively.
/// Default workflows call shared helpers; native overrides retain batching,
/// retained identity, resource limits, and protocol recovery behavior.
///
/// This trait is object-safe for C/Python dispatch. No blanket implementation
/// synthesizes a complete backend from scalar methods.
pub trait VectorBackend: HandleBackend {
    /// Optional incarnation proof for an already validated open. Never performs I/O.
    #[doc(hidden)]
    fn cache_identity(&self, _file: &FileOperand) -> IoResult<Option<Box<[u8]>>> {
        Ok(None)
    }

    #[doc(hidden)]
    fn cache_observations(&mut self, files: &[&FileOperand]) -> Vec<Option<CacheEvidence>> {
        files.iter().map(|_| None).collect()
    }

    /// Capture backend-scoped references. Never substitute a saved pathname.
    fn vobject_handles_impl(
        &mut self,
        _files: &[FileOperand],
    ) -> vfsi_core::EachResult<vfsi_core::FsObjHandle> {
        Err(std::io::ErrorKind::Unsupported.into())
    }

    /// Acquire a distinct descriptor for each successful object.
    fn vopen_handles_impl(
        &mut self,
        _handles: &[vfsi_core::FsObjHandle],
        _flags: i32,
    ) -> vfsi_core::EachResult<FileOperand> {
        Err(std::io::ErrorKind::Unsupported.into())
    }

    /// Maximum simultaneously pinned path handles for whole-file reads.
    #[doc(hidden)]
    fn pinned_path_batch_size(&self) -> usize {
        32
    }

    // Vector I/O and strict opens.
    fn vread_impl(&mut self, reads: &[ReadOp]) -> vfsi_core::EachResult<ReadOutput>;

    fn vread_into_impl(
        &mut self,
        reads: &[ReadOp],
        buffers: &mut [&mut [u8]],
    ) -> vfsi_core::EachResult<ReadIntoResult> {
        crate::backend::helpers::vread_into_impl_default(self, reads, buffers)
    }
    /// Execute independent borrowed WRITE requests. One outcome corresponds to
    /// each input; ordinary failures do not discard siblings or stop later waves.
    /// Outer errors reject the vector before dispatch. Failed inputs retain
    /// confirmed byte prefixes through IoProgress::Write, without implying that
    /// later bytes were untouched. Payloads remain borrowed until all submitted
    /// operations have completed or their storage is safely retained.
    fn vwrite_impl(
        &mut self,
        writes: &[WriteOp<&FileOperand, &[u8]>],
    ) -> vfsi_core::EachResult<WriteOutput> {
        let _ = writes;
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }

    /// Validate a strict-open request before dispatch. An error guarantees
    /// that no operation in the batch has been attempted; FFI adapters use
    /// this to preserve NOT_ATTEMPTED results for the remaining requests.
    #[doc(hidden)]
    fn vopen_preflight_impl(
        &mut self,
        paths: &[&Path],
        flags: &[i32],
        modes: &[u32],
    ) -> IoResult<()> {
        if paths.len() != flags.len() || paths.len() != modes.len() {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        Ok(())
    }

    /// Open independent inputs, retaining successful descriptors on sibling failure.
    fn vopen_raw_impl(
        &mut self,
        paths: &[&Path],
        flags: &[i32],
        modes: &[u32],
    ) -> vfsi_core::EachResult<FileOperand>;

    fn before_open_cleanup(&mut self, _index: usize, _file: &FileOperand) -> IoResult<()> {
        crate::backend::helpers::before_open_cleanup_default(self, _index, _file)
    }

    fn vopen_raw_simple_impl(
        &mut self,
        paths: &[&Path],
        flags: i32,
        mode: u32,
    ) -> IoResult<Vec<FileOperand>> {
        crate::backend::helpers::vopen_raw_simple_impl_default(self, paths, flags, mode)
    }

    /// Acquire independent typed OPEN results. Each success transfers one
    /// descriptor owner; the backend retains cleanup for resources not returned.
    /// Creation and truncation effects are not rolled back.
    fn vopen_impl(&mut self, requests: &[OpenOp]) -> vfsi_core::EachResult<FileOperand> {
        crate::backend::helpers::vopen_typed_default(self, requests)
    }

    /// Local backends may avoid blocking at OPEN for implicit positional I/O.
    #[doc(hidden)]
    fn positioned_io_open_flags(&self) -> i32 {
        0
    }

    // Path metadata and vector attribute engines.
    fn vgetattrs_impl(&mut self, attrs: &mut [VfAttrs]) -> vfsi_core::EachResult<()> {
        unsupported_vector(attrs.len())
    }

    /// Resolve the parent without following any symlinks and stat one child
    /// without following the leaf. The caller supplies a single normal name.
    /// Return Ok(None) to use strict directory pages, never for a missing entry.
    #[doc(hidden)]
    fn strict_child_attrs_impl(
        &mut self,
        _parent: &Path,
        _name: &std::ffi::OsStr,
        _fields: AttrMask,
    ) -> IoResult<Option<VfAttrs>> {
        Ok(None)
    }

    fn vgetattrs_nofollow_impl(&mut self, attrs: &mut [VfAttrs]) -> vfsi_core::EachResult<()> {
        unsupported_vector(attrs.len())
    }

    fn vsetattrs_raw_impl(&mut self, attrs: &[VfAttrs]) -> vfsi_core::EachResult<()> {
        unsupported_vector(attrs.len())
    }

    fn vsetattrs_raw_nofollow_impl(&mut self, attrs: &[VfAttrs]) -> vfsi_core::EachResult<()> {
        unsupported_vector(attrs.len())
    }

    fn stat_impl(&mut self, path: &Path) -> IoResult<VfAttrs> {
        crate::backend::helpers::stat_impl_default(self, path)
    }

    fn lstat_impl(&mut self, path: &Path) -> IoResult<VfAttrs> {
        crate::backend::helpers::lstat_impl_default(self, path)
    }

    fn fstat_impl(&mut self, tcf: &FileOperand) -> IoResult<VfAttrs> {
        crate::backend::helpers::fstat_impl_default(self, tcf)
    }

    fn exists_impl(&mut self, path: &Path) -> IoResult<bool> {
        crate::backend::helpers::exists_impl_default(self, path)
    }

    fn file_type_impl(&mut self, path: &Path) -> IoResult<VfType> {
        crate::backend::helpers::file_type_impl_default(self, path)
    }

    fn metadata_path_impl(&mut self, path: &std::path::Path, follow: bool) -> IoResult<Attrs> {
        crate::backend::helpers::native_metadata_path_impl_default(self, path, follow)
    }

    fn set_metadata_path_impl(&mut self, op: &SetAttrsOp<&std::path::Path>) -> IoResult<()> {
        crate::backend::helpers::native_set_metadata_path_impl_default(self, op)
    }

    // Paged directory enumeration.
    fn listdir_impl(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        max_count: usize,
        recursive: bool,
    ) -> IoResult<Vec<VfAttrs>> {
        let _ = (dir, masks, max_count, recursive);
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }

    /// Start a listing with [`DirectorySymlinkPolicy`] or resume a retained cursor.
    /// A separate symlink check before opening cannot enforce the policy.
    fn listdir_page_impl(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        cursor: Option<DirPageCursor>,
        page_size: usize,
        max_entries: usize,
        symlinks: DirectorySymlinkPolicy,
    ) -> IoResult<(Vec<VfAttrs>, Option<DirPageCursor>)> {
        crate::backend::helpers::listdir_page_impl_default(
            self,
            dir,
            masks,
            cursor,
            page_size,
            max_entries,
            symlinks,
        )
    }

    /// Optional complete inventory for default tree collection. Match
    /// portable metadata, never descend through links and enforce all limits.
    /// Return Ok(None) to use the portable walker instead.
    fn native_tree_impl(
        &mut self,
        _root: &Path,
        _limits: ResourceLimits,
    ) -> IoResult<Option<Vec<vfsi_core::api::DirectoryListing>>> {
        Ok(None)
    }

    fn directory_page_batch_size(&self) -> usize {
        crate::backend::helpers::directory_page_batch_size_default(self)
    }

    /// One bounded page outcome per input, retaining successful siblings and
    /// their continuation/child ownership. Ordinary failures do not cancel
    /// independent directories. Cursors move into the call and are not replayed.
    fn vlistdir_pages_impl(
        &mut self,
        dirs: &[&Path],
        masks: AttrMask,
        cursors: Vec<Option<DirPageCursor>>,
        page_size: usize,
        max_entries: usize,
        symlinks: DirectorySymlinkPolicy,
    ) -> vfsi_core::EachResult<BackendDirectoryPage> {
        crate::backend::helpers::vlistdir_pages_impl_default(
            self,
            dirs,
            masks,
            cursors,
            page_size,
            max_entries,
            symlinks,
        )
    }

    fn create_dir_impl(&mut self, path: &std::path::Path, mode: u32) -> IoResult<()> {
        crate::backend::helpers::native_create_dir_impl_default(self, path, mode)
    }

    fn read_dir_impl(
        &mut self,
        path: &std::path::Path,
        options: ListDirOptions,
    ) -> IoResult<Vec<DirEntry>> {
        crate::backend::helpers::native_read_dir_impl_default(self, path, options)
    }

    /// Adapt full-metadata paging through the field-aware hook below.
    fn read_dir_page_impl(
        &mut self,
        path: &std::path::Path,
        cursor: Option<DirPageCursor>,
        page_size: usize,
        max_entries: usize,
    ) -> IoResult<(Vec<DirEntry>, Option<DirPageCursor>)> {
        crate::backend::helpers::native_read_dir_page_impl_default(
            self,
            path,
            cursor,
            page_size,
            max_entries,
        )
    }

    /// Adapt native attribute pages without materializing a full listing.
    /// Specialized owned-page implementations should override this hook;
    /// `read_dir_page_impl` forwards here with the full metadata mask.
    fn read_dir_page_with_fields_impl(
        &mut self,
        path: &std::path::Path,
        fields: AttrMask,
        cursor: Option<DirPageCursor>,
        page_size: usize,
        max_entries: usize,
    ) -> IoResult<(Vec<DirEntry>, Option<DirPageCursor>)> {
        crate::backend::helpers::native_read_dir_page_with_fields_impl_default(
            self,
            path,
            fields,
            cursor,
            page_size,
            max_entries,
        )
    }

    // Traversal workflows; overrides retain native batches and anchored seeds.
    fn walk_impl(
        &mut self,
        root: &Path,
        masks: AttrMask,
        sort: &mut dyn FnMut(&Path, &mut Vec<VfAttrs>),
    ) -> IoResult<Vec<WalkEntry>> {
        crate::backend::helpers::walk_impl_default(self, root, masks, sort)
    }

    fn walk_with_options_impl(
        &mut self,
        root: &Path,
        masks: AttrMask,
        options: ListDirOptions,
        sort: &mut dyn FnMut(&Path, &mut Vec<VfAttrs>),
    ) -> IoResult<Vec<WalkEntry>> {
        crate::backend::helpers::walk_with_options_impl_default(self, root, masks, options, sort)
    }

    fn vlistdirs_impl(
        &mut self,
        dirs: &[&Path],
        masks: AttrMask,
        max_entries: usize,
        recursive: bool,
        cb: &mut dyn FnMut(&VfAttrs, &Path) -> bool,
    ) -> vfsi_core::VResult<()> {
        crate::backend::helpers::vlistdirs_impl_default(
            self,
            dirs,
            masks,
            max_entries,
            recursive,
            cb,
        )
    }

    /// Collect one directory while accounting for an existing traversal budget.
    ///
    /// The default checks the vector returned by `listdir_impl` in place.
    /// Backends with incremental listings should override this method to stop
    /// fetching entries when the budget is exhausted.
    fn listdir_budgeted_impl(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        budget: &mut vfsi_core::internal::TraversalBudget,
        budget_operation: Option<&'static str>,
    ) -> IoResult<Vec<VfAttrs>> {
        crate::backend::helpers::collect_directory_entries_default(
            self,
            dir,
            masks,
            budget,
            budget_operation,
        )
    }

    /// Collect a fresh walk directory without following any symlink component.
    fn listdir_budgeted_nofollow_impl(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        budget: &mut vfsi_core::internal::TraversalBudget,
    ) -> IoResult<Vec<VfAttrs>> {
        crate::backend::helpers::collect_streamed_directory_entries_with(
            dir,
            budget,
            None,
            |limit, visit| {
                let mut cursor = None;
                let mut remaining = limit;
                while remaining != 0 {
                    let page_size = remaining.min(256);
                    let (entries, next) = self.listdir_page_impl(
                        dir,
                        masks,
                        cursor,
                        page_size,
                        limit,
                        DirectorySymlinkPolicy::NoFollow,
                    )?;
                    if entries.len() > page_size || (entries.is_empty() && next.is_some()) {
                        return Err(vfsi_core::internal::errors::invalid_reply(
                            "invalid no-follow directory page",
                        ));
                    }
                    remaining -= entries.len();
                    for entry in &entries {
                        if !visit(entry) {
                            return Ok(());
                        }
                    }
                    if next.is_none() {
                        break;
                    }
                    cursor = next;
                }
                Ok(())
            },
        )
    }

    fn visit_dir_impl(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        max_entries: usize,
        cb: &mut dyn FnMut(&VfAttrs) -> bool,
    ) -> IoResult<()> {
        crate::backend::helpers::visit_dir_impl_default(self, dir, masks, max_entries, cb)
    }

    // Namespace mutations and scalar adapters.
    fn vrename_impl(&mut self, pairs: &[(FileOperand, FileOperand)]) -> vfsi_core::EachResult<()> {
        unsupported_vector(pairs.len())
    }

    /// Observe a destination for a conditional rename, retaining final symlink identity.
    fn rename_guard_impl(
        &mut self,
        _path: &std::path::Path,
    ) -> std::io::Result<vfsi_core::api::RenameGuard> {
        Err(std::io::ErrorKind::Unsupported.into())
    }

    /// Native atomic rename policy; never emulate no-replace with an existence check.
    fn vrename_with_options_impl(
        &mut self,
        pairs: &[(FileOperand, FileOperand)],
        options: vfsi_core::api::RenameMode,
    ) -> vfsi_core::EachResult<()> {
        if options == vfsi_core::api::RenameMode::Replace {
            self.vrename_impl(pairs)
        } else {
            unsupported_vector(pairs.len())
        }
    }

    /// Remove independent entries, including empty directories, without recursion.
    /// Result position identifies an input, never a completed prefix. Ordinary
    /// failure does not suppress independent siblings; ambiguous effects are not replayed.
    fn vremove_impl(&mut self, files: &[FileOperand]) -> vfsi_core::EachResult<()> {
        unsupported_vector(files.len())
    }

    fn vmkdir_impl(&mut self, dirs: &[VfAttrs]) -> vfsi_core::EachResult<()> {
        unsupported_vector(dirs.len())
    }

    fn unlink_impl(&mut self, pathname: &Path) -> IoResult<()> {
        crate::backend::helpers::unlink_impl_default(self, pathname)
    }

    fn vunlink_impl(&mut self, pathnames: &[&Path]) -> IoResult<()> {
        crate::backend::helpers::vunlink_impl_default(self, pathnames)
    }

    fn mkdir_raw_impl(&mut self, path: &Path, mode: u32) -> IoResult<()> {
        crate::backend::helpers::mkdir_raw_impl_default(self, path, mode)
    }

    fn ensure_dir_impl(&mut self, dir: &Path, mode: u32) -> IoResult<()> {
        crate::backend::helpers::ensure_dir_impl_default(self, dir, mode)
    }

    fn remove_impl(&mut self, path: &std::path::Path, recursive: bool) -> IoResult<()> {
        crate::backend::helpers::native_remove_impl_default(self, path, recursive)
    }

    fn remove_dir_contents_impl(&mut self, path: &std::path::Path) -> IoResult<()> {
        crate::backend::helpers::native_remove_dir_contents_impl_default(self, path)
    }

    fn rename_impl(&mut self, from: &std::path::Path, to: &std::path::Path) -> IoResult<()> {
        crate::backend::helpers::native_rename_impl_default(self, from, to)
    }

    // Links.
    fn vsymlink_impl(
        &mut self,
        oldpaths: &[&Path],
        newpaths: &[&Path],
    ) -> vfsi_core::EachResult<()> {
        if oldpaths.len() != newpaths.len() {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        unsupported_vector(oldpaths.len())
    }

    fn vreadlink_impl(&mut self, paths: &[&Path]) -> vfsi_core::EachResult<Vec<u8>> {
        unsupported_vector(paths.len())
    }

    fn vhardlink_impl(
        &mut self,
        oldpaths: &[&Path],
        newpaths: &[&Path],
    ) -> vfsi_core::EachResult<()> {
        if oldpaths.len() != newpaths.len() {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        unsupported_vector(oldpaths.len())
    }

    fn symlink_raw_impl(&mut self, oldpath: &Path, newpath: &Path) -> IoResult<()> {
        crate::backend::helpers::symlink_raw_impl_default(self, oldpath, newpath)
    }

    fn readlink_raw_impl(&mut self, path: &Path) -> IoResult<Vec<u8>> {
        crate::backend::helpers::readlink_raw_impl_default(self, path)
    }

    fn symlink_impl(&mut self, target: &std::path::Path, link: &std::path::Path) -> IoResult<()> {
        crate::backend::helpers::native_symlink_impl_default(self, target, link)
    }

    fn hard_link_impl(&mut self, source: &std::path::Path, link: &std::path::Path) -> IoResult<()> {
        crate::backend::helpers::native_hard_link_impl_default(self, source, link)
    }

    fn read_link_impl(&mut self, path: &std::path::Path) -> IoResult<std::path::PathBuf> {
        crate::backend::helpers::native_read_link_impl_default(self, path)
    }

    // Extent and tree copy.
    fn vcopy_data_impl(&mut self, pairs: &[ExtentPair]) -> vfsi_core::EachResult<()> {
        unsupported_vector(pairs.len())
    }

    /// Copy a regular file between distinct clients of the same backend type.
    fn copy_to_backend(
        &mut self,
        _source: &std::path::Path,
        _destination: &mut Self,
        _target: &std::path::Path,
    ) -> vfsi_core::OpResult<u64>
    where
        Self: Sized,
    {
        Err(vfsi_core::OpError::not_attempted(
            std::io::ErrorKind::Unsupported.into(),
        ))
    }

    fn vcopy_impl(
        &mut self,
        pairs: &[ExtentPair],
        options: CopyOptions,
    ) -> vfsi_core::EachResult<()> {
        crate::backend::helpers::vcopy_impl_default(self, pairs, options)
    }

    fn copy_tree_impl(
        &mut self,
        src_dir: &Path,
        dst: &Path,
        symlinks: bool,
        use_server_side_copy: bool,
    ) -> IoResult<()> {
        let _ = (src_dir, dst, symlinks, use_server_side_copy);
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }

    // Bounded whole-file reads and streams.
    fn vread_all_impl(&mut self, files: &[FileOperand]) -> vfsi_core::EachResult<Vec<u8>> {
        crate::backend::helpers::vread_all_impl_default(self, files)
    }

    fn vread_all_with_options_impl(
        &mut self,
        files: &[FileOperand],
        options: ReadAllOptions,
    ) -> vfsi_core::EachResult<Vec<u8>> {
        crate::backend::helpers::vread_all_with_options_impl_default(self, files, options)
    }

    fn vstream_impl(
        &mut self,
        files: &[FileOperand],
        chunk_size: usize,
        memory_limit: usize,
        cb: &mut ReadStreamCallback<'_>,
    ) -> vfsi_core::VResult<()> {
        crate::backend::helpers::vstream_impl_default(self, files, |_| chunk_size, memory_limit, cb)
    }

    // Recursive removal and retained directory lifecycle.

    /// Reject a tree root that cannot be removed before scanning its contents.
    fn remove_tree_preflight(&self, _path: &Path) -> IoResult<()> {
        Ok(())
    }

    fn before_remove_type(&mut self, _index: usize) -> IoResult<()> {
        crate::backend::helpers::before_remove_type_default(self, _index)
    }

    fn remove_paths_impl(&mut self, objs: &[&Path], recursive: bool) -> vfsi_core::EachResult<()> {
        crate::backend::helpers::remove_paths_impl_default(self, objs, recursive)
    }

    fn remove_paths_with_options_impl(
        &mut self,
        objs: &[&Path],
        mode: vfsi_core::api::RemoveMode,
        options: RemoveOptions,
    ) -> vfsi_core::EachResult<()> {
        crate::backend::helpers::remove_paths_with_options_impl_default(self, objs, mode, options)
    }

    /// Acquire independent directory objects in one native vector.
    fn vopen_dirs_impl(&mut self, paths: &[&Path]) -> vfsi_core::EachResult<VfDir> {
        crate::backend::helpers::vopen_dirs_impl_default(self, paths)
    }

    fn open_dir_impl(&mut self, path: &Path) -> IoResult<VfDir> {
        crate::backend::helpers::open_dir_impl_default(self, path)
    }

    fn remove_dir_contents_handles_with_options_impl(
        &mut self,
        dirs: &[&VfDir],
        options: RemoveOptions,
    ) -> vfsi_core::EachResult<()> {
        crate::backend::helpers::remove_dir_contents_handles_with_options_impl_default(
            self, dirs, options,
        )
    }

    fn remove_dir_contents_handle_impl(&mut self, dir: &VfDir) -> IoResult<()> {
        crate::backend::helpers::remove_dir_contents_handle_impl_default(self, dir)
    }

    fn remove_dir_contents_handle_with_options_impl(
        &mut self,
        dir: &VfDir,
        options: RemoveOptions,
    ) -> IoResult<()> {
        crate::backend::helpers::remove_dir_contents_handle_with_options_impl_default(
            self, dir, options,
        )
    }

    fn close_dir_impl(&mut self, _dir: &VfDir) -> IoResult<()> {
        crate::backend::helpers::close_dir_impl_default(self, _dir)
    }

    fn remove_dir_contents_path_impl(&mut self, dir: &Path) -> IoResult<()> {
        crate::backend::helpers::remove_dir_contents_path_impl_default(self, dir)
    }

    fn remove_dir_contents_path_with_options_impl(
        &mut self,
        dir: &Path,
        options: RemoveOptions,
    ) -> IoResult<()> {
        crate::backend::helpers::remove_dir_contents_path_with_options_impl_default(
            self, dir, options,
        )
    }

    fn ensure_empty_dir_impl(&mut self, dir: &Path) -> IoResult<()> {
        crate::backend::helpers::ensure_empty_dir_impl_default(self, dir)
    }

    // Optional application-data-block writes.
    fn vwrite_adb_impl(&mut self, patterns: &[Adb]) -> IoResult<Vec<usize>> {
        let _ = (patterns,);
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
}
pub(crate) fn metadata_mask() -> AttrMask {
    AttrMask::MODE
        | AttrMask::SIZE
        | AttrMask::NLINK
        | AttrMask::FILEID
        | AttrMask::FS_ID
        | AttrMask::UID
        | AttrMask::GID
        | AttrMask::ATIME
        | AttrMask::MTIME
        | AttrMask::CTIME
        | AttrMask::CHANGE
}

#[cfg(unix)]
pub(crate) fn bytes_to_path(bytes: Vec<u8>) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    std::ffi::OsString::from_vec(bytes).into()
}
#[cfg(not(unix))]
pub(crate) fn bytes_to_path(bytes: Vec<u8>) -> PathBuf {
    String::from_utf8_lossy(&bytes).into_owned().into()
}
pub(crate) fn translate_open_flags(requests: &[OpenOp]) -> IoResult<Vec<i32>> {
    requests
        .iter()
        .map(|request| vfsi_core::open_flags_to_libc(request.flags()))
        .collect()
}
