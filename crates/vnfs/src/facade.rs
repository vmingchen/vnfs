//! Opaque application handles. No backend extraction or Deref escape hatch.
use crate::*;

macro_rules! owned_client {
    ($client:ident, $file:ident, $dir:ident, $backend:ty) => {
        /// A filesystem client for reading, writing, and traversing files.
        ///
        /// Import [`vnfs::VfsiExt`](crate::VfsiExt) for methods such as `vread` and
        /// `vwrite`. Use [`vnfs::Vfsi`](crate::Vfsi) for per-input results.
        /// Clones share the same underlying client and lock.
        #[derive(Debug, Clone)]
        pub struct $client {
            pub(crate) inner: vfsi_sync::FsClient<$backend>,
        }
        impl $client {
            pub(crate) fn native_target(
                target: &impl vfsi_core::AsTarget<$file>,
            ) -> Target<'_, vfsi_sync::OpenFile<$backend>> {
                match target.as_target() {
                    Target::Path(path) => Target::Path(path),
                    Target::Opened(file) => Target::Opened(&file.inner),
                    Target::Handle(h) => Target::Handle(h),
                }
            }

            /// Query paths and retained handles through the native metadata vector.
            pub(crate) fn vgetattrs_impl<P: vfsi_core::AsTarget<$file>>(
                &self,
                targets: &[P],
                options: AttrsOptions,
            ) -> vfsi_core::EachResult<Attrs> {
                self.inner.vgetattrs_projected_native(
                    targets,
                    options.fields(),
                    options.follow_final_symlink(),
                    Self::native_target,
                )
            }
            pub(crate) fn vfsync_impl(
                &self,
                files: &[&$file],
                mode: SyncMode,
            ) -> vfsi_core::EachResult<()> {
                self.inner
                    .vfsync_projected_native(files, mode, |file| &file.inner)
            }
            pub(crate) fn vstatfs_impl<P: vfsi_core::AsTarget<$file>>(
                &self,
                targets: &[P],
            ) -> vfsi_core::EachResult<FilesystemStats> {
                self.inner
                    .vstatfs_projected_native(targets, Self::native_target)
            }
            pub(crate) fn vsetattrs_impl<P: vfsi_core::AsTarget<$file>>(
                &self,
                updates: &[SetAttrsOp<P>],
            ) -> vfsi_core::EachResult<()> {
                self.inner
                    .vsetattrs_projected_native(updates, Self::native_target)
            }

            /// Create symbolic links, retaining each target's original text.
            pub(crate) fn vsymlink_impl<P: AsRef<Path>, Q: AsRef<Path>>(
                &self,
                pairs: &[(P, Q)],
            ) -> vfsi_core::EachResult<()> {
                self.inner.vsymlink_each(pairs)
            }
            /// Read symlink targets in input order.
            pub(crate) fn vreadlink_impl<P: AsRef<Path>>(
                &self,
                paths: &[P],
            ) -> vfsi_core::EachResult<std::path::PathBuf> {
                self.inner.vread_link_each(paths)
            }
            /// Create hard links in native backend batches.
            pub(crate) fn vhardlink_impl<P: AsRef<Path>, Q: AsRef<Path>>(
                &self,
                pairs: &[(P, Q)],
            ) -> vfsi_core::EachResult<()> {
                self.inner.vhard_link_each(pairs)
            }
            /// Return this client's allocation and traversal limits.
            pub(crate) fn limits_impl(&self) -> ResourceLimits {
                self.inner.limits()
            }
            /// Drain file/directory cleanup queued by Drop. Failed targets
            /// remain owned; explicit file close avoids this deferred path.
            /// Last-owner backend teardown can still block on network timeouts.
            pub fn drain_cleanup(&self) -> IoResult<()> {
                self.inner.drain_cleanup()
            }
            /// Configure this client view and its future clones. Existing clones keep
            /// their policy; all views still share the same connection and ownership.
            pub fn with_limits(self, limits: ResourceLimits) -> Self {
                Self {
                    inner: self.inner.with_limits(limits),
                }
            }
            /// Query the backend's supported operations.
            pub(crate) fn capabilities_impl(&self) -> IoResult<Capabilities> {
                self.inner.capabilities()
            }
            /// Rename source/destination pairs with per-pair atomic semantics.
            pub(crate) fn vrename_impl<P: AsRef<Path>, Q: AsRef<Path>>(
                &self,
                pairs: &[(P, Q)],
                options: RenameMode,
            ) -> vfsi_core::EachResult<()> {
                self.inner.vrename_each(pairs, options)
            }
            /// Create directories in vector phases; parents must exist.
            /// An error can follow partially completed mutations.
            pub(crate) fn vmkdir_impl<P: AsRef<Path>>(
                &self,
                paths: &[CreateDirOp<P>],
            ) -> vfsi_core::EachResult<()> {
                self.inner.vmkdir_ops_each(paths)
            }
            pub(crate) fn vlistdir_pages_impl<P: AsRef<Path>>(
                &self,
                paths: &[P],
                cursors: Vec<Option<vfsi_core::api::DirectoryCursor>>,
                options: vfsi_core::api::ListDirOptions,
            ) -> vfsi_core::EachResult<vfsi_core::api::DirectoryPage> {
                self.inner.vlistdir_pages_impl(paths, cursors, options)
            }
            pub(crate) fn directory_page_batch_size(&self, _paths: &[&Path]) -> IoResult<usize> {
                self.inner.directory_page_batch_size()
            }
            pub(crate) fn read_dir_pages_with_fields(
                &self,
                paths: &[&Path],
                fields: crate::Attributes,
                cursors: Vec<Option<vfsi_sync::DirPageCursor>>,
                page_size: usize,
                max_entries: usize,
                symlinks: impl Into<vfsi_sync::backend::DirectorySymlinkPolicy>,
            ) -> vfsi_core::EachResult<vfsi_sync::DirectoryPage> {
                self.inner.read_dir_pages_with_fields(
                    paths,
                    fields,
                    cursors,
                    page_size,
                    max_entries,
                    symlinks,
                )
            }
            /// Copy whole files with independent per-input outcomes.
            pub(crate) fn vcopy_impl<P: AsRef<Path>, Q: AsRef<Path>>(
                &self,
                pairs: &[(P, Q)],
                options: crate::files::CopyOptions,
            ) -> vfsi_core::EachResult<()> {
                self.inner.vcopy_each(pairs, options)
            }
            /// Remove paths with explicit error, batching, and retry policy.
            pub(crate) fn vremove_impl<P: AsRef<Path>>(
                &self,
                paths: &[P],
                mode: vfsi_core::api::RemoveMode,
                options: RemoveOptions,
            ) -> vfsi_core::EachResult<()> {
                self.inner.vremove_impl(paths, mode, options)
            }
            /// Acquire each successful input's owned handle independently.
            pub(crate) fn vopen_impl(&self, requests: &[OpenOp]) -> vfsi_core::EachResult<$file> {
                self.inner.vopen_ops_each(requests).map(|outcomes| {
                    outcomes
                        .into_iter()
                        .map(|result| result.map(|inner| $file { inner }))
                        .collect()
                })
            }
            pub(crate) fn reopen_objects(
                &self,
                handles: &[vfsi_core::FsObjHandle],
                options: vfsi_core::api::OpenOptions,
            ) -> vfsi_core::EachResult<$file> {
                self.inner
                    .vopen_handles_each_with(handles, options)
                    .map(|outcomes| {
                        outcomes
                            .into_iter()
                            .map(|result| result.map(|inner| $file { inner }))
                            .collect()
                    })
            }

            pub(crate) fn vopen_dirs_impl<P: AsRef<Path>>(
                &self,
                paths: &[P],
            ) -> vfsi_core::EachResult<$dir> {
                self.inner.vopen_dirs_each(paths).map(|dirs| {
                    dirs.into_iter()
                        .map(|result| result.map(|inner| $dir { inner }))
                        .collect()
                })
            }
            pub(crate) fn vempty_trees_impl(
                &self,
                dirs: &[&$dir],
                options: RemoveOptions,
            ) -> vfsi_core::EachResult<()> {
                let dirs: Vec<_> = dirs.iter().map(|dir| &dir.inner).collect();
                self.inner.vempty_open_dirs_each(&dirs, options)
            }
            /// Close one native batch, retiring each confirmed success and
            /// retaining cleanup ownership for unsuccessful inputs.
            pub(crate) fn vclose_impl<'a>(
                &self,
                files: impl IntoIterator<Item = &'a mut $file>,
            ) -> vfsi_core::EachResult<()> {
                self.inner
                    .vclose_native(files.into_iter().map(|file| &mut file.inner))
            }
            /// Read with an explicit aggregate byte budget. See [`Vfsi::vread_ops_each`].
            pub(crate) fn vread_impl<'a>(
                &self,
                ops: impl IntoIterator<Item = ReadOp<'a, $file>>,
                options: ReadOptions,
            ) -> vfsi_core::EachResult<ReadOutput> {
                crate::read::consume_ops(
                    ops,
                    options.max_total_bytes_or(self.limits().max_read_bytes()),
                    |file, offset, length| file.inner.read_request_at(offset, length),
                    |file, offset, buffer| file.inner.read_request_at_into(offset, buffer),
                    |requests, budget| {
                        vfsi_sync::application::read_backend_owned(&self.inner, requests, budget)
                    },
                    |requests, bytes| self.inner.vread_into_with_limit_native(requests, bytes),
                )
            }
            /// Write independent positional ranges; short writes are reported and effects are not atomic.
            pub(crate) fn write_partial_native(
                &self,
                requests: &[WriteOp<'_, $file>],
            ) -> vfsi_core::EachResult<WriteOutput> {
                self.inner.vwrite_mapped_native(requests, |op| {
                    op.file().inner.write_request_at(op.offset(), op.data())
                })
            }
            /// Write every byte in each positional request, retrying short writes in
            /// vector waves. Like `vwrite_native`, this is not transactional: an error may
            /// follow a successfully written prefix. Overlapping requests through the
            /// same object preserve mutation dependencies, including hard-link aliases.
            pub(crate) fn write_complete(
                &self,
                requests: &[WriteOp<'_, $file>],
            ) -> vfsi_core::EachResult<WriteOutput> {
                self.inner.vwrite_all_mapped_native(requests, |op| {
                    op.file().inner.write_request_at(op.offset(), op.data())
                })
            }
        }
        /// An open file. Pass it to the client for I/O or metadata queries.
        ///
        /// Call [`Self::close`] to check for close errors. Dropping the handle
        /// attempts cleanup without reporting errors.
        #[derive(Debug)]
        pub struct $file {
            pub(crate) inner: vfsi_sync::OpenFile<$backend>,
        }
        impl $file {
            /// Whether explicit close has completed successfully on this handle.
            pub fn is_closed(&self) -> bool {
                self.inner.is_closed()
            }
            /// Return the original path used to open this handle, even after a rename.
            pub fn path(&self) -> &Path {
                self.inner.path()
            }
            /// Try to close the handle and keep it available for cleanup on failure.
            pub fn try_close(&mut self) -> IoResult<()> {
                self.inner.try_close()
            }
            /// Consume and close the handle. On failure, `Drop` queues cleanup
            /// for a later operation or drain; use `try_close` to retain control.
            pub fn close(self) -> IoResult<()> {
                self.inner.close()
            }
        }
        /// An open directory. Use [`Self::close`] to check for close errors.
        #[derive(Debug)]
        pub struct $dir {
            inner: vfsi_sync::FsDir<$backend>,
        }
        impl $dir {
            /// Return the original path used to open this handle, even after a rename.
            pub fn path(&self) -> &std::path::Path {
                self.inner.path()
            }
            /// Whether explicit close has completed successfully on this handle.
            pub fn is_closed(&self) -> bool {
                self.inner.is_closed()
            }
            /// Try to close the handle and keep it available for cleanup on failure.
            pub fn try_close(&mut self) -> IoResult<()> {
                self.inner.try_close()
            }
            /// Consume and close the handle. On failure, `Drop` queues cleanup
            /// for a later operation or drain; use `try_close` to retain control.
            pub fn close(mut self) -> IoResult<()> {
                self.try_close()
            }
        }
    };
}
#[cfg(feature = "nfs")]
mod nfs {
    use super::*;
    use std::path::Path;
    owned_client!(Nfs, NfsFile, NfsDir, vfsi_nfs::NfsVecFs);
    /// Compatibility name for the connected NFS client.
    pub use self::Nfs as NfsClient;
}
#[cfg(feature = "nfs")]
pub use nfs::*;
#[cfg(all(feature = "posix", unix))]
mod posix {
    use super::*;
    use std::path::Path;
    owned_client!(Posix, PosixFile, PosixDir, vfsi_posix::PosixBackend);
    impl Posix {
        /// Access this existing host directory through kernel filesystem operations.
        /// Namespace rooting is not a security sandbox.
        pub fn new(root: impl AsRef<Path>) -> IoResult<Self> {
            vfsi_posix::rooted_client(root).map(|inner| Self { inner })
        }
    }
}
#[cfg(all(feature = "posix", unix))]
pub use posix::*;

#[cfg(all(feature = "uring", target_os = "linux"))]
mod uring {
    use super::*;
    use std::path::Path;
    owned_client!(Uring, UringFile, UringDir, vfsi_posix::PosixBackend);
    impl Uring {
        /// Open a Linux local backend with bounded io_uring descriptor batches.
        /// Setup errors are reported; no implicit syscall-backend fallback.
        pub fn new(root: impl AsRef<Path>) -> IoResult<Self> {
            Self::with_options(root, vfsi_uring::Options::default())
        }

        pub fn with_options(
            root: impl AsRef<Path>,
            options: vfsi_uring::Options,
        ) -> IoResult<Self> {
            Self::with_telemetry(root, options).map(|(client, _)| client)
        }

        /// Return actual ring submission counters alongside the opaque client.
        pub fn with_telemetry(
            root: impl AsRef<Path>,
            options: vfsi_uring::Options,
        ) -> IoResult<(Self, vfsi_uring::Telemetry)> {
            vfsi_uring::rooted_client(root, options)
                .map(|(inner, telemetry)| (Self { inner }, telemetry))
        }
    }
}
#[cfg(all(feature = "uring", target_os = "linux"))]
pub use uring::*;
