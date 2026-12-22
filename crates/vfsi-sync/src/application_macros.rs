//! Internal static forwarding templates shared by native and opaque clients.

#[doc(hidden)]
#[macro_export]
macro_rules! __vfsi_file_methods {
    ($file:ty) => {
        fn path(&self) -> &Path {
            <$file>::path(self)
        }
        fn try_close(&mut self) -> IoResult<()> {
            <$file>::try_close(self)
        }
        fn is_closed(&self) -> bool {
            <$file>::is_closed(self)
        }
        fn close(self) -> IoResult<()> {
            <$file>::close(self)
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __vfsi_client_methods {
    ($client:ty, $receiver:path, $vread_native:expr, $read_receiver:path,
     $vwrite_native:expr, $vwrite_all_native:expr, $metadata:expr,
     $write_receiver:path, $page_capacity:expr) => {
        $crate::__vfsi_client_methods!(
            $client, $receiver, $vread_native, $read_receiver, $vwrite_native,
            $vwrite_all_native, $metadata, $write_receiver, $page_capacity;
            vrename_native, vsymlink_native, vreadlink_native, vhardlink_native, vstatfs_native, vsetattrs_native,
            limits, vopen_native, vclose_native, vmkdir_native, vcopy_native, capabilities
        );
    };
    ($client:ty, $receiver:path, $vread_native:expr, $read_receiver:path,
     $vwrite_native:expr, $vwrite_all_native:expr, $metadata:expr,
     $write_receiver:path, $page_capacity:expr;
     $rename:ident, $symlink:ident, $readlink:ident, $hardlink:ident,
     $statfs:ident, $setattrs:ident, $limits:ident, $open:ident,
     $close:ident, $mkdir:ident, $copy:ident, $capabilities:ident) => {
        fn vrename_each(
            &self,
            pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
            options: vfsi_core::api::RenameMode,
        ) -> vfsi_core::EachResult<()> {
            <$client>::$rename($receiver(self), pairs, options)
        }
        fn vlist_pages_each(
            &self,
            paths: &[impl AsRef<Path>],
            cursors: Vec<Option<vfsi_core::api::DirectoryCursor>>,
            options: vfsi_core::api::ListDirOptions,
        ) -> vfsi_core::EachResult<vfsi_core::api::DirectoryPage> {
            <$client>::vlistdir_pages_impl($receiver(self), paths, cursors, options)
        }
        fn vwalk_pages_each<C: Into<vfsi_core::api::ListDirControl>>(
            &self,
            paths: &[impl AsRef<Path>],
            options: vfsi_core::api::ListDirOptions,
            callback: impl FnMut(usize, DirectoryListing) -> IoResult<C>,
        ) -> vfsi_core::EachResult<$crate::TraversalCompletion> {
            $crate::application::visit_directory_pages(
                paths,
                options,
                self.limits(),
                |paths| ($page_capacity)($receiver(self), paths),
                |path| {
                    let mut metadata = vfsi_core::internal::vec_result_slots(
                        vfsi_core::api::Vfsi::vattrs_each(self, &[path],
                            vfsi_core::api::AttrsOptions::new()
                                .with_fields(vfsi_core::api::Attributes::MODE)
                                .with_follow_final_symlink(false)),
                        1,
                    );
                    metadata.remove(0).and_then(|metadata| {
                        if metadata.is_dir() { Ok(()) } else {
                            Err(vfsi_core::OpError::failed(
                                vfsi_core::internal::errors::with_context(vfsi_core::internal::errors::from_errno(libc::ENOTDIR), "visit_dirs", path), None))
                        }
                    })
                },
                |paths, cursors, page_size, max_entries, follow_symlinks| {
                    <$client>::read_dir_pages_with_fields(
                        $receiver(self),
                        paths,
                        options.fields(),
                        cursors,
                        page_size,
                        max_entries,
                        follow_symlinks,
                    )
                },
                callback,
            )
        }
        fn vstream_each(
            &self,
            paths: &[impl AsRef<Path>],
            options: $crate::StreamOptions,
            callback: impl FnMut(usize, $crate::StreamChunk<'_>) -> IoResult<std::ops::ControlFlow<()>>,
        ) -> vfsi_core::EachResult<$crate::StreamCompletion> {
            $crate::application::stream_cohorts(
                self,
                paths,
                options,
                |files, offset, chunk| {
                    ($vread_native)(
                        $read_receiver(self),
                        files.iter().map(|file| vfsi_core::api::ReadOp::range(file, offset, chunk)),
                        vfsi_core::api::ReadOptions::new(),
                    )
                },
                callback,
            )
        }
        fn capabilities(&self) -> IoResult<vfsi_core::Capabilities> {
            <$client>::$capabilities($receiver(self))
        }
        fn vsymlink_each(&self, pairs: &[(impl AsRef<Path>, impl AsRef<Path>)]) -> vfsi_core::EachResult<()> {
            <$client>::$symlink($receiver(self), pairs)
        }
        fn vread_link_each(&self, paths: &[impl AsRef<Path>]) -> vfsi_core::EachResult<std::path::PathBuf> {
            <$client>::$readlink($receiver(self), paths)
        }
        fn vhard_link_each(&self, pairs: &[(impl AsRef<Path>, impl AsRef<Path>)]) -> vfsi_core::EachResult<()> {
            <$client>::$hardlink($receiver(self), pairs)
        }
        fn vfilesystem_stats_each(
            &self,
            targets: &[impl vfsi_core::AsTarget<Self::File>],
        ) -> vfsi_core::EachResult<vfsi_core::FilesystemStats> {
            <$client>::$statfs($receiver(self), targets)
        }
        fn vset_attrs_ops_each(
            &self,
            updates: &[vfsi_core::SetAttrsOp<impl vfsi_core::AsTarget<Self::File>>],
        ) -> vfsi_core::EachResult<()> {
            <$client>::$setattrs($receiver(self), updates)
        }
        fn vfsync_each(&self, files: &[&Self::File], mode: vfsi_core::api::SyncMode) -> vfsi_core::EachResult<()> {
            <$client>::vfsync_impl($receiver(self), files, mode)
        }
        fn vattrs_each(
            &self,
            paths: &[impl vfsi_core::AsTarget<Self::File>],
            options: vfsi_core::api::AttrsOptions,
        ) -> vfsi_core::EachResult<Attrs> {
            ($metadata)($receiver(self), paths, options)
        }
        fn limits(&self) -> ResourceLimits {
            <$client>::$limits($receiver(self))
        }

        fn vopen_dirs_each(&self, paths: &[impl AsRef<Path>]) -> vfsi_core::EachResult<Self::Dir> {
            <$client>::vopen_dirs_impl($receiver(self), paths)
        }
        fn vempty_open_dirs_each(&self, dirs: &[&Self::Dir], options: $crate::RemoveOptions) -> vfsi_core::EachResult<()> {
            <$client>::vempty_trees_impl($receiver(self), dirs, options.with_mode(vfsi_core::api::RemoveMode::Entry))
        }
        fn vopen_ops_each(&self, requests: &[OpenOp]) -> vfsi_core::EachResult<Self::File> {
            <$client>::$open($receiver(self), requests)
        }
        fn vread_ops_each<'a>(
            &self,
            ops: impl IntoIterator<Item = vfsi_core::api::ReadOp<'a, Self::File>>,
            options: vfsi_core::api::ReadOptions,
        ) -> vfsi_core::EachResult<vfsi_core::api::ReadOutput> {
            vfsi_core::api::internal::public_read_results(
                ($vread_native)($read_receiver(self), ops, options),
            )
        }
        fn vwrite_ops_each<'a>(
            &self,
            ops: impl AsRef<[vfsi_core::api::WriteOp<'a, Self::File>]>,
            options: vfsi_core::api::WriteOptions,
        ) -> vfsi_core::EachResult<WriteOutput> {
            let ops = ops.as_ref();
            let result = if options.write_all() {
                ($vwrite_all_native)($write_receiver(self), ops)
            } else {
                ($vwrite_native)($write_receiver(self), ops)
            };
            $crate::application::public_write_results(result)
        }
        fn vclose_each(&self, files: &mut [Self::File]) -> vfsi_core::EachResult<()> {
            <$client>::$close($receiver(self), files)
        }
        fn vmkdir_ops_each(&self, paths: &[vfsi_core::CreateDirOp<impl AsRef<Path>>]) -> vfsi_core::EachResult<()> {
            <$client>::$mkdir($receiver(self), paths)
        }

        fn vcopy_each(
            &self,
            pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
            options: vfsi_core::api::CopyOptions,
        ) -> vfsi_core::EachResult<()> {
            <$client>::$copy($receiver(self), pairs, options)
        }
        fn vremove_each(
            &self, paths: &[impl AsRef<Path>], options: impl Into<$crate::RemoveOptions>,
        ) -> vfsi_core::EachResult<()> {
            let options = options.into();
            // The backend accepts the scope separately from retry policy.
            let policy = options.with_mode(vfsi_core::api::RemoveMode::Entry);
            <$client>::vremove_impl($receiver(self), paths, options.mode(), policy)
        }
    };
}
