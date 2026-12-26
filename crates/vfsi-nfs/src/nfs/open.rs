//! Open state acquisition and deferred close ownership.

use super::*;

pub(super) fn non_destructive_reopen_flags(flags: i32) -> i32 {
    flags & !(libc::O_CREAT | libc::O_EXCL | libc::O_TRUNC)
}

pub(super) fn nofollow_open_error(error: std::io::Error) -> std::io::Error {
    if vfsi_core::native_status(&error)
        == Some(vfsi_core::StatusCode::Nfs(nfsstat4_NFS4ERR_SYMLINK))
    {
        std::io::Error::from_raw_os_error(libc::ELOOP)
    } else {
        error
    }
}

pub(super) fn open_flags_mutate(flags: i32) -> bool {
    flags & libc::O_ACCMODE != libc::O_RDONLY
        || flags & (libc::O_CREAT | libc::O_TRUNC | libc::O_APPEND) != 0
}

#[cfg(test)]
trait PathBatchTruncateClient {
    fn setattr_many(&mut self, ops: &[crate::client::SetattrOp]) -> vfsi_core::VResult<()>;
    fn close_many_path(&mut self, ops: &[crate::client::CloseOp]) -> vfsi_core::RpcResult<()>;
}

#[cfg(test)]
impl PathBatchTruncateClient for crate::client::NfsClient {
    fn setattr_many(&mut self, ops: &[crate::client::SetattrOp]) -> vfsi_core::VResult<()> {
        vfsi_core::internal::collect_vec_result(
            crate::client::NfsClient::setattr_many(self, ops),
            ops.len(),
        )
        .map(|_| ())
    }

    fn close_many_path(&mut self, ops: &[crate::client::CloseOp]) -> vfsi_core::RpcResult<()> {
        crate::client::NfsClient::close_many_path(self, ops)
    }
}

#[cfg(test)]
fn truncate_path_opens<C: PathBatchTruncateClient>(
    client: &mut C,
    opened: &[(NfsFh, stateid4)],
    setattr_ops: &[crate::client::SetattrOp],
    subset: &[usize],
) -> vfsi_core::VResult<()> {
    crate::client::prepare_path_opens(
        opened,
        client,
        |client| {
            client.setattr_many(setattr_ops).map_err(|error| {
                error.map_index(|relative| subset.get(relative).copied().unwrap_or(relative))
            })
        },
        |client, closes| {
            let _ = client.close_many_path(closes);
        },
    )
}

impl NfsVecFs {
    // -- private helpers ----------------------------------------------------

    pub(super) fn insert_open_file(&mut self, open: NfsOpenState) -> IoResult<i32> {
        let fd = vfsi_core::insert_fd(&mut self.next_fd, &mut self.open_files, open)?;
        self.open_object_ids.remove(&fd);
        Ok(fd)
    }

    pub(super) fn remove_open_file(&mut self, fd: i32) -> Option<NfsOpenState> {
        self.open_object_ids.remove(&fd);
        self.open_files.remove(&fd)
    }

    pub(super) fn drain_deferred_descriptor_closes(&mut self) -> IoResult<()> {
        if self.deferred_descriptor_closes.is_empty() {
            return Ok(());
        }
        let pending = std::mem::take(&mut self.deferred_descriptor_closes);
        let operations: Vec<crate::client::CloseOp> = pending
            .iter()
            .map(|open| crate::client::CloseOp {
                fh: open.fh.clone(),
                stateid: open.stateid,
            })
            .collect();
        match self.nfs.close_descriptors(&operations) {
            Ok(outcomes) if outcomes.len() == pending.len() => {
                let mut first_error = None;
                for (open, outcome) in pending.into_iter().zip(outcomes) {
                    if let Err(error) = outcome {
                        if error.state() == vfsi_core::FailureState::Failed
                            && let Some(vfsi_core::StatusCode::Nfs(status)) =
                                vfsi_core::native_status(error.cause())
                            && crate::client::is_terminal_close_status(status)
                        {
                            continue;
                        }
                        first_error.get_or_insert_with(|| error.into_cause());
                        self.deferred_descriptor_closes.push(open);
                    }
                }
                first_error.map_or(Ok(()), Err)
            }
            result => {
                self.deferred_descriptor_closes.extend(pending);
                Err(match result {
                    Err(error) => error,
                    Ok(_) => vfsi_core::internal::errors::invalid_reply(
                        "invalid deferred CLOSE outcome count",
                    ),
                })
            }
        }
    }

    /// Map fcntl-style flags to an NFSv4 share access mode.
    pub(super) fn flags_to_access(flags: i32) -> u32 {
        use libc::{O_RDWR, O_WRONLY};
        if flags & O_RDWR != 0 {
            OPEN4_SHARE_ACCESS_BOTH
        } else if flags & O_WRONLY != 0 {
            OPEN4_SHARE_ACCESS_WRITE
        } else {
            OPEN4_SHARE_ACCESS_READ
        }
    }

    pub(super) fn open_impl(
        &mut self,
        dir: &Path,
        name: &[u8],
        access: u32,
        create: bool,
        excl: bool,
        mode: u32,
    ) -> IoResult<(NfsFh, stateid4)> {
        let dirfh = self.resolve_path(dir, true)?;
        let create_mode = match (create, excl) {
            (false, _) => OpenCreate::NoCreate,
            (true, true) => OpenCreate::Exclusive,
            (true, false) => OpenCreate::Guarded,
        };
        let result = if create && excl {
            self.nfs
                .open_with_mode(&dirfh, name, access, create_mode, mode)
        } else {
            self.nfs.open(&dirfh, name, access, create_mode)
        };
        result.map_err(|error| {
            // NFS servers may reject OPEN on an existing symlink with
            // NFS4ERR_SYMLINK even for exclusive creation. The parent was
            // already followed above, so this status identifies the existing
            // final entry and has POSIX exclusive-create semantics: EEXIST.
            if create && excl && error.status == nfsstat4_NFS4ERR_SYMLINK {
                vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Nfs(
                    nfsstat4_NFS4ERR_EXIST,
                ))
            } else {
                vfsi_core::internal::errors::from_rpc(error)
            }
        })
    }

    /// The merged (single-compound) openv: resolve each parent once, then
    /// OPEN + GETFH per file. UNCHECKED creates carry the mode and the
    /// size=0 `O_TRUNC` in their createattrs, so no existence probe or
    /// separate SETATTR is needed (RFC 8881 §18.16.3).
    pub(super) fn openv_merged(
        &mut self,
        paths: &[&Path],
        flags: &[i32],
        modes: &[u32],
    ) -> vfsi_core::EachResult<FileOperand> {
        self.with_raw_path_batch(
            || flags.iter().any(|f| f & libc::O_TRUNC != 0),
            |client| {
                client.openv_merged_with_attrs(paths, flags, modes, AttrMask::empty(), &mut [])
            },
        )
    }

    fn openv_merged_with_attrs(
        &mut self,
        paths: &[&Path],
        flags: &[i32],
        modes: &[u32],
        mask: AttrMask,
        attrs: &mut [Option<VfAttrs>],
    ) -> vfsi_core::EachResult<FileOperand> {
        use libc::{O_APPEND, O_CREAT, O_EXCL, O_TRUNC};
        let mut ops = Vec::with_capacity(paths.len());
        for (i, p) in paths.iter().enumerate() {
            let create = if flags[i] & O_CREAT != 0 {
                if flags[i] & O_EXCL != 0 {
                    crate::client::OpenCreate::Exclusive
                } else {
                    crate::client::OpenCreate::Unchecked
                }
            } else {
                crate::client::OpenCreate::NoCreate
            };
            ops.push(crate::client::PathOpenOp {
                path: path_bytes(&self.server_path(p)).to_vec(),
                access: Self::flags_to_access(flags[i]),
                create,
                mode: Some(modes[i] & 0o7777),
                truncate: flags[i] & O_TRUNC != 0,
            });
        }
        #[cfg(feature = "test-faults")]
        self.inject_open_fault(OpenFaultPoint::BeforeDispatch { chunk: 0 })?;
        let mut persistent = Vec::new();
        let outcomes = if attrs.is_empty() {
            self.nfs.openv_path_compound(&ops)?
        } else {
            let ids = super::metadata::request_mask_to_attr_list(&mask);
            #[cfg(all(feature = "cache", target_os = "linux"))]
            let ids = if self.cache.is_some() && mask.contains(AttrMask::CHANGE) {
                persistent.resize(paths.len(), false);
                let mut ids = ids;
                ids.insert(1, FATTR4_FH_EXPIRE_TYPE);
                ids
            } else {
                ids
            };
            self.nfs
                .openv_path_with_attrs(&ops, &ids, |index, reply, op| {
                    let (bitmap, bytes) = reply.getattr_view(op);
                    if let Ok(values) = super::metadata::parse_metadata_attrs(&bitmap, bytes) {
                        let mut metadata = VfAttrs {
                            masks: mask,
                            ..VfAttrs::default()
                        };
                        super::metadata::apply_attrs(&mut metadata, &values);
                        if let Some(proof) = persistent.get_mut(index) {
                            *proof = values.persistent && values.ftype == Some(nfs_ftype4_NF4REG);
                        }
                        attrs[index] = Some(metadata);
                    }
                })?
        };
        #[cfg(feature = "test-faults")]
        if let Err(error) = self.inject_open_fault(OpenFaultPoint::AfterReply { chunk: 0 }) {
            let affected = outcomes.iter().filter(|outcome| {
                !matches!(outcome, Err(error) if error.state() == vfsi_core::FailureState::NotAttempted)
            }).count();
            let mut causes = vfsi_core::internal::errors::fanout(error, affected);
            let mut closes = Vec::new();
            let results = outcomes
                .into_iter()
                .map(|outcome| {
                    match outcome {
                        Ok((fh, stateid)) => closes.push(crate::client::CloseOp { fh, stateid }),
                        Err(error) if error.state() == vfsi_core::FailureState::NotAttempted => {
                            return Err(error);
                        }
                        Err(_) => {}
                    }
                    Err(vfsi_core::OpError::unknown(
                        causes.next().expect("one cause per affected OPEN"),
                        None,
                    ))
                })
                .collect();
            self.nfs.close_path_or_defer(closes);
            return Ok(results);
        }
        let mut results = Vec::with_capacity(paths.len());
        for (index, outcome) in outcomes.into_iter().enumerate() {
            let (fh, stateid) = match outcome {
                Ok(open) => open,
                Err(error) => {
                    results.push(Err(error));
                    continue;
                }
            };
            #[cfg(feature = "test-faults")]
            if let Err(error) = self.inject_open_fault(OpenFaultPoint::BeforeRegister { index }) {
                self.nfs
                    .close_path_or_defer(vec![crate::client::CloseOp { fh, stateid }]);
                results.push(Err(vfsi_core::OpError::failed(error, None)));
                continue;
            }
            let open = NfsOpenState {
                persistent: persistent.get(index).copied().unwrap_or(false),
                fh: fh.clone(),
                stateid,
                cur_offset: 0,
                append: flags[index] & O_APPEND != 0,
                reopen: Some(ReopenFile {
                    path: self.visible_path(&self.server_path(paths[index])),
                    flags: non_destructive_reopen_flags(flags[index]),
                }),
            };
            match self.insert_open_file(open) {
                Ok(fd) => {
                    let file = FileOperand::from_fd(fd);
                    #[cfg(feature = "test-faults")]
                    if let Err(error) =
                        self.inject_open_fault(OpenFaultPoint::AfterRegister { index })
                    {
                        let _ = self.close_impl(&file);
                        results.push(Err(vfsi_core::OpError::failed(error, None)));
                        continue;
                    }
                    results.push(Ok(file));
                }
                Err(error) => {
                    self.nfs
                        .close_path_or_defer(vec![crate::client::CloseOp { fh, stateid }]);
                    results.push(Err(vfsi_core::OpError::failed(error, None)));
                }
            }
        }
        Ok(results)
    }

    pub(super) fn recover_path_opens(
        &mut self,
        paths: &[&Path],
        flags: &[i32],
        modes: &[u32],
        results: &mut [vfsi_core::OpResult<FileOperand>],
        recover_links: bool,
    ) {
        for (index, result) in results.iter_mut().enumerate() {
            if !result.as_ref().err().is_some_and(|error| {
                use vfsi_core::{FailureState, StatusCode::Nfs};
                match (error.state(), vfsi_core::native_status(error.cause())) {
                    (FailureState::Failed, Some(Nfs(nfsstat4_NFS4ERR_SYMLINK))) => {
                        recover_links && !self.reject_symlinks
                    }
                    (
                        FailureState::NotAttempted,
                        Some(Nfs(nfsstat4_NFS4ERR_REQ_TOO_BIG | nfsstat4_NFS4ERR_TOO_MANY_OPS)),
                    ) => flags[index] == libc::O_RDONLY,
                    _ => false,
                }
            }) {
                continue;
            }
            // The failure may come from a parent lookup or from OPEN on the
            // leaf. Scalar OPEN resolves the parent and keeps exclusive
            // creation atomic at the leaf. Retry only this rejected input.
            *result = self
                .nfs
                .ensure_usable()
                .map_err(|error| {
                    vfsi_core::OpError::not_attempted(vfsi_core::internal::errors::from_rpc(error))
                })
                .and_then(|()| {
                    self.open_raw_impl(paths[index], flags[index], modes[index])
                        .map_err(|error| {
                            if crate::client::uncertain_completion(&error) {
                                vfsi_core::OpError::unknown(error, None)
                            } else {
                                vfsi_core::OpError::failed(error, None)
                            }
                        })
                });
        }
    }

    pub(super) fn open_path_rejection(&self, path: &Path) -> Option<i32> {
        if path_bytes(path).contains(&0) {
            Some(libc::EINVAL)
        } else if path.as_os_str().is_empty() {
            // An empty operand designates the current directory.
            Some(libc::EISDIR)
        } else if vfsi_core::path::requires_directory(path) {
            Some(if self.server_path(path) == self.connection.root {
                libc::EISDIR
            } else {
                libc::ENOTDIR
            })
        } else {
            None
        }
    }

    /// Read-only descriptor admission for language bindings. Returned metadata
    /// applies to the opened object and is independent of later fstat calls.
    #[doc(hidden)]
    pub fn open_readers_with_attrs(
        &mut self,
        paths: &[&Path],
        mask: AttrMask,
    ) -> vfsi_core::VResult<(Vec<FileOperand>, Vec<VfAttrs>)> {
        use vfsi_core::internal::collect_vec_result;
        use vfsi_sync::backend::helpers::collect_raw_open_results;
        self.drain_deferred_descriptor_closes()
            .map_err(vfsi_core::IndexedError::unattributed)?;
        for (index, path) in paths.iter().enumerate() {
            if let Some(errno) = self.open_path_rejection(path) {
                return Err(vfsi_core::IndexedError::at(
                    index,
                    std::io::Error::from_raw_os_error(errno),
                ));
            }
        }
        let flags = vec![libc::O_RDONLY; paths.len()];
        let modes = vec![0; paths.len()];
        let mut attrs = vec![None; paths.len()];
        let mut results = self
            .openv_merged_with_attrs(paths, &flags, &modes, mask, &mut attrs)
            .map_err(vfsi_core::IndexedError::unattributed)?;
        self.recover_path_opens(paths, &flags, &modes, &mut results, true);
        let files = collect_raw_open_results(self, paths.len(), results)?;

        let mut indices = Vec::new();
        let mut pending = Vec::new();
        for (index, (metadata, file)) in attrs.iter_mut().zip(&files).enumerate() {
            if let Some(metadata) = metadata {
                metadata.file = file.clone();
            } else {
                indices.push(index);
                pending.push(VfAttrs {
                    file: file.clone(),
                    masks: mask,
                    ..VfAttrs::default()
                });
            }
        }
        if !pending.is_empty() {
            if let Err(error) = collect_vec_result(
                self.getattr_with_recovery(&mut pending, false),
                indices.len(),
            ) {
                let _ = self.close_temporary_descriptors(files);
                return Err(error.map_index(|index| indices.get(index).copied().unwrap_or(index)));
            }
            for (index, metadata) in indices.into_iter().zip(pending) {
                attrs[index] = Some(metadata);
            }
        }
        Ok((files, attrs.into_iter().map(Option::unwrap).collect()))
    }

    /// Retire temporary public descriptors; retain every unconfirmed owner.
    pub(super) fn close_temporary_descriptors(
        &mut self,
        files: Vec<FileOperand>,
    ) -> vfsi_core::EachResult<()> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let result = self.vclose_impl(&files);
        for file in files {
            if let Some(fd) = file.fd()
                && let Some(open) = self.remove_open_file(fd)
            {
                self.deferred_descriptor_closes.push(open);
            }
        }
        result
    }

    /// Best-effort close of stateids opened by a merged path compound.
    pub(super) fn close_path_opens(&mut self, opens: &[(NfsFh, stateid4)]) {
        if opens.is_empty() {
            return;
        }
        let ops = crate::client::latest_path_open_closes(opens);
        self.nfs.close_path_or_defer(ops);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{CloseOp, NfsFh, SetattrOp};
    use nfsv41_sys::{nfsstat4_NFS4ERR_ACCESS, stateid4};
    use std::cell::Cell;

    #[test]
    fn live_reader_open_preserves_fusion_within_operation_and_byte_limits() {
        let Some(server) = crate::live_test_server() else {
            return;
        };
        let minor = std::env::var("VFSI_NFS_MINOR").map_or(2, |v| v.parse().unwrap());
        let mut fs = NfsVecFs::connect_minor(&server, minor).unwrap();
        let parent = std::env::var("VFSI_NFS_TEST_ROOT").unwrap_or_default();
        let root = Path::new("/")
            .join(parent.trim_matches('/'))
            .join(format!("vfsi-open-budget-{}", std::process::id()));
        // A long parent makes the split test independent of server handle size.
        let dir = root.join("d".repeat(192));
        let path = dir.join("file");
        fs.mkdir_raw_impl(&root, 0o755).unwrap();
        fs.mkdir_raw_impl(&dir, 0o755).unwrap();
        let file = fs
            .open_raw_impl(&path, libc::O_CREAT | libc::O_RDWR, 0o644)
            .unwrap();
        fs.write_raw_impl(&file, 0, b"abc").unwrap();
        fs.close_impl(&file).unwrap();

        for (bad, errno) in [
            (path.join("."), libc::ENOTDIR),
            (path.join(""), libc::ENOTDIR),
            (PathBuf::from("/"), libc::EISDIR),
        ] {
            crate::compound::thread_compound_stats();
            let error = fs
                .open_readers_with_attrs(&[&path, &bad], AttrMask::SIZE)
                .unwrap_err();
            assert_eq!(error.index(), Some(1));
            assert_eq!(error.cause().raw_os_error(), Some(errno));
            assert_eq!(crate::compound::thread_compound_stats().0, 0);
        }

        // SEQUENCE, PUTROOTFH, one LOOKUP per parent, OPEN, GETFH.
        // A lone reader needs no SAVEFH. One more op admits GETATTR.
        let original = fs.nfs.max_ops;
        let plain = 4 + dir.components().skip(1).count();
        for (limit, expected_calls) in [(plain + 1, 1), (plain, 2)] {
            fs.nfs.max_ops = limit;
            crate::compound::thread_compound_stats();
            let opened = fs.open_readers_with_attrs(&[&path], AttrMask::SIZE);
            let (calls, _, _, max_ops) = crate::compound::thread_compound_stats();
            fs.nfs.max_ops = original;
            let (files, attrs) = opened.unwrap();
            fs.close_impl(&files[0]).unwrap();
            assert_eq!(calls, expected_calls);
            assert_eq!(max_ops, limit as u64);
            assert!(attrs[0].returned.contains(AttrMask::SIZE));
            assert_eq!(attrs[0].size, 3);
        }
        // Under a tight AUTH_SYS byte cap, parent lookup and leaf OPEN
        // fit separately but their combined encoding does not.
        let lookups: usize = dir
            .components()
            .skip(1)
            .map(|name| 8 + name.as_os_str().len().next_multiple_of(4))
            .sum();
        fs.set_max_compound_bytes(1024 + lookups + 116);
        crate::compound::thread_compound_stats();
        let split = fs.open_readers_with_attrs(&[&path], AttrMask::SIZE);
        let calls = crate::compound::thread_compound_stats().0;
        fs.set_max_compound_bytes(0);
        if let Ok((files, _)) = &split {
            fs.close_impl(&files[0]).unwrap();
        }
        fs.remove_impl(&root, true).unwrap();
        assert_eq!(split.unwrap().1[0].size, 3);
        assert!(calls > 2);
        fs.shutdown().unwrap();
    }

    #[test]
    fn live_reader_open_splits_deep_paths_without_losing_siblings() {
        let Some(server) = crate::live_test_server() else {
            return;
        };
        let minor = std::env::var("VFSI_NFS_MINOR").map_or(2, |v| v.parse().unwrap());
        let mut fs = NfsVecFs::connect_minor(&server, minor).unwrap();
        let parent = std::env::var("VFSI_NFS_TEST_ROOT").unwrap_or_default();
        let root = Path::new("/")
            .join(parent.trim_matches('/'))
            .join(format!("vfsi-open-depth-{}", std::process::id()));
        let mut dir = root.clone();
        fs.mkdir_raw_impl(&root, 0o755).unwrap();
        for _ in 0..4 {
            dir.push("d".repeat(192));
            fs.mkdir_raw_impl(&dir, 0o755).unwrap();
        }
        let shallow = root.join("shallow");
        let deep = dir.join("deep");
        let link = dir.join("link");
        for (path, bytes) in [(&shallow, b"shallow".as_slice()), (&deep, b"data via link")] {
            let file = fs
                .open_raw_impl(path, libc::O_CREAT | libc::O_RDWR, 0o644)
                .unwrap();
            fs.write_raw_impl(&file, 0, bytes).unwrap();
            fs.close_impl(&file).unwrap();
        }
        fs.symlink_raw_impl(Path::new("deep"), &link).unwrap();

        // The first reader fits with GETATTR, the next two cannot fit even
        // without it. A later sibling should still be opened in this batch.
        let original = fs.nfs.max_ops;
        let limit = (5 + root.components().skip(1).count()).max(7);
        fs.nfs.max_ops = limit;
        crate::compound::thread_compound_stats();
        let opened =
            fs.open_readers_with_attrs(&[&shallow, &deep, &link, &shallow], AttrMask::SIZE);
        let missing =
            fs.open_readers_with_attrs(&[&shallow, &dir.join("missing"), &deep], AttrMask::SIZE);
        // Plain readers use the same planner without a fused GETATTR.
        // An oversized first path must not reject the batch before recovery.
        let plain = [[&deep, &shallow], [&shallow, &deep]].map(|paths| {
            fs.vopen_raw_impl(&paths.map(PathBuf::as_path), &[libc::O_RDONLY; 2], &[0; 2])
                .map(|results| {
                    results
                        .into_iter()
                        .map(|result| {
                            let file = result.unwrap();
                            let data = fs.read_raw_impl(&file, 0, 16).unwrap();
                            fs.close_impl(&file).unwrap();
                            data
                        })
                        .collect::<Vec<_>>()
                })
        });
        // A rejected truncating OPEN must never enter reader recovery.
        let mixed = fs
            .vopen_raw_impl(
                &[&shallow, &deep],
                &[libc::O_RDONLY, libc::O_WRONLY | libc::O_TRUNC],
                &[0; 2],
            )
            .unwrap();
        for file in mixed.iter().flatten() {
            fs.close_impl(file).unwrap();
        }
        let max_ops = crate::compound::thread_compound_stats().3;
        fs.nfs.max_ops = original;
        if let Ok((files, _)) = &opened {
            for file in files {
                fs.close_impl(file).unwrap();
            }
        }
        // The four LOOKUP names alone exceed the AUTH_SYS request budget.
        // Even the scalar symlink check must resolve this parent in chunks.
        fs.set_max_compound_bytes(1024 + 512);
        let split = fs.open_readers_with_attrs(&[&deep, &shallow, &link], AttrMask::SIZE);
        fs.set_max_compound_bytes(0);
        if let Ok((files, _)) = &split {
            for file in files {
                fs.close_impl(file).unwrap();
            }
        }
        fs.remove_impl(&root, true).unwrap();
        assert!(fs.open_files.is_empty());
        fs.shutdown().unwrap();
        let (_, attrs) = split.unwrap();
        assert_eq!(
            attrs.iter().map(|a| a.size).collect::<Vec<_>>(),
            [13, 7, 13]
        );
        let [deep_first, shallow_first] = plain;
        assert_eq!(
            deep_first.unwrap(),
            [b"data via link".as_slice(), b"shallow"]
        );
        assert_eq!(
            shallow_first.unwrap(),
            [b"shallow".as_slice(), b"data via link"]
        );
        assert!(mixed[0].is_ok());
        let rejected = mixed[1].as_ref().unwrap_err();
        assert_eq!(rejected.state(), vfsi_core::FailureState::NotAttempted);
        assert_eq!(
            vfsi_core::native_status(rejected.cause()),
            Some(vfsi_core::StatusCode::Nfs(nfsstat4_NFS4ERR_TOO_MANY_OPS))
        );
        let (_, attrs) = opened.unwrap();
        assert_eq!(
            attrs.iter().map(|a| a.size).collect::<Vec<_>>(),
            [7, 13, 13, 7]
        );
        let error = missing.unwrap_err();
        assert_eq!(error.index(), Some(1));
        assert_eq!(error.cause().kind(), std::io::ErrorKind::NotFound);
        assert!(max_ops <= limit as u64);
    }

    #[cfg(feature = "test-faults")]
    #[test]
    fn live_reader_open_recovers_split_metadata_by_handle() {
        use vfsi_core::internal::faults::FaultScript;

        let Some(server) = crate::live_test_server() else {
            return;
        };
        let minor = std::env::var("VFSI_NFS_MINOR").map_or(2, |v| v.parse().unwrap());
        let mut fs = NfsVecFs::connect_minor(&server, minor).unwrap();
        let parent = std::env::var("VFSI_NFS_TEST_ROOT").unwrap_or_default();
        let root = Path::new("/")
            .join(parent.trim_matches('/'))
            .join(format!("vfsi-open-recovery-{}", std::process::id()));
        let dir = root.join("nested");
        fs.mkdir_raw_impl(&root, 0o755).unwrap();
        fs.mkdir_raw_impl(&dir, 0o755).unwrap();
        let paths = [root.join("first"), dir.join("second")];
        for path in &paths {
            let file = fs
                .open_raw_impl(path, libc::O_CREAT | libc::O_RDWR, 0o644)
                .unwrap();
            fs.write_raw_impl(&file, 0, path.file_name().unwrap().as_encoded_bytes())
                .unwrap();
            fs.close_impl(&file).unwrap();
        }

        // Only the shallower OPEN has room for GETATTR. Lose the first
        // separate metadata request after both descriptors are registered.
        let fault = Arc::new(FaultScript::one(
            OpenFaultPoint::BeforeGetattrDispatch,
            vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Connection,
                "lost metadata connection",
            ),
        ));
        fs.set_fault_injector(fault.clone());
        let original = fs.nfs.max_ops;
        fs.nfs.max_ops = 4 + dir.components().skip(1).count();
        let opened = fs.open_readers_with_attrs(&[&paths[0], &paths[1]], AttrMask::SIZE);
        fs.nfs.max_ops = original;
        let contents = opened.as_ref().map(|(files, _)| {
            files
                .iter()
                .map(|file| {
                    let data = fs.read_raw_impl(file, 0, 16).unwrap();
                    fs.close_impl(file).unwrap();
                    data
                })
                .collect::<Vec<_>>()
        });
        fs.remove_impl(&root, true).unwrap();
        assert!(fault.is_consumed());
        assert!(fs.open_files.is_empty());
        assert!(fs.deferred_descriptor_closes.is_empty());
        fs.shutdown().unwrap();
        assert_eq!(contents.unwrap(), [b"first".to_vec(), b"second".to_vec()]);
        let (files, attrs) = opened.unwrap();
        assert_eq!([attrs[0].size, attrs[1].size], [5, 6]);
        for (file, metadata) in files.iter().zip(&attrs) {
            assert_eq!(file.fd(), metadata.file.fd());
        }
    }

    #[test]
    fn live_open_keeps_handles_after_trailing_getattr_failure() {
        use crate::client::PathOpenOp;
        let Some(server) = crate::live_test_server() else {
            return;
        };
        let minor = std::env::var("VFSI_NFS_MINOR").map_or(2, |v| v.parse().unwrap());
        let mut fs = NfsVecFs::connect_minor(&server, minor).unwrap();
        let parent = std::env::var("VFSI_NFS_TEST_ROOT").unwrap_or_default();
        let root = Path::new("/")
            .join(parent.trim_matches('/'))
            .join(format!("vfsi-open-attrs-failure-{}", std::process::id()));
        fs.mkdir_raw_impl(&root, 0o755).unwrap();
        let mut ops = Vec::new();
        for name in ["first", "second"] {
            let path = root.join(name);
            let file = fs
                .open_raw_impl(&path, libc::O_CREAT | libc::O_RDWR, 0o644)
                .unwrap();
            fs.write_raw_impl(&file, 0, name.as_bytes()).unwrap();
            fs.close_impl(&file).unwrap();
            ops.push(PathOpenOp {
                path: path_bytes(&path).to_vec(),
                access: OPEN4_SHARE_ACCESS_READ,
                create: OpenCreate::NoCreate,
                mode: None,
                truncate: false,
            });
        }
        // GETATTR cannot return write-only attributes. Each rejected attribute
        // operation follows a live, addressable OPEN.
        let mut captured = 0;
        let results = fs
            .nfs
            .openv_path_with_attrs(&ops, &[FATTR4_TIME_ACCESS_SET], |_, _, _| captured += 1)
            .unwrap();
        let closes: Vec<_> = results
            .into_iter()
            .map(|result| {
                let (fh, stateid) = result.unwrap();
                CloseOp { fh, stateid }
            })
            .collect();
        fs.nfs.close_many_path(&closes).unwrap();
        fs.remove_impl(&root, true).unwrap();
        assert_eq!(captured, 0, "fixture must reject the trailing GETATTR");
        fs.shutdown().unwrap();
    }

    struct FailingTruncateClient {
        setattr_calls: Cell<usize>,
        closed: Vec<(Vec<u8>, u32, [std::ffi::c_char; 12])>,
    }

    impl PathBatchTruncateClient for FailingTruncateClient {
        fn setattr_many(&mut self, ops: &[SetattrOp]) -> vfsi_core::VResult<()> {
            self.setattr_calls.set(self.setattr_calls.get() + 1);
            assert_eq!(ops.len(), 1);
            Err(vfsi_core::IndexedError::at(
                0,
                vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Nfs(
                    nfsstat4_NFS4ERR_ACCESS,
                )),
            ))
        }

        fn close_many_path(&mut self, ops: &[CloseOp]) -> vfsi_core::RpcResult<()> {
            self.closed.extend(ops.iter().map(|op| {
                (
                    op.fh.as_bytes().to_vec(),
                    op.stateid.seqid,
                    op.stateid.other,
                )
            }));
            Ok(())
        }
    }

    #[test]
    fn truncate_setattr_failure_closes_open_path_state_and_keeps_mapped_error() {
        let opened = vec![
            (
                NfsFh::test_from_bytes([1u8, 2]),
                stateid4 {
                    seqid: 3,
                    other: [4; 12],
                },
            ),
            (
                NfsFh::test_from_bytes([5u8]),
                stateid4 {
                    seqid: 6,
                    other: [7; 12],
                },
            ),
        ];
        let setattr_ops = [SetattrOp {
            fh: opened[0].0.clone(),
            mode: None,
            uid: None,
            gid: None,
            size: Some(0),
            atime: None,
            mtime: None,
        }];
        let mut client = FailingTruncateClient {
            setattr_calls: Cell::new(0),
            closed: Vec::new(),
        };

        let error = truncate_path_opens(&mut client, &opened, &setattr_ops, &[8, 13]).unwrap_err();

        assert_eq!(client.setattr_calls.get(), 1);
        assert_eq!(error.index(), Some(8));
        assert_eq!(
            crate::test_native_code(error.cause()),
            nfsstat4_NFS4ERR_ACCESS
        );
        assert_eq!(
            client.closed,
            vec![(vec![1, 2], 3, [4; 12]), (vec![5], 6, [7; 12])]
        );
    }
}

#[cfg(all(test, feature = "test-faults"))]
#[path = "prr_temporary_open_tests.rs"]
mod prr_temporary_open_tests;
