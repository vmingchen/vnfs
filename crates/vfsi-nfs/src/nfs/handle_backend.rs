//! HandleBackend implementation for retained NFS resources.

use super::*;

pub(super) fn object_ref_for_group<'a>(
    fh: &'a [u8],
    id: Option<FsObjId>,
    same_fh: bool,
) -> Option<vfsi_sync::backend::OpenObjectRef<'a>> {
    if same_fh {
        Some(vfsi_sync::backend::OpenObjectRef::Opaque(fh))
    } else {
        id.map(vfsi_sync::backend::OpenObjectRef::Id)
    }
}

/// Retry a non-exclusive create as a plain open when another client wins the
/// race between the caller's existence probe and the guarded OPEN.
fn open_after_create_probe<T>(
    excl: bool,
    mut open: impl FnMut(bool, bool) -> IoResult<T>,
) -> IoResult<(T, bool)> {
    match open(true, excl) {
        Ok(opened) => Ok((opened, true)),
        Err(error)
            if !excl
                && vfsi_core::native_status(&error)
                    == Some(vfsi_core::StatusCode::Nfs(nfsstat4_NFS4ERR_EXIST)) =>
        {
            open(false, false).map(|opened| (opened, false))
        }
        Err(error) => Err(error),
    }
}

impl NfsVecFs {
    pub(super) fn populate_object_ids(&mut self, files: &[&FileOperand]) -> IoResult<()> {
        // RFC 8881 section 9.11: unequal filehandles can refer to one object.
        // Query complete IDs once per live descriptor, in a vector, then cache
        // only immutable identity. Close/reuse and reconnect invalidate it.
        let mut seen = std::collections::HashSet::new();
        let mut attrs = Vec::new();
        for file in files {
            let fd = file.fd().unwrap();
            if !self.open_object_ids.contains_key(&fd) && seen.insert(fd) {
                attrs.push(VfAttrs {
                    file: (*file).clone(),
                    masks: AttrMask::identity(),
                    ..Default::default()
                });
            }
        }
        vfsi_core::internal::collect_vec_result(self.vgetattrs_impl(&mut attrs), attrs.len())
            .map_err(vfsi_core::IndexedError::into_cause)?;
        for attr in attrs {
            let fd = attr.file.fd().unwrap();
            self.open_object_ids
                .insert(fd, vfsi_core::metadata_from_attrs(attr).fs_obj_id());
        }
        Ok(())
    }
}

impl HandleBackend for NfsVecFs {
    fn normalizes_symlink_targets_lexically(&self) -> bool {
        true
    }

    fn prepare_object_refs(&mut self, files: &[&FileOperand]) -> IoResult<()> {
        let mut first = None;
        let mut same = true;
        for file in files.iter() {
            let fd = file
                .fd()
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
            let fh = &self
                .open_files
                .get(&fd)
                .ok_or_else(|| std::io::Error::from_raw_os_error((ERR_EBADF) as i32))?
                .fh;
            if let Some(original) = first {
                same &= original == fh;
            } else {
                first = Some(fh);
            }
        }
        self.object_refs_are_same_fh = same;
        if same {
            return Ok(());
        }
        self.populate_object_ids(files)
    }

    fn open_object_ref(
        &self,
        file: &FileOperand,
    ) -> IoResult<Option<vfsi_sync::backend::OpenObjectRef<'_>>> {
        let fd = file
            .fd()
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        let open = self
            .open_files
            .get(&fd)
            .ok_or_else(|| std::io::Error::from_raw_os_error((ERR_EBADF) as i32))?;
        Ok(object_ref_for_group(
            open.fh.as_bytes(),
            self.open_object_ids.get(&fd).copied().flatten(),
            self.object_refs_are_same_fh,
        ))
    }

    fn vstatfs_impl(&mut self, files: &[FileOperand]) -> vfsi_core::EachResult<FilesystemStats> {
        use vfsi_core::OpError;
        if files.is_empty() {
            return Ok(Vec::new());
        }
        if !self.recovery_in_progress {
            return self.vector_read_with_recovery(
                |_, _| true,
                |client, indices| match indices {
                    None => HandleBackend::vstatfs_impl(client, files),
                    Some(indices) => {
                        let pending: Vec<_> =
                            indices.iter().map(|&index| files[index].clone()).collect();
                        HandleBackend::vstatfs_impl(client, &pending)
                    }
                },
            );
        }
        // Resolution performs protocol I/O. Its failure must remain in slots,
        // never escape as a pre-dispatch outer rejection.
        let read_only = self.read_only;
        let decode = |(bitmap, bytes): crate::client::ReturnedAttrs| {
            decode_filesystem_stats(bitmap, &bytes)
                .map(|stats| {
                    if read_only {
                        stats.with_read_only(Some(true))
                    } else {
                        stats
                    }
                })
                .map_err(|error| OpError::failed(error, None))
        };
        let mut output: Vec<Option<vfsi_core::OpResult<FilesystemStats>>> =
            (0..files.len()).map(|_| None).collect();
        if self.nfs.metadata_groups() {
            let mut attrs = filesystem_attributes();
            attrs.insert(0, FATTR4_TYPE);
            for (index, row) in self
                .grouped_paths(files, nfs_opnum4_NFS4_OP_GETATTR, &attrs)
                .into_iter()
                .enumerate()
            {
                output[index] = match row {
                    Some(Ok((mut bitmap, mut bytes))) => {
                        // TYPE is the first requested field. Follow final links
                        // through the ordinary resolver, including dangling ones.
                        if bitmap.map[0] & (1 << FATTR4_TYPE) == 0 || bytes.len() < 4 {
                            Some(Err(OpError::unknown(
                                vfsi_core::internal::errors::invalid_reply("missing STATFS type"),
                                None,
                            )))
                        } else if bytes[..4] == nfs_ftype4_NF4LNK.to_be_bytes() {
                            None
                        } else {
                            bitmap.map[0] &= !(1 << FATTR4_TYPE);
                            bytes.drain(..4);
                            Some(decode((bitmap, bytes)))
                        }
                    }
                    Some(Err(e)) => Some(Err(e)),
                    None => None,
                }
            }
        }
        let pending: Vec<_> = output
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.is_none().then_some(i))
            .collect();
        let refs: Vec<_> = pending.iter().map(|&i| &files[i]).collect();
        let resolved = match self.resolve_files_nfs(&refs, true) {
            Ok(resolved) => resolved,
            Err(error) => vfsi_core::internal::errors::fanout(error, pending.len())
                .map(|error| Err(OpError::unknown(error, None)))
                .collect(),
        };
        let mut indices = Vec::with_capacity(files.len());
        let mut ops = Vec::with_capacity(files.len());
        for (index, result) in pending.into_iter().zip(resolved) {
            match result {
                Ok((_, kind))
                    if kind != nfs_ftype4_NF4DIR
                        && files[index]
                            .path()
                            .is_some_and(vfsi_core::path::requires_directory) =>
                {
                    output[index] = Some(Err(OpError::failed(
                        std::io::Error::from_raw_os_error(libc::ENOTDIR),
                        None,
                    )));
                }
                Ok((fh, _)) => {
                    indices.push(index);
                    ops.push(crate::client::GetattrOp {
                        fh,
                        attrs: filesystem_attributes(),
                    });
                }
                Err(error) => output[index] = Some(Err(error)),
            }
        }
        match self.nfs.getattr_many_with_bitmap(&ops) {
            Ok(results) => {
                for (index, result) in indices.into_iter().zip(results) {
                    output[index] = Some(result.and_then(decode));
                }
            }
            Err(error) => {
                for (index, error) in indices
                    .iter()
                    .copied()
                    .zip(vfsi_core::internal::errors::fanout(error, indices.len()))
                {
                    output[index] = Some(Err(OpError::not_attempted(error)));
                }
            }
        }
        Ok(output
            .into_iter()
            .map(|slot| {
                slot.unwrap_or_else(|| {
                    Err(OpError::unknown(
                        vfsi_core::internal::errors::invalid_reply("missing statfs outcome"),
                        None,
                    ))
                })
            })
            .collect())
    }

    fn vclose_impl(&mut self, files: &[FileOperand]) -> vfsi_core::EachResult<()> {
        use vfsi_core::OpError;
        #[cfg(feature = "test-faults")]
        self.inject_open_fault(OpenFaultPoint::BeforeCloseDispatch { index: 0 })?;
        let mut slots: Vec<_> = (0..files.len()).map(|_| None).collect();
        let mut ops = Vec::with_capacity(files.len());
        let mut prepared = Vec::with_capacity(files.len());
        for (index, file) in files.iter().enumerate() {
            let fd = file
                .fd()
                .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EINVAL));
            let open = fd.and_then(|fd| {
                self.open_files
                    .get(&fd)
                    .map(|open| (fd, open))
                    .ok_or_else(|| std::io::Error::from_raw_os_error((ERR_EBADF) as i32))
            });
            match open {
                Ok((fd, open)) => {
                    #[cfg(feature = "test-faults")]
                    if let Some(injector) = &self.fault_injector
                        && let Err(error) =
                            injector.check(&OpenFaultPoint::BeforeCloseItem { index })
                    {
                        slots[index] = Some(Err(OpError::not_attempted(error)));
                        continue;
                    }
                    ops.push(crate::client::CloseOp {
                        fh: open.fh.clone(),
                        stateid: open.stateid,
                    });
                    prepared.push((index, fd));
                }
                Err(error) => slots[index] = Some(Err(OpError::not_attempted(error))),
            }
        }
        let outcomes = match self.nfs.close_descriptors(&ops) {
            Ok(outcomes) => outcomes,
            Err(error) if prepared.len() == files.len() => return Err(error),
            Err(error) => vfsi_core::internal::errors::fanout(error, ops.len())
                .map(|error| Err(OpError::not_attempted(error)))
                .collect(),
        };
        for ((index, fd), outcome) in prepared.into_iter().zip(outcomes) {
            #[cfg(feature = "test-faults")]
            let outcome = outcome.and_then(|()| {
                self.inject_open_fault(OpenFaultPoint::AfterCloseReply { index })
                    .map_err(|error| OpError::unknown(error, None))
            });
            if outcome.is_ok() {
                self.remove_open_file(fd);
            }
            slots[index] = Some(outcome);
        }
        Ok(slots
            .into_iter()
            .map(|slot| slot.expect("every CLOSE decoded"))
            .collect())
    }

    fn vclose_owned_impl(&mut self, files: Vec<FileOperand>) -> vfsi_core::EachResult<()> {
        self.close_temporary_descriptors(files)
    }

    fn close_deferred(&mut self, file: &FileOperand) -> IoResult<()> {
        let fd = file
            .fd()
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        if self.open_files.contains_key(&fd) {
            self.close_impl(file)
        } else {
            // A failed scalar CLOSE already transferred the remote state into
            // the backend queue and disarmed this descriptor for ordinary I/O.
            self.drain_deferred_descriptor_closes()
        }
    }

    fn take_notifications(&mut self) -> Vec<Box<dyn FnOnce() + Send>> {
        let Some(observer) = &self.observer else {
            return Vec::new();
        };
        let events = std::mem::take(&mut self.pending_events);
        if events.is_empty() {
            return Vec::new();
        }
        events
            .into_iter()
            .map(|event| {
                let observer = observer.clone();
                Box::new(move || observer.on_event(&event)) as Box<dyn FnOnce() + Send>
            })
            .collect()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::UNIX_SEMANTICS
            | Capabilities::OBJECT_HANDLES
            | Capabilities::DIRECTORY_HANDLES
            | Capabilities::ANCHORED_REMOVAL
            | if self.connection.rename2 {
                Capabilities::RENAME_NOREPLACE
                    | Capabilities::RENAME_EXCHANGE
                    | Capabilities::RENAME_CONDITIONAL
            } else {
                Capabilities::empty()
            }
            | if self.server_copy_enabled() {
                Capabilities::SERVER_COPY | Capabilities::EXCLUSIVE_COPY
            } else {
                Capabilities::empty()
            }
    }

    /// Namespace-relative path (no leading `/`), per the [`HandleBackend::abs_path`]
    /// contract. The export root (`connection.root`) is not included; use
    /// `NfsVecFs::server_path` for the path sent to the NFS server.
    fn abs_path(&self, path: &Path) -> PathBuf {
        namespace_path(&self.cwd, path)
    }

    fn open_path_impl(
        &mut self,
        base: VfPathBase,
        pathname: &Path,
        flags: i32,
        mode: u32,
    ) -> IoResult<FileOperand> {
        use libc::{O_APPEND, O_CREAT, O_EXCL, O_TRUNC};
        if open_flags_mutate(flags) {
            self.ensure_writable(1)?;
        }
        if path_bytes(pathname).contains(&0) {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let full = match base {
            VfPathBase::Abs => self.server_path(&Path::new("/").join(pathname)),
            VfPathBase::Cwd => self.server_path(pathname),
        };
        if pathname.as_os_str().is_empty() || full == self.connection.root {
            return Err(std::io::Error::from_raw_os_error(libc::EISDIR));
        }
        if vfsi_core::path::requires_directory(pathname) {
            return Err(std::io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        let full = PathBuf::from(OsString::from_vec(normalize_bytes(path_bytes(&full))));
        let create = flags & O_CREAT != 0;
        let excl = flags & O_EXCL != 0;
        // Exclusive creation and no-follow opens act on the directory entry.
        // Let OPEN reject an existing final symlink without following it.
        let nofollow = flags & libc::O_NOFOLLOW != 0;
        let full = if nofollow || (create && excl) {
            full
        } else {
            self.follow_target_path(&full)?
        };
        let (dir, name) = split_path_bytes(path_bytes(&full))
            .map_err(|_| std::io::Error::from_raw_os_error((ERR_NOENT) as i32))?;
        let access = Self::flags_to_access(flags);
        // The mode only applies when O_CREAT actually creates the file
        // (POSIX ignores it for existing files).
        let created = if create {
            if excl {
                true
            } else {
                match self.resolve_path(&full, false) {
                    Ok(_) => false,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
                    Err(error) => return Err(error),
                }
            }
        } else {
            false
        };
        // Open with NoCreate when the file already exists (kernel nfsd
        // rejects CREATE_GUARDED on existing files with NFS4ERR_EXIST). If a
        // non-exclusive create loses the probe/OPEN race, retry as NoCreate;
        // that also keeps creation-only mode changes off the winning file.
        let mut open_leaf = |create, exclusive| {
            self.open_impl(&path_from_bytes(dir), name, access, create, exclusive, mode)
                .map_err(|error| {
                    if nofollow {
                        super::open::nofollow_open_error(error)
                    } else {
                        error
                    }
                })
        };
        let (opened, created) = if created {
            open_after_create_probe(excl, open_leaf)?
        } else {
            (open_leaf(false, false)?, false)
        };
        let (fh, stateid) = opened;
        let setup = (|| {
            if created && !excl {
                self.nfs
                    .setattr(&fh, Some(mode & 0o7777), None)
                    .map_err(vfsi_core::internal::errors::from_rpc)?;
            }
            // A successful guarded or exclusive create starts empty. A later
            // size change could discard a concurrent writer's first bytes.
            if !created && flags & O_TRUNC != 0 {
                #[cfg(all(target_os = "linux", feature = "cache"))]
                let guard = self.fence_raw_paths();
                let result = self
                    .nfs
                    .setattr(&fh, None, Some(0))
                    .map_err(vfsi_core::internal::errors::from_rpc);
                #[cfg(all(target_os = "linux", feature = "cache"))]
                if let Some(guard) = guard {
                    guard.resolve(
                        true,
                        result
                            .as_ref()
                            .is_err_and(crate::client::uncertain_completion),
                    );
                }
                result?;
            }
            #[cfg(feature = "test-faults")]
            self.inject_open_fault(OpenFaultPoint::BeforeRegister { index: 0 })?;
            Ok(())
        })();
        if let Err(error) = setup {
            let _ = self.nfs.close_unregistered(&fh, &stateid);
            return Err(error);
        }
        let open = NfsOpenState {
            persistent: false,
            fh: fh.clone(),
            stateid,
            cur_offset: 0,
            append: flags & O_APPEND != 0,
            reopen: Some(ReopenFile {
                path: self.visible_path(&full),
                flags: non_destructive_reopen_flags(flags),
            }),
        };
        match self.insert_open_file(open) {
            Ok(fd) => Ok(FileOperand::from_fd(fd)),
            Err(error) => {
                let _ = self.nfs.close_unregistered(&fh, &stateid);
                Err(error)
            }
        }
    }

    fn close_impl(&mut self, tcf: &FileOperand) -> IoResult<()> {
        if !tcf.is_fd() {
            return Err(std::io::Error::from_raw_os_error(
                (nfsstat4_NFS4ERR_INVAL) as i32,
            ));
        }
        let fd = tcf.fd().unwrap();
        let open = self
            .remove_open_file(fd)
            .ok_or_else(|| std::io::Error::from_raw_os_error((ERR_EBADF) as i32))?;
        #[cfg(feature = "test-faults")]
        if let Err(error) = self.inject_open_fault(OpenFaultPoint::BeforeCloseDispatch { index: 0 })
        {
            self.deferred_descriptor_closes.push(open);
            return Err(error);
        }
        match self.nfs.close(&open.fh, &open.stateid) {
            Ok(()) => Ok(()),
            Err(error) => {
                self.deferred_descriptor_closes.push(open);
                Err(vfsi_core::internal::errors::from_rpc(error))
            }
        }
    }

    fn vfsync_impl(
        &mut self,
        files: &[FileOperand],
        _mode: vfsi_core::api::SyncMode,
    ) -> vfsi_core::EachResult<()> {
        // Writes require FILE_SYNC4 and COPY confirms weaker replies using
        // COMMIT before reporting success, so no additional COMMIT RPC is
        // needed. Validate every descriptor without suppressing valid siblings.
        Ok(files
            .iter()
            .map(|file| {
                let fd = file.fd().ok_or_else(|| {
                    vfsi_core::OpError::not_attempted(std::io::Error::from(
                        std::io::ErrorKind::InvalidInput,
                    ))
                })?;
                if self.open_files.contains_key(&fd) {
                    Ok(())
                } else {
                    Err(vfsi_core::OpError::not_attempted(
                        std::io::Error::from_raw_os_error((ERR_EBADF) as i32),
                    ))
                }
            })
            .collect())
    }

    fn chdir(&mut self, path: &Path) -> IoResult<()> {
        let st = self.stat_impl(path)?;
        if st.ftype != VfType::Directory {
            return Err(std::io::Error::from_raw_os_error((ERR_NOTDIR) as i32));
        }
        self.cwd = self.abs_path(path);
        Ok(())
    }

    fn getcwd(&self) -> PathBuf {
        Path::new("/").join(&self.cwd)
    }

    fn seek_raw_impl(&mut self, tcf: &FileOperand, offset: i64, whence: SeekFrom) -> IoResult<i64> {
        if !self.recovery_in_progress {
            return self.read_with_recovery(|client| client.seek_raw_impl(tcf, offset, whence));
        }
        let fd = tcf
            .fd()
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EINVAL))?;
        let open = self
            .open_files
            .get(&fd)
            .ok_or_else(|| std::io::Error::from_raw_os_error(ERR_EBADF as i32))?;
        let base = match whence {
            SeekFrom::Set => 0,
            SeekFrom::Cur => open.cur_offset,
            SeekFrom::End => self.file_size(&open.fh.clone())?,
            _ => return Err(std::io::Error::from_raw_os_error(libc::EINVAL)),
        };
        let new = vfsi_sync::backend::helpers::checked_seek_offset(base, offset)?;
        self.advance_offset(tcf, new as u64);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonexclusive_create_race_opens_the_winning_file_without_creation_mode() {
        let mut attempts = Vec::new();
        let (opened, created) = open_after_create_probe(false, |create, excl| {
            attempts.push((create, excl));
            if create {
                // A competing client created the file after the existence
                // probe and before our guarded OPEN.
                Err(vfsi_core::internal::errors::from_status(
                    vfsi_core::StatusCode::Nfs(nfsstat4_NFS4ERR_EXIST),
                ))
            } else {
                Ok("winner")
            }
        })
        .unwrap();

        assert_eq!(opened, "winner");
        assert!(
            !created,
            "the raced-in file must be treated as pre-existing"
        );
        assert_eq!(attempts, [(true, false), (false, false)]);
    }

    #[test]
    fn exclusive_create_race_does_not_retry_as_an_existing_open() {
        let mut attempts = Vec::new();
        let error = open_after_create_probe(true, |create, excl| {
            attempts.push((create, excl));
            Err::<(), _>(vfsi_core::internal::errors::from_status(
                vfsi_core::StatusCode::Nfs(nfsstat4_NFS4ERR_EXIST),
            ))
        })
        .unwrap_err();

        assert_eq!(
            vfsi_core::native_status(&error),
            Some(vfsi_core::StatusCode::Nfs(nfsstat4_NFS4ERR_EXIST))
        );
        assert_eq!(crate::test_native_code(&(error)), nfsstat4_NFS4ERR_EXIST);
        assert_eq!(attempts, [(true, true)]);
    }
}
