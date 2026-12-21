use super::*;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;

// abs_path cannot return an error. Keep invalid UTF-8 visible to path_string
// even when a later parent component would erase it.
fn normalize_smb_path(path: &Path) -> PathBuf {
    if path.to_str().is_none() {
        return OsString::from_vec(vec![0xff]).into();
    }
    OsString::from_vec(normalize_bytes(path_bytes(path))).into()
}

impl SmbVecFs {
    fn close_results<T>(
        &mut self,
        files: &[FileOperand],
        retain_receipts: bool,
        close: impl AsyncFn(usize, Arc<ShareSession>, FileId) -> (Option<T>, vfsi_core::OpResult<()>),
        mut store_metadata: impl FnMut(usize, T),
    ) -> vfsi_core::EachResult<()> {
        use vfsi_core::OpError;
        #[cfg(feature = "test-faults")]
        self.inject_open_fault(OpenFaultPoint::BeforeCloseDispatch { index: 0 })?;
        let mut seen = HashSet::new();
        let jobs = files.iter().enumerate().map(|(index, file)| {
            let close = &close;
            let prepared = file
                .fd()
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))
                .and_then(|fd| {
                    if files.len() > 1 && !seen.insert(fd) {
                        return Err(std::io::Error::from_raw_os_error(ERR_EBADF as i32));
                    }
                    if self.close_receipts.contains(&fd) {
                        return Ok(None);
                    }
                    self.open_files
                        .get(&fd)
                        .map(|open| Some((open.file_id, open.tree.clone())))
                        .ok_or_else(|| std::io::Error::from_raw_os_error(ERR_EBADF as i32))
                });
            #[cfg(feature = "test-faults")]
            let injector = self.fault_injector.clone();
            async move {
                let mut metadata = None;
                let result: vfsi_core::OpResult<()> = async {
                    let Some((file_id, tree)) = prepared.map_err(OpError::not_attempted)? else {
                        // A retry acknowledges session-owned cleanup and
                        // retires the token without sending another CLOSE.
                        return Ok(());
                    };
                    #[cfg(feature = "test-faults")]
                    if let Some(injector) = &injector {
                        injector
                            .check(&OpenFaultPoint::BeforeCloseItem { index })
                            .map_err(OpError::not_attempted)?;
                    }
                    let (captured, closed) = close(index, tree, file_id).await;
                    metadata = captured;
                    closed?;
                    #[cfg(feature = "test-faults")]
                    if let Some(injector) = &injector {
                        injector
                            .check(&OpenFaultPoint::AfterCloseReply { index })
                            .map_err(|error| OpError::unknown(error, None))?;
                    }
                    Ok(())
                }
                .await;
                (result, metadata)
            }
        });
        let outcomes = self.runtime.block_on(join_all(jobs));
        Ok(outcomes
            .into_iter()
            .zip(files)
            .enumerate()
            .map(|(index, ((outcome, metadata), file))| {
                if let Some(metadata) = metadata {
                    store_metadata(index, metadata);
                }
                if let Some(fd) = file.fd() {
                    match &outcome {
                        Ok(()) => {
                            self.open_files.remove(&fd);
                            self.close_receipts.remove(&fd);
                        }
                        Err(error) if error.state() != vfsi_core::FailureState::NotAttempted => {
                            // Submitted closes retain ownership until original-tree teardown.
                            if let Some(open) = self.open_files.remove(&fd) {
                                if retain_receipts {
                                    self.close_receipts.insert(fd);
                                }
                                self.deferred_closes.push(DeferredClose::new(
                                    open.tree,
                                    CloseState::NoReplay(open.file_id),
                                ));
                            }
                        }
                        Err(_) => {}
                    }
                }
                outcome
            })
            .collect())
    }

    fn retain_unsent_closes(&mut self, files: &[FileOperand]) {
        // Submitted failures have already moved to NoReplay. Keep cleanup
        // ownership of unsent slots without issuing another CLOSE here.
        for fd in files.iter().filter_map(FileOperand::fd) {
            self.close_receipts.remove(&fd);
            if let Some(open) = self.open_files.remove(&fd) {
                self.deferred_closes.push(DeferredClose::new(
                    open.tree,
                    CloseState::Ready(open.file_id),
                ));
            }
        }
    }

    pub(super) fn close_copy_sources(
        &mut self,
        files: Vec<FileOperand>,
        reads: &[vfsi_core::OpResult<Vec<u8>>],
        store_identity: impl FnMut(usize, IoResult<vfsi_core::FsObjId>),
    ) -> vfsi_core::EachResult<()> {
        let outcomes = self.close_results(
            &files,
            false,
            async |index, tree, file_id| {
                if reads[index].is_ok() {
                    let (identity, close) = tree.close_copy_source(file_id).await;
                    (Some(identity), close)
                } else {
                    (None, tree.close_file(file_id).await)
                }
            },
            store_identity,
        );
        self.retain_unsent_closes(&files);
        outcomes
    }

    fn close_files(
        &mut self,
        files: &[FileOperand],
        retain_receipts: bool,
    ) -> vfsi_core::EachResult<()> {
        self.close_results(
            files,
            retain_receipts,
            async |_, tree, file_id| (None, tree.close_file(file_id).await),
            |_, ()| {},
        )
    }
}

impl HandleBackend for SmbVecFs {
    fn vclose_impl(&mut self, files: &[FileOperand]) -> vfsi_core::EachResult<()> {
        self.close_files(files, true)
    }

    fn vclose_owned_impl(&mut self, files: Vec<FileOperand>) -> vfsi_core::EachResult<()> {
        let outcomes = self.close_files(&files, false);
        self.retain_unsent_closes(&files);
        outcomes
    }

    fn close_deferred(&mut self, file: &FileOperand) -> IoResult<()> {
        let fd = file
            .fd()
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        if self.close_receipts.remove(&fd) {
            return Ok(());
        }
        if self.open_files.contains_key(&fd) {
            self.close_impl(file)
        } else {
            self.drain_deferred_closes()
        }
    }

    fn capabilities(&self) -> Capabilities {
        if self.server_copy_enabled {
            Capabilities::SERVER_COPY
        } else {
            Capabilities::empty()
        }
    }

    fn abs_path(&self, path: &Path) -> PathBuf {
        let root_relative = if path.is_absolute() {
            path.strip_prefix("/").unwrap_or(path).to_path_buf()
        } else {
            self.cwd.join(path)
        };
        normalize_smb_path(&root_relative)
    }

    fn open_path_impl(
        &mut self,
        base: VfPathBase,
        pathname: &Path,
        flags: i32,
        mode: u32,
    ) -> IoResult<FileOperand> {
        validate_create_mode(flags, mode)?;
        let path = match base {
            VfPathBase::Abs => normalize_smb_path(pathname),
            VfPathBase::Cwd => self.abs_path(pathname),
        };
        let path_string = self.path_string(&path)?;
        let (file_id, size) = self.raw_open(&path_string, flags)?;
        #[cfg(feature = "test-faults")]
        if let Err(error) = self.inject_open_fault(OpenFaultPoint::BeforeRegister { index: 0 }) {
            let _ = self.close_temporary_handle(file_id);
            return Err(error);
        }
        let access_mode = flags & libc::O_ACCMODE;
        let open = SmbOpen {
            file_id,
            tree: self.tree.clone(),
            cur_offset: if flags & libc::O_APPEND != 0 { size } else { 0 },
            append: flags & libc::O_APPEND != 0,
            readable: access_mode != libc::O_WRONLY,
            writable: access_mode != libc::O_RDONLY,
        };
        match self.insert_open_file(open) {
            Ok(fd) => Ok(FileOperand::from_fd(fd)),
            Err(error) => {
                let _ = self.close_temporary_handle(file_id);
                Err(error)
            }
        }
    }

    fn close_impl(&mut self, file: &FileOperand) -> IoResult<()> {
        let result = vfsi_core::internal::collect_vec_result(
            self.close_files(std::slice::from_ref(file), false),
            1,
        )
        .map_err(vfsi_core::IndexedError::into_cause)
        .map(|_| ());
        if result.is_err() {
            // A scalar backend close consumes cleanup ownership even if
            // submission was rejected. Borrowed vclose keeps unsent handles.
            self.retain_unsent_closes(std::slice::from_ref(file));
        }
        result
    }

    fn vfsync_impl(
        &mut self,
        files: &[FileOperand],
        _mode: vfsi_core::api::SyncMode,
    ) -> vfsi_core::EachResult<()> {
        use vfsi_core::OpError;
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let connection = self.client.connection_mut().clone();
        let tree_id = self.tree.tree_id;
        let mut output: Vec<_> = (0..files.len()).map(|_| None).collect();
        let mut indices = Vec::with_capacity(files.len());
        let mut jobs = Vec::with_capacity(files.len());
        for (index, file) in files.iter().enumerate() {
            let prepared = file
                .fd()
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))
                .and_then(|fd| self.live_file(fd).map(|open| open.file_id));
            match prepared {
                Err(error) => output[index] = Some(Err(OpError::not_attempted(error))),
                Ok(file_id) => {
                    indices.push(index);
                    let connection = connection.clone();
                    #[cfg(feature = "test-faults")]
                    let injector = self.fault_injector.clone();
                    jobs.push(async move {
                        #[cfg(feature = "test-faults")]
                        if let Some(injector) = &injector {
                            injector
                                .check(&OpenFaultPoint::BeforeSyncDispatch { index })
                                .map_err(OpError::not_attempted)?;
                        }
                        let result = flush_file(connection, tree_id, file_id).await;
                        #[cfg(feature = "test-faults")]
                        if result.is_ok()
                            && let Some(injector) = &injector
                        {
                            injector
                                .check(&OpenFaultPoint::AfterSyncReply { index })
                                .map_err(|cause| OpError::unknown(cause, None))?;
                        }
                        result
                    });
                }
            }
        }
        for (index, result) in indices
            .into_iter()
            .zip(self.runtime.block_on(join_all(jobs)))
        {
            output[index] = Some(result);
        }
        Ok(output
            .into_iter()
            .map(|slot| slot.expect("every flush input assigned"))
            .collect())
    }

    fn chdir(&mut self, path: &Path) -> IoResult<()> {
        let attrs = self.stat_impl(path)?;
        if attrs.ftype != VfType::Directory {
            return Err(std::io::Error::from_raw_os_error((ERR_NOTDIR) as i32));
        }
        self.cwd = self.abs_path(path);
        Ok(())
    }

    fn getcwd(&self) -> PathBuf {
        Path::new("/").join(&self.cwd)
    }

    fn seek_raw_impl(
        &mut self,
        file: &FileOperand,
        offset: i64,
        whence: SeekFrom,
    ) -> IoResult<i64> {
        let fd = file
            .fd()
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        let open = self.live_file(fd)?;
        let base = match whence {
            SeekFrom::Set => 0,
            SeekFrom::Cur => open.cur_offset,
            SeekFrom::End => self
                .query_size_outcome(open.file_id)
                .map_err(OpError::into_cause)?,
            _ => return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput)),
        };
        let new = vfsi_sync::backend::helpers::checked_seek_offset(base, offset)?;
        self.open_files
            .get_mut(&fd)
            .expect("descriptor validated")
            .cur_offset = new as u64;
        Ok(new)
    }
    fn read_file_impl(&mut self, file: &FileOperand, max_bytes: usize) -> IoResult<Vec<u8>> {
        vfsi_sync::backend::helpers::native_read_file_impl_default(self, file, max_bytes)
    }
    fn open_impl(&mut self, request: &OpenOp) -> IoResult<FileOperand> {
        vfsi_sync::backend::helpers::native_open_impl_default(self, request)
    }
    fn read_impl(&mut self, request: &ReadOp) -> IoResult<ReadOutput> {
        vfsi_sync::backend::helpers::native_read_impl_default(self, request)
    }
    fn read_into_impl(&mut self, request: &ReadOp, buffer: &mut [u8]) -> IoResult<ReadIntoResult> {
        vfsi_sync::backend::helpers::native_read_into_impl_default(self, request, buffer)
    }
    fn write_impl(&mut self, request: WriteOp<&FileOperand, &[u8]>) -> IoResult<WriteOutput> {
        vfsi_sync::backend::helpers::native_write_impl_default(self, request)
    }
    fn seek_impl(&mut self, file: &FileOperand, position: std::io::SeekFrom) -> IoResult<u64> {
        vfsi_sync::backend::helpers::native_seek_impl_default(self, file, position)
    }
    fn metadata_impl(
        &mut self,
        target: Target<'_, FileOperand>,
        options: vfsi_core::api::AttrsOptions,
    ) -> IoResult<VfAttrs> {
        vfsi_sync::backend::helpers::native_metadata_impl_default(self, target, options)
    }
    fn set_attributes_impl(
        &mut self,
        update: &SetAttrsOp<Target<'_, FileOperand>>,
    ) -> IoResult<()> {
        vfsi_sync::backend::helpers::native_set_attributes_impl_default(self, update)
    }
    fn vsetattrs_impl(
        &mut self,
        updates: &[SetAttrsOp<Target<'_, FileOperand>>],
    ) -> vfsi_core::EachResult<()> {
        vfsi_sync::backend::helpers::vsetattrs_typed_default(self, updates)
    }
}
