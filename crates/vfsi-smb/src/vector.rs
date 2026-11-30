use super::*;

impl SmbVecFs {
    fn read_whole_paths(
        &mut self,
        files: &[FileOperand],
        options: ReadAllOptions,
        close: impl FnMut(
            &mut Self,
            usize,
            Vec<FileOperand>,
            &[usize],
            &[vfsi_core::OpResult<Vec<u8>>],
        ) -> vfsi_core::VecResult<()>,
    ) -> vfsi_core::VecResult<Vec<u8>> {
        let memory = options
            .max_total_bytes()
            .clamp(1, DEFAULT_READ_ALLV_MAX_TOTAL_BYTES);
        let negotiated = self
            .client
            .params()
            .map_or(65_536, |params| params.max_read_size as usize)
            .max(1);
        let chunk = memory.min(1024 * 1024).min(negotiated);
        let mut recovery = connection::PathReadRecovery::default();
        vfsi_sync::backend::helpers::read_all_pinned_paths_with_open_and_close(
            self,
            files,
            options,
            |pending, remaining| {
                let count = pending.min((memory / chunk).max(1)).min(remaining.max(1));
                (count, chunk.min((remaining / count).max(1)))
            },
            |backend, requests| backend.open_with_recovery(requests, &mut recovery),
            close,
        )
    }

    /// Collect buffered copies and capture identity from the handles that
    /// supplied their bytes, before those temporary handles are closed.
    #[doc(hidden)]
    pub fn read_copy_sources(
        &mut self,
        files: &[FileOperand],
        options: ReadAllOptions,
        identities: &mut [Option<VfResult<vfsi_core::FsObjId>>],
    ) -> vfsi_core::VecResult<Vec<u8>> {
        if files.len() != identities.len() {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        self.read_whole_paths(files, options, |backend, base, handles, indices, reads| {
            backend.close_copy_sources(handles, reads, |local, identity| {
                identities[base + indices[local]] = Some(identity);
            })
        })
    }

    fn listdir_page_outcome(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        cursor: Option<DirPageCursor>,
        page_size: usize,
        follow_symlinks: bool,
    ) -> vfsi_core::OpResult<(Vec<VfAttrs>, Option<DirPageCursor>)> {
        if !follow_symlinks && cursor.is_none() {
            // Ordinary SMB path opens do not guarantee no-follow for every component.
            return Err(vfsi_core::OpError::not_attempted(
                std::io::ErrorKind::Unsupported.into(),
            ));
        }
        self.read_directory_page_outcome(dir, masks, cursor, page_size, false)
    }

    fn copy_extent_results(
        &mut self,
        pairs: &[ExtentPair],
        allow_server: bool,
    ) -> Vec<vfsi_core::OpResult<()>> {
        let mut fatal: Option<Arc<std::io::Error>> = None;
        pairs
            .iter()
            .map(|pair| {
                if let Some(cause) = &fatal {
                    return Err(vfsi_core::OpError::not_attempted(
                        vfsi_core::internal::errors::from_shared(cause),
                    ));
                }
                let result =
                    self.copy_extent_with_strategy(pair, allow_server && self.server_copy_enabled);
                result.map_err(|mut error| {
                    if error.state() == vfsi_core::FailureState::Unknown
                        || self.client.is_disconnected()
                    {
                        fatal = Some(vfsi_core::internal::errors::share_op_cause(&mut error));
                    }
                    error
                })
            })
            .collect()
    }

    fn open_with_recovery(
        &mut self,
        requests: &[OpenOp],
        recovery: &mut connection::PathReadRecovery,
    ) -> vfsi_core::VecResult<FileOperand> {
        if !requests.is_empty()
            && self.client.is_disconnected()
            && self.can_recover_path_read(&SmbError::Disconnected)
            && requests
                .iter()
                .all(|request| request.is_positioned_io() && request.flags() == OpenFlags::READ)
        {
            // Reattach before a new implicit read submits any CREATE.
            recovery.reattach(self)?;
        }
        vfsi_sync::backend::helpers::vopen_typed_default(self, requests)
    }
}

impl VectorBackend for SmbVecFs {
    fn vopen_impl(&mut self, requests: &[OpenOp]) -> vfsi_core::VecResult<FileOperand> {
        self.open_with_recovery(requests, &mut connection::PathReadRecovery::default())
    }

    fn vread_all_with_options_impl(
        &mut self,
        files: &[FileOperand],
        options: ReadAllOptions,
    ) -> vfsi_core::VecResult<Vec<u8>> {
        self.read_whole_paths(files, options, |backend, _, handles, _, _| {
            backend.vclose_owned_impl(handles)
        })
    }

    fn vopen_raw_impl(
        &mut self,
        paths: &[&Path],
        flags: &[i32],
        modes: &[u32],
    ) -> vfsi_core::VecResult<FileOperand> {
        self.vopen_preflight_impl(paths, flags, modes)?;
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let _ = self.drain_deferred_closes();
        use vfsi_core::OpError;
        let resolved: Vec<PathBuf> = paths.iter().map(|path| self.abs_path(path)).collect();
        let concurrent = !self.tree.is_dfs && paths_are_independent(&resolved);
        let connection = self.client.connection_mut().clone();
        #[cfg(feature = "test-faults")]
        let tree = self.tree.clone();
        let tree_id = self.tree.tree_id;
        #[cfg(feature = "test-faults")]
        self.inject_open_fault(OpenFaultPoint::BeforeDispatch { chunk: 0 })?;
        let requests = resolved.iter().zip(flags).zip(modes).enumerate().map(
            |(index, ((path, flags), mode))| {
                validate_create_mode(*flags, *mode, index)
                    .and_then(|()| self.path_string(path))
                    .and_then(|path| self.open_request(&path, *flags))
                    .map_err(OpError::not_attempted)
            },
        );
        let malformed_create = std::cell::Cell::new(false);
        #[cfg(feature = "test-faults")]
        let injector = self.fault_injector.clone();
        let jobs = requests.enumerate().map(|(index, request)| {
            let connection = connection.clone();
            let malformed_create = &malformed_create;
            #[cfg(feature = "test-faults")]
            let injector = injector.clone();

            async move {
                let request = request?;
                let frame = connection
                    .execute(Command::Create, &request, Some(tree_id))
                    .await
                    .map_err(|error| request_wire_error(error, Some(index)))?;
                let response = protocol::decode_standalone_create(&frame, index, |body| {
                    #[cfg(feature = "test-faults")]
                    if injector.as_ref().is_some_and(|injector| {
                        injector
                            .check(&OpenFaultPoint::MalformedSmbCreateReply { index })
                            .is_err()
                    }) {
                        return &[];
                    }
                    body
                })
                .map_err(|error| {
                    if vfsi_core::transport_kind(&error)
                        == Some(vfsi_core::TransportKind::InvalidReply)
                    {
                        malformed_create.set(true);
                    }
                    protocol::wire_failure(error, None)
                })?;
                Ok::<_, OpError>((response.file_id, response.end_of_file))
            }
        });
        let results = self.runtime.block_on(async {
            if concurrent {
                return join_all(jobs).await;
            }
            // Keep the existing alias/DFS scheduling policy. Each input still
            // has its own outcome, and ordinary failures do not stop siblings.
            let mut results = Vec::with_capacity(paths.len());
            for job in jobs {
                let mut result = job.await;
                let fatal = result
                    .as_mut()
                    .err()
                    .filter(|error| error.state() == vfsi_core::FailureState::Unknown)
                    .map(vfsi_core::internal::errors::share_op_cause);
                results.push(result);
                if let Some(cause) = fatal {
                    // Do not even construct requests for an untouched suffix.
                    results.extend((results.len()..paths.len()).map(|_| {
                        Err(OpError::not_attempted(
                            vfsi_core::internal::errors::from_shared(&cause),
                        ))
                    }));
                    break;
                }
            }
            results
        });
        if malformed_create.get() {
            // Wait for confirmed siblings before retiring the shared epoch
            // so ordinary server errors and the unsent suffix keep their
            // original outcomes. No successful handle survives retirement.
            self.tree.retire();
            return Ok(results
                .into_iter()
                .map(|result| {
                    result.and_then(|_| {
                        Err(OpError::failed(
                            vfsi_core::internal::errors::transport(
                                vfsi_core::TransportKind::Connection,
                                "SMB CREATE handle invalidated by session retirement",
                            ),
                            None,
                        ))
                    })
                })
                .collect());
        }
        #[cfg(feature = "test-faults")]
        if let Err(error) = self.inject_open_fault(OpenFaultPoint::AfterReply { chunk: 0 }) {
            let closes = results.iter().filter_map(|result| {
                result.as_ref().ok().map(|(file_id, _)| {
                    let tree = tree.clone();
                    let file_id = *file_id;
                    async move {
                        let result = tree.close_file(file_id).await;
                        (file_id, result)
                    }
                })
            });
            for (file_id, result) in self.runtime.block_on(join_all(closes)) {
                if let Err(error) = result {
                    self.deferred_closes.push(DeferredClose::new(
                        self.tree.clone(),
                        CloseState::after_failure(file_id, &error),
                    ));
                }
            }
            let affected = results.iter().filter(|result| !matches!(result, Err(error) if error.state() == vfsi_core::FailureState::NotAttempted)).count();
            let mut causes = vfsi_core::internal::errors::fanout(error, affected);
            return Ok(results
                .into_iter()
                .map(|result| match result {
                    Err(error) if error.state() == vfsi_core::FailureState::NotAttempted => {
                        Err(error)
                    }
                    _ => Err(OpError::unknown(
                        causes.next().expect("affected OPEN cause"),
                        None,
                    )),
                })
                .collect());
        }
        let mut output = Vec::with_capacity(paths.len());
        for (flags, result) in flags.iter().zip(results) {
            #[cfg(feature = "test-faults")]
            let index = output.len();
            let (file_id, size) = match result {
                Ok(value) => value,
                Err(error) => {
                    output.push(Err(error));
                    continue;
                }
            };
            #[cfg(feature = "test-faults")]
            if let Err(error) = self.inject_open_fault(OpenFaultPoint::AfterOpenReply { index }) {
                let _ = self.close_temporary_handle(file_id);
                output.push(Err(OpError::unknown(error, None)));
                continue;
            }
            #[cfg(feature = "test-faults")]
            if let Err(error) = self.inject_open_fault(OpenFaultPoint::BeforeRegister { index }) {
                let _ = self.close_temporary_handle(file_id);
                output.push(Err(OpError::failed(error, None)));
                continue;
            }
            let access_mode = *flags & libc::O_ACCMODE;
            let fd = match self.insert_open_file(SmbOpen {
                file_id,
                tree: self.tree.clone(),
                cur_offset: if *flags & libc::O_APPEND != 0 {
                    size
                } else {
                    0
                },
                append: *flags & libc::O_APPEND != 0,
                readable: access_mode != libc::O_WRONLY,
                writable: access_mode != libc::O_RDONLY,
            }) {
                Ok(fd) => fd,
                Err(error) => {
                    let _ = self.close_temporary_handle(file_id);
                    output.push(Err(OpError::failed(error, None)));
                    continue;
                }
            };
            let file = FileOperand::from_fd(fd);
            #[cfg(feature = "test-faults")]
            if let Err(error) = self.inject_open_fault(OpenFaultPoint::AfterRegister { index }) {
                let _ = self.close_impl(&file);
                output.push(Err(OpError::failed(error, None)));
                continue;
            }
            output.push(Ok(file));
        }
        Ok(output)
    }

    fn before_open_cleanup(&mut self, _index: usize, _file: &FileOperand) -> VfResult<()> {
        #[cfg(feature = "test-faults")]
        self.inject_open_fault(OpenFaultPoint::BeforeCleanup { index: _index })?;
        Ok(())
    }

    fn vread_impl(&mut self, reads: &[ReadOp]) -> vfsi_core::VecResult<ReadOutput> {
        self.read_results(reads)
    }

    fn vwrite_impl(
        &mut self,
        writes: &[WriteOp<&FileOperand, &[u8]>],
    ) -> vfsi_core::VecResult<WriteOutput> {
        self.write_results(writes)
    }

    fn vgetattrs_impl(&mut self, attrs: &mut [VfAttrs]) -> vfsi_core::VecResult<()> {
        use vfsi_core::OpError;
        let classify = |error: std::io::Error| {
            if vfsi_core::transport_kind(&(error)).is_some() {
                OpError::unknown(error, None)
            } else {
                OpError::failed(error, None)
            }
        };
        let mut recovery = connection::PathReadRecovery::default();
        if attrs.len() > 1 && !self.tree.is_dfs && attrs.iter().all(|attr| !attr.file.is_fd()) {
            let connection = self.client.connection_mut().clone();
            let tree = self.tree.clone();
            let mut outcomes: Vec<Option<vfsi_core::OpResult<()>>> =
                (0..attrs.len()).map(|_| None).collect();
            let mut indices = Vec::with_capacity(attrs.len());
            let mut jobs = Vec::with_capacity(attrs.len());
            for (index, attr) in attrs.iter().enumerate() {
                match self
                    .file_path(&attr.file)
                    .and_then(|path| self.path_string(&path))
                {
                    Ok(path) => {
                        indices.push(index);
                        let tree = tree.clone();
                        let mut connection = connection.clone();
                        jobs.push(async move { tree.stat(&mut connection, &path).await });
                    }
                    Err(error) => outcomes[index] = Some(Err(OpError::not_attempted(error))),
                }
            }
            let results = self.runtime.block_on(join_all(jobs));
            let disconnected = self.client.is_disconnected();
            for (index, result) in indices.into_iter().zip(results) {
                let result = (|| {
                    let info = match result {
                        Ok(info) => info,
                        // Rebuild a path only for failed/reparse inputs; do not
                        // clone every successful request's path for bookkeeping.
                        Err(ref error) if disconnected && self.can_recover_path_read(error) => {
                            let path = self
                                .file_path(&attrs[index].file)
                                .and_then(|path| self.path_string(&path))?;
                            self.client_stat_with_recovery(&path, &mut recovery)?
                        }
                        Err(error) => return Err(smb_error(error, index)),
                    };
                    if info.attributes.0 & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                        let path = self
                            .file_path(&attrs[index].file)
                            .and_then(|path| self.path_string(&path))?;
                        self.follow_stat_link(&path, info)
                    } else {
                        Ok(info)
                    }
                })();
                outcomes[index] = Some(
                    result
                        .map(|info| Self::fill_attrs(&mut attrs[index], &info))
                        .map_err(classify),
                );
            }
            return Ok(outcomes
                .into_iter()
                .map(|slot| slot.expect("every SMB metadata input assigned"))
                .collect());
        }
        let mut outcomes = Vec::with_capacity(attrs.len());
        for attr in attrs.iter_mut() {
            let retained = if let FileOperand::Fd(fd) = attr.file {
                match self.live_file(fd) {
                    Ok(open) => Some(open.file_id),
                    Err(cause) => {
                        outcomes.push(Err(OpError::not_attempted(cause)));
                        continue;
                    }
                }
            } else {
                None
            };
            let path = if retained.is_none() {
                match self
                    .file_path(&attr.file)
                    .and_then(|path| self.path_string(&path))
                {
                    Ok(path) => Some(path),
                    Err(cause) => {
                        outcomes.push(Err(OpError::not_attempted(cause)));
                        continue;
                    }
                }
            } else {
                None
            };
            let result = (|| {
                if let Some(file_id) = retained {
                    let info = self.query_handle_info(file_id)?;
                    Self::fill_attrs(attr, &info);
                } else {
                    let info = self.client_stat_with_recovery(
                        path.as_deref().expect("path preflighted"),
                        &mut recovery,
                    )?;
                    Self::fill_attrs(attr, &info);
                }
                Ok(())
            })();
            outcomes.push(result.map_err(classify));
        }
        Ok(outcomes)
    }

    fn vgetattrs_nofollow_impl(&mut self, attrs: &mut [VfAttrs]) -> vfsi_core::VecResult<()> {
        if attrs.is_empty() {
            Ok(Vec::new())
        } else {
            // Preserve the existing unsupported guarantee for Samba servers
            // that ignore FILE_OPEN_REPARSE_POINT; do not fabricate lstat data.
            Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
        }
    }

    fn exists_impl(&mut self, path: &Path) -> VfResult<bool> {
        let path = self.local_path_string(path)?;
        match self.client_stat(&path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn file_type_impl(&mut self, path: &Path) -> VfResult<VfType> {
        let path = self.local_path_string(path)?;
        let info = self.client_stat(&path)?;
        Ok(if info.is_directory {
            VfType::Directory
        } else {
            VfType::Regular
        })
    }

    fn vsetattrs_raw_impl(&mut self, attrs: &[VfAttrs]) -> vfsi_core::VecResult<()> {
        use vfsi_core::OpError;
        let mut unavailable: Option<Arc<std::io::Error>> = None;
        Ok(attrs
            .iter()
            .enumerate()
            .map(|(index, attrs)| {
                let settable = AttrMask::SIZE | AttrMask::ATIME | AttrMask::MTIME;
                if !attrs.masks.difference(settable).is_empty() {
                    return Err(OpError::not_attempted(std::io::Error::from(
                        std::io::ErrorKind::Unsupported,
                    )));
                }
                if attrs.masks.is_empty() {
                    return Ok(());
                }
                let retained = if let FileOperand::Fd(fd) = attrs.file {
                    Some(self.live_file(fd).map_err(OpError::not_attempted)?.file_id)
                } else {
                    None
                };
                let path = if retained.is_none() {
                    Some(
                        self.file_path(&attrs.file)
                            .and_then(|path| self.path_string(&path))
                            .map_err(OpError::not_attempted)?,
                    )
                } else {
                    None
                };
                if attrs.masks.contains(AttrMask::SIZE) {
                    Self::file_end_of_file(attrs.size).map_err(OpError::not_attempted)?;
                }
                // Convert both timestamps before SIZE can mutate the file.
                // Zero leaves the corresponding SMB timestamp unchanged.
                let atime = if attrs.masks.contains(AttrMask::ATIME) {
                    Self::filetime_value(attrs.atime_sec, attrs.atime_nsec)
                        .map_err(OpError::not_attempted)?
                } else {
                    0
                };
                let mtime = if attrs.masks.contains(AttrMask::MTIME) {
                    Self::filetime_value(attrs.mtime_sec, attrs.mtime_nsec)
                        .map_err(OpError::not_attempted)?
                } else {
                    0
                };
                if let Some(cause) = &unavailable {
                    return Err(OpError::not_attempted(
                        vfsi_core::internal::errors::from_shared(cause),
                    ));
                }
                let size = attrs.masks.contains(AttrMask::SIZE).then_some(attrs.size);
                let update_handle = |backend: &mut Self, id| {
                    if let Some(size) = size {
                        backend.set_size_outcome(id, size, index)?;
                    }
                    if atime != 0 || mtime != 0 {
                        backend
                            .set_times_handle(id, atime, mtime, index)
                            .map_err(|error| {
                                if size.is_some() {
                                    after_prior_dispatch(error)
                                } else {
                                    error
                                }
                            })?;
                    }
                    Ok(())
                };
                if let Some(id) = retained {
                    update_handle(self, id)
                } else {
                    let path = path.as_deref().expect("path preflighted");
                    if size.is_some() {
                        // Keep size and timestamps on the same file even if
                        // the pathname is replaced between SET_INFO calls.
                        self.with_temporary_write_handle(path, update_handle)
                    } else {
                        self.set_times_path(path, atime, mtime, index)
                    }
                }
                .map_err(|mut error| {
                    if error.state() == vfsi_core::FailureState::Unknown
                        || self.client.is_disconnected()
                    {
                        unavailable = Some(vfsi_core::internal::errors::share_op_cause(&mut error));
                    }
                    error
                })
            })
            .collect())
    }

    fn vsetattrs_raw_nofollow_impl(&mut self, attrs: &[VfAttrs]) -> vfsi_core::VecResult<()> {
        Ok(attrs
            .iter()
            .map(|attrs| {
                if attrs.masks.is_empty() {
                    Ok(())
                } else {
                    Err(vfsi_core::OpError::not_attempted(std::io::Error::from(
                        std::io::ErrorKind::Unsupported,
                    )))
                }
            })
            .collect())
    }

    fn listdir_impl(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        max_count: usize,
        recursive: bool,
    ) -> VfResult<Vec<VfAttrs>> {
        let mut entries = Vec::new();
        self.visit_directory_entries(dir, masks, max_count, recursive, |entry| {
            entries.push(entry);
            true
        })?;
        Ok(entries)
    }

    fn listdir_budgeted_impl(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        budget: &mut vfsi_core::internal::TraversalBudget,
        budget_operation: Option<&'static str>,
    ) -> VfResult<Vec<VfAttrs>> {
        vfsi_sync::backend::helpers::collect_streamed_directory_entries(
            self,
            dir,
            masks,
            budget,
            budget_operation,
        )
    }

    fn visit_dir_impl(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        max_entries: usize,
        visit: &mut dyn FnMut(&VfAttrs) -> bool,
    ) -> VfResult<()> {
        self.visit_directory_entries(dir, masks, max_entries, false, |entry| visit(&entry))
    }

    fn listdir_page_impl(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        cursor: Option<DirPageCursor>,
        page_size: usize,
        _max_entries: usize,
        follow_symlinks: bool,
    ) -> VfResult<(Vec<VfAttrs>, Option<DirPageCursor>)> {
        self.listdir_page_outcome(dir, masks, cursor, page_size, follow_symlinks)
            .map_err(vfsi_core::OpError::into_cause)
    }

    fn vlistdir_pages_impl(
        &mut self,
        dirs: &[&Path],
        masks: AttrMask,
        cursors: Vec<Option<DirPageCursor>>,
        page_size: usize,
        _max_entries: usize,
        follow_symlinks: bool,
    ) -> vfsi_core::VecResult<BackendDirectoryPage> {
        vfsi_sync::backend::helpers::collect_directory_page_outcomes(
            dirs,
            cursors,
            page_size,
            |dir, cursor| self.listdir_page_outcome(dir, masks, cursor, page_size, follow_symlinks),
        )
    }

    fn vrename_impl(&mut self, pairs: &[(FileOperand, FileOperand)]) -> vfsi_core::VecResult<()> {
        use vfsi_core::OpError;
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        self.drain_deferred_closes()?;
        let mut slots = (0..pairs.len()).map(|_| None).collect::<Vec<_>>();
        let mut indices = Vec::with_capacity(pairs.len());
        let mut prepared = Vec::with_capacity(pairs.len());
        let mut dependency_paths = Vec::with_capacity(pairs.len() * 2);
        for (index, (source, destination)) in pairs.iter().enumerate() {
            let request = (|| {
                let source_path = self.file_path(source)?;
                let destination_path = self.file_path(destination)?;
                let source = self.path_string(&source_path)?;
                let destination = self.path_string(&destination_path)?;
                let mut create =
                    protocol::mutation_create_request(self.open_request(&source, libc::O_RDONLY)?);
                // Match the SDK's rename access requirements; no data-read or
                // SYNCHRONIZE grant is required for this compound.
                create.desired_access = FileAccessMask::new(
                    FileAccessMask::DELETE | FileAccessMask::FILE_READ_ATTRIBUTES,
                );
                dependency_paths.extend([source_path, destination_path]);
                Ok((destination, create))
            })();
            match request {
                Ok(request) => {
                    indices.push(index);
                    prepared.push(request);
                }
                Err(cause) => slots[index] = Some(Err(OpError::not_attempted(cause))),
            }
        }
        let connection = self.client.connection_mut().clone();
        let tree = self.tree.clone();
        if prepared.len() > 1 && paths_are_independent(&dependency_paths) {
            let jobs =
                indices
                    .iter()
                    .copied()
                    .zip(prepared)
                    .map(|(index, (destination, create))| {
                        let connection = connection.clone();
                        let tree = tree.clone();
                        #[cfg(feature = "test-faults")]
                        let injector = self.fault_injector.clone();
                        async move {
                            #[cfg(not(feature = "test-faults"))]
                            let _ = index;
                            #[cfg(feature = "test-faults")]
                            if let Some(injector) = &injector
                                && let Err(cause) = injector
                                    .check(&OpenFaultPoint::BeforeRenameCompound { first: index })
                            {
                                return protocol::CompoundOutcome {
                                    result: Err(OpError::not_attempted(cause)),
                                    deferred_close: None,
                                };
                            }
                            let outcome = protocol::rename_entry_on_connection(
                                connection,
                                tree.clone(),
                                create,
                                &destination,
                            )
                            .await;
                            let result = outcome.result;
                            #[cfg(feature = "test-faults")]
                            let result = result.and_then(|()| {
                                if let Some(injector) = &injector {
                                    injector
                                        .check(&OpenFaultPoint::AfterRenameCompoundReply {
                                            first: index,
                                        })
                                        .map_err(|cause| OpError::unknown(cause, None))?;
                                }
                                Ok(())
                            });
                            protocol::CompoundOutcome {
                                result,
                                deferred_close: outcome.deferred_close,
                            }
                        }
                    });
            let outcomes = self.runtime.block_on(join_all(jobs));
            protocol::queue_deferred_closes(&outcomes, &mut self.deferred_closes, |state| {
                DeferredClose::new(self.tree.clone(), state)
            });
            for (index, outcome) in indices.into_iter().zip(outcomes) {
                slots[index] = Some(outcome.result);
            }
        } else {
            let mut unavailable: Option<Arc<std::io::Error>> = None;
            for (index, (destination, create)) in indices.into_iter().zip(prepared) {
                #[cfg(feature = "test-faults")]
                if unavailable.is_none()
                    && let Err(mut cause) = self
                        .inject_open_fault(OpenFaultPoint::BeforeRenameCompound { first: index })
                {
                    if vfsi_core::transport_kind(&cause).is_some() {
                        unavailable = Some(vfsi_core::internal::errors::share_in_place(&mut cause));
                    }
                    slots[index] = Some(Err(OpError::not_attempted(cause)));
                    continue;
                }
                let mut result = if let Some(cause) = &unavailable {
                    slots[index] = Some(Err(OpError::not_attempted(
                        vfsi_core::internal::errors::from_shared(cause),
                    )));
                    continue;
                } else {
                    let outcome = self.runtime.block_on(protocol::rename_entry_on_connection(
                        connection.clone(),
                        tree.clone(),
                        create,
                        &destination,
                    ));
                    if let Some(file_id) = outcome.deferred_close {
                        self.deferred_closes
                            .push(DeferredClose::new(self.tree.clone(), file_id));
                    }
                    outcome.result
                };
                #[cfg(feature = "test-faults")]
                {
                    result = result.and_then(|()| {
                        self.inject_open_fault(OpenFaultPoint::AfterRenameCompoundReply {
                            first: index,
                        })
                        .map_err(|cause| OpError::unknown(cause, None))
                    });
                }
                if let Err(error) = &mut result
                    && error.state() == vfsi_core::FailureState::Unknown
                {
                    unavailable = Some(vfsi_core::internal::errors::share_op_cause(error));
                }
                slots[index] = Some(result);
            }
        }
        Ok(slots
            .into_iter()
            .map(|slot| slot.expect("all SMB rename inputs assigned"))
            .collect())
    }

    fn vremove_impl(&mut self, files: &[FileOperand]) -> vfsi_core::VecResult<()> {
        use vfsi_core::OpError;
        let mut slots = (0..files.len()).map(|_| None).collect::<Vec<_>>();
        let mut prepared = Vec::new();
        for (index, file) in files.iter().enumerate() {
            let request = (|| {
                let path = self.file_path(file)?;
                let wire = self.path_string(&path)?;
                let create = mutation_create_request(self.open_request(&wire, libc::O_RDONLY)?);
                Ok((path, create))
            })();
            match request {
                Ok((path, create)) => prepared.push((index, path, create)),
                Err(cause) => slots[index] = Some(Err(OpError::not_attempted(cause))),
            }
        }
        let paths: Vec<_> = prepared.iter().map(|(_, path, _)| path.clone()).collect();
        let connection = self.client.connection_mut().clone();
        let tree = self.tree.clone();
        if prepared.len() > 1 && paths_are_independent(&paths) {
            let jobs = prepared.into_iter().map(|(index, _, create)| {
                let connection = connection.clone();
                let tree = tree.clone();
                #[cfg(feature = "test-faults")]
                let injector = self.fault_injector.clone();
                async move {
                    #[cfg(feature = "test-faults")]
                    if let Some(injector) = &injector
                        && let Err(cause) =
                            injector.check(&OpenFaultPoint::BeforeRemoveCompound { first: index })
                    {
                        return (
                            index,
                            protocol::CompoundOutcome {
                                result: Err(OpError::not_attempted(cause)),
                                deferred_close: None,
                            },
                        );
                    }
                    let outcome =
                        delete_entry_on_connection(connection, tree.clone(), create).await;
                    let result = outcome.result;
                    #[cfg(feature = "test-faults")]
                    let result = result.and_then(|()| {
                        if let Some(injector) = &injector {
                            injector
                                .check(&OpenFaultPoint::AfterRemoveCompoundReply { first: index })
                                .map_err(|cause| OpError::unknown(cause, None))?;
                        }
                        Ok(())
                    });
                    (
                        index,
                        protocol::CompoundOutcome {
                            result,
                            deferred_close: outcome.deferred_close,
                        },
                    )
                }
            });
            for (index, outcome) in self.runtime.block_on(join_all(jobs)) {
                if let Some(id) = outcome.deferred_close {
                    self.deferred_closes
                        .push(DeferredClose::new(self.tree.clone(), id));
                }
                slots[index] = Some(outcome.result);
            }
        } else {
            let mut fatal: Option<Arc<std::io::Error>> = None;
            for (index, _, create) in prepared {
                if let Some(cause) = &fatal {
                    slots[index] = Some(Err(OpError::not_attempted(
                        vfsi_core::internal::errors::from_shared(cause),
                    )));
                    continue;
                }
                #[cfg(feature = "test-faults")]
                if let Err(cause) =
                    self.inject_open_fault(OpenFaultPoint::BeforeRemoveCompound { first: index })
                {
                    slots[index] = Some(Err(OpError::not_attempted(cause)));
                    continue;
                }
                let outcome = self.runtime.block_on(delete_entry_on_connection(
                    connection.clone(),
                    tree.clone(),
                    create,
                ));
                if let Some(id) = outcome.deferred_close {
                    self.deferred_closes
                        .push(DeferredClose::new(self.tree.clone(), id));
                }
                let mut result = outcome.result;
                #[cfg(feature = "test-faults")]
                {
                    result = result.and_then(|()| {
                        self.inject_open_fault(OpenFaultPoint::AfterRemoveCompoundReply {
                            first: index,
                        })
                        .map_err(|cause| OpError::unknown(cause, None))
                    });
                }
                if let Err(error) = &mut result
                    && error.state() == vfsi_core::FailureState::Unknown
                {
                    fatal = Some(vfsi_core::internal::errors::share_op_cause(error));
                }
                slots[index] = Some(result);
            }
        }
        Ok(slots
            .into_iter()
            .map(|slot| slot.expect("all SMB removal inputs assigned"))
            .collect())
    }

    fn vmkdir_impl(&mut self, dirs: &[VfAttrs]) -> vfsi_core::VecResult<()> {
        use vfsi_core::OpError;
        let mut slots = (0..dirs.len()).map(|_| None).collect::<Vec<_>>();
        let mut prepared = Vec::with_capacity(dirs.len());
        for (index, attrs) in dirs.iter().enumerate() {
            let request = validate_mkdir_mode(attrs).and_then(|()| {
                let path = self.file_path(&attrs.file)?;
                let wire = self.path_string(&path)?;
                let mut create =
                    self.open_request(&wire, libc::O_CREAT | libc::O_EXCL | libc::O_DIRECTORY)?;
                // Directory creation needs no FILE_LIST_DIRECTORY access.
                create.desired_access = FileAccessMask::new(
                    FileAccessMask::FILE_READ_ATTRIBUTES | FileAccessMask::SYNCHRONIZE,
                );
                Ok((path, create))
            });
            match request {
                Ok((path, create)) => prepared.push((index, path, create)),
                Err(error) => slots[index] = Some(Err(OpError::not_attempted(error))),
            }
        }
        let paths: Vec<_> = prepared.iter().map(|(_, path, _)| path.clone()).collect();
        let connection = self.client.connection_mut().clone();
        let tree = self.tree.clone();
        if prepared.len() > 1 && !self.tree.is_dfs && paths_are_independent(&paths) {
            let jobs = prepared.into_iter().map(|(index, _, create)| {
                let connection = connection.clone();
                let tree = tree.clone();
                async move {
                    (
                        index,
                        open_close_on_connection(connection, tree.clone(), create).await,
                    )
                }
            });
            for (index, outcome) in self.runtime.block_on(join_all(jobs)) {
                if let Some(file_id) = outcome.deferred_close {
                    self.deferred_closes
                        .push(DeferredClose::new(self.tree.clone(), file_id));
                }
                slots[index] = Some(outcome.result.map(|_| ()));
            }
        } else {
            let mut fatal: Option<Arc<std::io::Error>> = None;
            for (index, _, create) in prepared {
                if let Some(cause) = &fatal {
                    slots[index] = Some(Err(OpError::not_attempted(
                        vfsi_core::internal::errors::from_shared(cause),
                    )));
                    continue;
                }
                let outcome = self.runtime.block_on(open_close_on_connection(
                    connection.clone(),
                    tree.clone(),
                    create,
                ));
                if let Some(file_id) = outcome.deferred_close {
                    self.deferred_closes
                        .push(DeferredClose::new(self.tree.clone(), file_id));
                }
                let mut result = outcome.result.map(|_| ());
                if let Err(error) = &mut result
                    && error.state() == vfsi_core::FailureState::Unknown
                {
                    fatal = Some(vfsi_core::internal::errors::share_op_cause(error));
                }
                slots[index] = Some(result);
            }
        }
        Ok(slots
            .into_iter()
            .map(|slot| slot.expect("every SMB mkdir assigned"))
            .collect())
    }

    fn vsymlink_impl(
        &mut self,
        oldpaths: &[&Path],
        newpaths: &[&Path],
    ) -> vfsi_core::VecResult<()> {
        if oldpaths.len() != newpaths.len() {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        if oldpaths.is_empty() {
            Ok(Vec::new())
        } else {
            Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
        }
    }

    fn vreadlink_impl(&mut self, paths: &[&Path]) -> vfsi_core::VecResult<Vec<u8>> {
        if paths.is_empty() {
            Ok(Vec::new())
        } else {
            Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
        }
    }

    fn vhardlink_impl(
        &mut self,
        oldpaths: &[&Path],
        newpaths: &[&Path],
    ) -> vfsi_core::VecResult<()> {
        if oldpaths.len() != newpaths.len() {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        if oldpaths.is_empty() {
            Ok(Vec::new())
        } else {
            Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
        }
    }

    fn vcopy_data_impl(&mut self, pairs: &[ExtentPair]) -> vfsi_core::VecResult<()> {
        Ok(self.copy_extent_results(pairs, false))
    }

    fn vcopy_impl(
        &mut self,
        pairs: &[ExtentPair],
        options: CopyOptions,
    ) -> vfsi_core::VecResult<()> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        if !options.follow_source_symlinks() {
            return Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
        }
        Ok(self.copy_extent_results(pairs, true))
    }

    fn copy_tree_impl(
        &mut self,
        source: &Path,
        destination: &Path,
        symlinks: bool,
        use_server_side_copy: bool,
    ) -> VfRes {
        vfsi_sync::backend::helpers::copy_tree_batches_with_pages(
            self,
            source,
            destination,
            symlinks,
            AttrMask::MODE | AttrMask::SIZE,
            |backend, path, masks, cursor| {
                let (entries, next) =
                    backend.read_directory_page_with_policy(path, masks, cursor, 256, symlinks)?;
                let children = (0..entries.len()).map(|_| None).collect();
                Ok((entries, next, children))
            },
            |backend, pairs| {
                if use_server_side_copy {
                    vfsi_core::internal::collect_vec_result(
                        backend.vcopy_impl(pairs, vfsi_core::CopyOptions::new()),
                        pairs.len(),
                    )
                    .map_err(vfsi_core::IndexedError::into_cause)
                    .map(|_| ())
                } else {
                    vfsi_core::internal::collect_vec_result(
                        backend.vcopy_data_impl(pairs),
                        pairs.len(),
                    )
                    .map_err(vfsi_core::IndexedError::into_cause)
                    .map(|_| ())
                }
            },
            std::convert::identity,
        )
    }
    fn vwrite_adb_impl(&mut self, patterns: &[Adb]) -> VfResult<Vec<usize>> {
        let mut counts = Vec::with_capacity(patterns.len());
        for pattern in patterns {
            let layout = vfsi_core::internal::adb_layout(pattern)?;
            let file = self.open_raw_impl(&pattern.path, libc::O_WRONLY | libc::O_CREAT, 0o666)?;
            let result = (|| {
                for (block_number, number_offset, pattern_offset) in layout {
                    if let Some(offset) = number_offset {
                        self.write_raw_impl(&file, offset, &block_number.to_be_bytes())?;
                    }
                    if let Some(offset) = pattern_offset
                        && !pattern.adb_pattern_data.is_empty()
                    {
                        self.write_raw_impl(&file, offset, &pattern.adb_pattern_data)?;
                    }
                }
                Ok::<_, std::io::Error>(pattern.adb_block_count)
            })();
            let close = self.close_impl(&file);
            counts.push(result?);
            close?;
        }
        Ok(counts)
    }
}

impl SmbVecFs {
    fn read_positional_descriptors(
        &self,
        reads: &[ReadOp],
    ) -> Vec<vfsi_core::OpResult<ReadOutput>> {
        use futures_util::{StreamExt, stream};
        use vfsi_core::OpError;

        let connection = self.client.connection();
        let tree_id = self.tree.tree_id;
        let charge = reads
            .iter()
            .map(|read| credit_charge(read.length))
            .max()
            .unwrap_or(1);
        // Keep queued jobs and their per-request credit waits bounded, even
        // when the caller supplies a large vector of small ranges.
        let concurrency = usize::from(connection.credits() / charge).clamp(1, 32);
        let jobs = reads.iter().map(|read| {
            let prepared = (|| {
                let VfOffset::At(offset) = read.offset else {
                    unreachable!("eligible positional read");
                };
                checked_offset(offset, read.length as u64)?;
                let fd = read.file.fd().expect("eligible descriptor read");
                let open = self.live_file(fd)?;
                if !open.readable {
                    return Err(std::io::Error::from_raw_os_error(libc::EBADF));
                }
                Ok((open.file_id, offset))
            })();
            async move {
                let (file_id, offset) = prepared.map_err(OpError::not_attempted)?;
                let size = crate::metadata::query_size_on(connection, tree_id, file_id).await?;
                let data = crate::io::read_chunk_on(
                    connection,
                    tree_id,
                    file_id,
                    offset,
                    read.length as u32,
                )
                .await
                .map_err(after_prior_dispatch)?;
                let eof = (!data.is_empty() && offset + data.len() as u64 >= size)
                    || data.len() < read.length;
                Ok(ReadOutput {
                    file: read.file.clone(),
                    offset,
                    data,
                    eof,
                })
            }
        });
        self.runtime
            .block_on(stream::iter(jobs).buffered(concurrency).collect())
    }

    pub(super) fn read_results(&mut self, reads: &[ReadOp]) -> vfsi_core::VecResult<ReadOutput> {
        use vfsi_core::{OpError, OpResult};
        if reads.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(_index) = reads
            .iter()
            .position(|read| read.length > isize::MAX as usize)
        {
            return Err(std::io::Error::from_raw_os_error(libc::EFBIG));
        }
        let max_read = self
            .client
            .params()
            .map(|params| params.max_read_size as usize)
            .unwrap_or(65_536);
        let positional = reads.len() > 1
            && reads.iter().all(|read| {
                matches!(read.offset, VfOffset::At(_))
                    && read.length > 0
                    && read.length <= max_read
                    && read.length <= u32::MAX as usize
            });
        // Fault-injection tests observe the existing per-request size and
        // chunk boundaries. Dependent offsets also keep the ordered path.
        let descriptor_batch = positional && reads.iter().all(|read| read.file.is_fd());
        #[cfg(feature = "test-faults")]
        let descriptor_batch = descriptor_batch && self.fault_injector.is_none();
        if descriptor_batch {
            return Ok(self.read_positional_descriptors(reads));
        }
        let mut recovery = connection::PathReadRecovery::default();
        if !positional
            || reads
                .iter()
                .any(|read| read.file.is_fd() || matches!(read.file, FileOperand::Saved))
        {
            return Ok(reads
                .iter()
                .map(|read| self.read_one_with_recovery(read, &mut recovery))
                .collect());
        }
        let connection = self.client.connection_mut().clone();
        let tree = self.tree.clone();
        let mut output: Vec<Option<OpResult<ReadOutput>>> =
            (0..reads.len()).map(|_| None).collect();
        let mut jobs = Vec::with_capacity(reads.len());
        let mut indices = Vec::with_capacity(reads.len());
        for (index, read) in reads.iter().enumerate() {
            let prepared = (|| -> VfResult<_> {
                let VfOffset::At(offset) = read.offset else {
                    unreachable!()
                };
                checked_offset(offset, read.length as u64)?;
                let path = self.path_string(&self.file_path(&read.file)?)?;
                self.open_request(&path, libc::O_RDONLY)
            })();
            match prepared {
                Ok(create) => {
                    let VfOffset::At(offset) = read.offset else {
                        unreachable!()
                    };
                    jobs.push(concurrent_compound_read(
                        connection.clone(),
                        tree.clone(),
                        create,
                        offset,
                        read.length,
                    ));
                    indices.push(index);
                }
                Err(cause) => output[index] = Some(Err(OpError::not_attempted(cause))),
            }
        }
        let results = self.runtime.block_on(join_all(jobs));
        queue_deferred_closes(&results, &mut self.deferred_closes, |id| {
            DeferredClose::new(self.tree.clone(), id)
        });
        // Recovery of one input changes the live connection state. Eligibility
        // belongs to the failed wave, so keep it for every original sibling.
        let recover = self.client.is_disconnected() && self.path_read_reconnect_enabled();
        for (index, outcome) in indices.into_iter().zip(results) {
            let read = &reads[index];
            // A disconnect leaves confirmed sibling results intact.
            let result = match outcome.result {
                Err(error)
                    if recover
                        && protocol::is_path_read_reconnect_error(error.cause())
                        && error.progress().is_none() =>
                {
                    self.read_one_with_recovery(read, &mut recovery)
                        .map_err(|retry| {
                            if error.state() == vfsi_core::FailureState::Unknown {
                                let (cause, _, progress) = retry.into_parts();
                                OpError::unknown(cause, progress)
                            } else {
                                retry
                            }
                        })
                }
                result => result.map(|data| {
                    let VfOffset::At(offset) = read.offset else {
                        unreachable!()
                    };
                    ReadOutput {
                        file: read.file.clone(),
                        offset,
                        eof: data.len() < read.length,
                        data,
                    }
                }),
            };
            output[index] = Some(result);
        }
        Ok(output
            .into_iter()
            .map(|slot| slot.expect("every SMB read resolved"))
            .collect())
    }
}

impl SmbVecFs {
    pub(super) fn write_results(
        &mut self,
        writes: &[WriteOp<&FileOperand, &[u8]>],
    ) -> vfsi_core::VecResult<WriteOutput> {
        use vfsi_core::{OpError, OpResult};
        #[cfg(feature = "test-faults")]
        {
            self.last_writev_was_concurrent = false;
        }
        if writes.is_empty() {
            return Ok(Vec::new());
        }
        if self.client.is_disconnected() {
            let cause = vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Connection,
                "SMB connection is disconnected",
            );
            return Ok(vfsi_core::internal::errors::fanout(cause, writes.len())
                .map(|cause| Err(OpError::not_attempted(cause)))
                .collect());
        }
        let max_write = self
            .client
            .params()
            .map(|params| params.max_write_size as usize)
            .unwrap_or(65_536);
        let concurrent = writes.len() > 1
            && writes.iter().all(|write| {
                !write.file().is_fd()
                    && !matches!(write.file(), FileOperand::Saved)
                    && matches!(write.offset(), VfOffset::At(_))
                    && !write.creates()
                    && !write.truncates()
                    && !write.data().is_empty()
                    && write.data().len() <= max_write
                    && write.data().len() <= u32::MAX as usize
            });
        if concurrent {
            let mut output: Vec<Option<OpResult<WriteOutput>>> =
                (0..writes.len()).map(|_| None).collect::<Vec<_>>();
            let mut prepared = Vec::with_capacity(writes.len());
            let mut indices = Vec::with_capacity(writes.len());
            for (index, write) in writes.iter().enumerate() {
                let prepare = || {
                    let VfOffset::At(offset) = write.offset() else {
                        unreachable!("concurrent eligibility checked")
                    };
                    checked_offset(offset, write.data().len() as u64)?;
                    let path = self.path_string(&self.file_path(write.file())?)?;
                    let create = self.open_request(&path, libc::O_WRONLY)?;
                    let mut identity_create = self.open_request(&path, libc::O_RDONLY)?;
                    identity_create.desired_access = FileAccessMask::new(
                        FileAccessMask::FILE_READ_ATTRIBUTES | FileAccessMask::SYNCHRONIZE,
                    );
                    Ok::<_, std::io::Error>((create, identity_create, offset, write.data()))
                };
                match prepare() {
                    Ok(request) => {
                        indices.push(index);
                        prepared.push(request);
                    }
                    Err(cause) => output[index] = Some(Err(OpError::not_attempted(cause))),
                }
            }
            let connection = self.client.connection_mut().clone();
            let tree = self.tree.clone();
            let independent = if prepared.len() < 2 {
                true
            } else {
                let jobs = prepared.iter().map(|(_, create, _, _)| {
                    concurrent_file_identity(connection.clone(), tree.clone(), create.clone())
                });
                let outcomes = self.runtime.block_on(join_all(jobs));
                queue_deferred_closes(&outcomes, &mut self.deferred_closes, |state| {
                    DeferredClose::new(self.tree.clone(), state)
                });
                let identities: vfsi_core::OpResult<Vec<_>> =
                    outcomes.into_iter().map(|outcome| outcome.result).collect();
                identities.as_deref().is_ok_and(identities_are_independent)
            };
            if independent {
                #[cfg(feature = "test-faults")]
                {
                    self.last_writev_was_concurrent = prepared.len() > 1;
                }
                let jobs = prepared.into_iter().map(|(create, _, offset, data)| {
                    concurrent_compound_write(
                        connection.clone(),
                        tree.clone(),
                        create,
                        offset,
                        data.to_vec(),
                    )
                });
                let outcomes = self.runtime.block_on(join_all(jobs));
                queue_deferred_closes(&outcomes, &mut self.deferred_closes, |state| {
                    DeferredClose::new(self.tree.clone(), state)
                });
                for (index, outcome) in indices.into_iter().zip(outcomes) {
                    let write = &writes[index];
                    let VfOffset::At(offset) = write.offset() else {
                        unreachable!()
                    };
                    output[index] = Some(outcome.result.map(|bytes_written| WriteOutput {
                        file: write.file().clone(),
                        offset,
                        bytes_written,
                        stable: true,
                    }));
                }
                return Ok(output
                    .into_iter()
                    .map(|slot| slot.expect("every WRITE assigned"))
                    .collect());
            }
            // No data WRITE has been dispatched by identity probes. Aliases or
            // unknown identities retain syscall/wire order, and only unresolved
            // valid inputs need their actual write attempted.
            let mut stopped = None;
            for (index, write) in writes.iter().enumerate() {
                if output[index].is_none() {
                    output[index] = Some(self.write_ordered(*write, &mut stopped));
                }
            }
            return Ok(output
                .into_iter()
                .map(|slot| slot.expect("every WRITE assigned"))
                .collect());
        }
        let mut stopped = None;
        Ok(writes
            .iter()
            .map(|write| self.write_ordered(*write, &mut stopped))
            .collect())
    }

    fn write_ordered(
        &mut self,
        write: WriteOp<&FileOperand, &[u8]>,
        stopped: &mut Option<Arc<std::io::Error>>,
    ) -> vfsi_core::OpResult<WriteOutput> {
        use vfsi_core::OpError;
        if stopped.is_none() && self.client.is_disconnected() {
            *stopped = Some(vfsi_core::internal::errors::shared_source(
                vfsi_core::internal::errors::transport(
                    vfsi_core::TransportKind::Connection,
                    "SMB connection is disconnected",
                ),
            ));
        }
        if let Some(cause) = stopped {
            let append = match write.file().fd() {
                Some(fd) => self.writable_file(fd).map(|open| open.append),
                None => self
                    .prepare_write_path(write.file(), write.offset())
                    .map(|_| false),
            }
            .map_err(OpError::not_attempted)?;
            if !append && let VfOffset::At(offset) = write.offset() {
                checked_offset(offset, write.data().len() as u64)
                    .map_err(OpError::not_attempted)?;
            }
            return Err(OpError::not_attempted(
                vfsi_core::internal::errors::from_shared(cause),
            ));
        }
        let mut result = self.write_one(write);
        if let Err(error) = &mut result
            && (error.state() == vfsi_core::FailureState::Unknown || self.client.is_disconnected())
        {
            *stopped = Some(vfsi_core::internal::errors::share_op_cause(error));
        }
        result
    }
}
