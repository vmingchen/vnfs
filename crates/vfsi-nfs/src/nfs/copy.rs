//! Client-side and server-side extent copying.

use super::*;
use vfsi_core::internal::add_copy_write_prefix as copy_after_effect;

pub(super) fn copy_error(cause: std::io::Error) -> vfsi_core::OpError {
    if crate::client::uncertain_completion(&cause) {
        vfsi_core::OpError::unknown(cause, None)
    } else {
        vfsi_core::OpError::failed(cause, None)
    }
}

fn merge_copy_failure(
    primary: vfsi_core::OpError,
    close: vfsi_core::OpResult<()>,
) -> vfsi_core::OpError {
    if close.is_err_and(|error| error.state() == vfsi_core::FailureState::Unknown) {
        let (cause, _, progress) = primary.into_parts();
        vfsi_core::OpError::unknown(cause, progress)
    } else {
        primary
    }
}

#[derive(Clone, Copy)]
pub(super) enum CopyAliasPolicy {
    Reject,
    AllowSafeExtents,
}

fn same_file_copy_error() -> std::io::Error {
    std::io::Error::from_raw_os_error((ERR_INVAL) as i32)
}

fn should_copy_payload(
    source: &NfsFh,
    destination: &NfsFh,
    length: Option<u64>,
) -> vfsi_core::OpResult<bool> {
    if source == destination {
        return Err(vfsi_core::OpError::not_attempted(same_file_copy_error()));
    }
    Ok(length != Some(0))
}

fn copy_failure_after_source_open(error: vfsi_core::OpError) -> vfsi_core::OpError {
    if error.state() == vfsi_core::FailureState::NotAttempted {
        vfsi_core::OpError::failed(error.into_cause(), None)
    } else {
        error
    }
}

fn finish_copy_cleanup(
    result: vfsi_core::OpResult<u64>,
    close: vfsi_core::OpResult<()>,
) -> vfsi_core::OpResult<u64> {
    match (result, close) {
        (Ok(copied), Ok(())) => Ok(copied),
        (Ok(copied), Err(error)) => Err(copy_after_effect(error, copied)),
        (Err(error), close) => Err(merge_copy_failure(error, close)),
    }
}

// A no-follow copy must keep the source object observed before OPEN anchored
// through that OPEN. NFS OPEN follows a final symlink, so compare the opened
// handle with the handle resolved without following the final component.
fn pinned_source_handle(result: vfsi_core::OpResult<(NfsFh, u32)>) -> vfsi_core::OpResult<NfsFh> {
    result.and_then(|(fh, ftype)| {
        if ftype == nfs_ftype4_NF4LNK {
            Err(vfsi_core::OpError::failed(
                std::io::Error::from_raw_os_error(libc::ELOOP),
                None,
            ))
        } else {
            Ok(fh)
        }
    })
}

pub(super) fn copy_slots<T>(
    results: vfsi_core::EachResult<T>,
    count: usize,
) -> Vec<vfsi_core::OpResult<T>> {
    use vfsi_core::OpError;
    let mut results = match results {
        Ok(results) if results.len() <= count => results,
        Ok(_) => {
            return (0..count)
                .map(|_| {
                    Err(OpError::unknown(
                        vfsi_core::internal::errors::invalid_reply("excess COPY outcomes"),
                        None,
                    ))
                })
                .collect();
        }
        Err(cause) => {
            return vfsi_core::internal::errors::fanout(cause, count)
                .map(|cause| Err(OpError::not_attempted(cause)))
                .collect();
        }
    };
    results.resize_with(count, || {
        Err(OpError::unknown(
            vfsi_core::internal::errors::invalid_reply("missing COPY outcomes"),
            None,
        ))
    });
    results
}

fn copy_blocks_later_admission(error: &vfsi_core::OpError) -> bool {
    error.state() == vfsi_core::FailureState::Unknown
        || vfsi_core::transport_kind(error.cause()).is_some()
}

fn copy_admitted_in_order<'a>(
    groups: impl IntoIterator<Item = &'a [usize]>,
    output: &mut [Option<vfsi_core::OpResult<u64>>],
    mut copy_group: impl FnMut(&[usize], &mut [Option<vfsi_core::OpResult<u64>>]),
) {
    let mut blocker = None;
    for group in groups {
        if let Some(cause) = &blocker {
            for &index in group {
                output[index] = Some(Err(vfsi_core::OpError::not_attempted(
                    vfsi_core::internal::errors::from_shared(cause),
                )));
            }
        } else {
            copy_group(group, output);
            blocker = group.iter().find_map(|&index| {
                let error = output[index].as_mut()?.as_mut().err()?;
                copy_blocks_later_admission(error)
                    .then(|| vfsi_core::internal::errors::share_op_cause(error))
            });
        }
    }
}

fn copy_extent_batches(
    pairs: &[ExtentPair],
    width: usize,
    mut copy_batch: impl FnMut(&[ExtentPair]) -> Vec<vfsi_core::OpResult<u64>>,
) -> Vec<vfsi_core::OpResult<u64>> {
    let mut output = Vec::with_capacity(pairs.len());
    // Admission recovery is scoped to an OPEN batch. Use separate calls
    // for dependencies that require completion of an earlier copy.
    for batch in pairs.chunks(width) {
        let start = output.len();
        output.extend(copy_batch(batch));
        if output.len() < pairs.len()
            && let Some(error) = output[start..]
                .iter_mut()
                .filter_map(|result| result.as_mut().err())
                .find(|error| copy_blocks_later_admission(error))
        {
            // Keep every known result from the submitted batch. Later
            // batches have not opened or modified their destinations.
            let cause = vfsi_core::internal::errors::share_op_cause(error);
            output.resize_with(pairs.len(), || {
                Err(vfsi_core::OpError::not_attempted(
                    vfsi_core::internal::errors::from_shared(&cause),
                ))
            });
            break;
        }
    }
    output
}

fn is_server_copy_fallback_status(status: u32) -> bool {
    matches!(
        status,
        nfsstat4_NFS4ERR_NOTSUPP
            | nfsstat4_NFS4ERR_OP_ILLEGAL
            | nfsstat4_NFS4ERR_OFFLOAD_DENIED
            | nfsstat4_NFS4ERR_OFFLOAD_NO_REQS
            | nfsstat4_NFS4ERR_STALE_STATEID
            | nfsstat4_NFS4ERR_OLD_STATEID
            | nfsstat4_NFS4ERR_BAD_STATEID
    )
}

fn copy_rejection_allows_fallback(result: &vfsi_core::OpResult<u64>, copied: u64) -> bool {
    copied == 0 && result.as_ref().err().is_some_and(|error| {
        error.state() != vfsi_core::FailureState::Unknown
            && error.progress().is_none()
            && matches!(vfsi_core::native_status(error.cause()), Some(vfsi_core::StatusCode::Nfs(status)) if is_server_copy_fallback_status(status))
    })
}

fn effective_copy_length(pair: &ExtentPair, source: &VfAttrs) -> IoResult<Option<u64>> {
    match pair.length {
        Some(requested) if requested > 0 => {
            if !source.returned.contains(AttrMask::SIZE) {
                return Err(vfsi_core::internal::errors::invalid_reply(
                    "COPY source size was not returned",
                ));
            }
            Ok(Some(
                requested.min(source.size.saturating_sub(pair.src_offset)),
            ))
        }
        length => Ok(length),
    }
}

fn copy_range_may_overflow(pair: &ExtentPair) -> bool {
    let source_limit = u64::MAX - pair.src_offset;
    let upper_length = pair.length.unwrap_or(source_limit).min(source_limit);
    pair.dst_offset.checked_add(upper_length).is_none()
}

// Compare borrowed object identities, never stateids or allocation addresses.
// A source/destination alias within one pair is handled by that pair's copier.
fn copy_pairs_alias<'a>(pairs: impl ExactSizeIterator<Item = (&'a NfsFh, &'a NfsFh)>) -> bool {
    if pairs.len() < 2 {
        return false;
    }
    let mut seen = std::collections::HashSet::with_capacity(pairs.len().saturating_mul(2));
    for (source, destination) in pairs {
        if !seen.insert(source) || (source != destination && !seen.insert(destination)) {
            return true;
        }
    }
    false
}

fn open_destination_with_create_fallback<C, T>(
    client: &mut C,
    mut open: impl FnMut(&mut C, crate::client::OpenCreate) -> IoResult<T>,
    close_source: impl FnOnce(&mut C) -> IoResult<()>,
) -> vfsi_core::OpResult<T> {
    let destination = match open(client, crate::client::OpenCreate::NoCreate) {
        Ok(destination) => return Ok(destination),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match open(client, crate::client::OpenCreate::Guarded) {
                Err(error)
                    if error.kind() == std::io::ErrorKind::AlreadyExists
                        && !crate::client::uncertain_completion(&error) =>
                {
                    // Another creator won after NOENT. Open once without
                    // CREATE; never replay a creation with an uncertain reply.
                    open(client, crate::client::OpenCreate::NoCreate)
                }
                result => result,
            }
        }
        Err(error) => Err(error),
    };
    destination.map_err(|cause| {
        merge_copy_failure(copy_error(cause), close_source(client).map_err(copy_error))
    })
}

fn copy_extent_data<C>(
    client: &mut C,
    src_offset: u64,
    dst_offset: u64,
    length: Option<u64>,
    mut read: impl FnMut(&mut C, u64, u32) -> IoResult<(Vec<u8>, bool)>,
    mut write: impl FnMut(&mut C, u64, &[u8]) -> IoResult<usize>,
) -> vfsi_core::OpResult<u64> {
    let mut so = src_offset;
    let mut doff = dst_offset;
    let mut copied = 0u64;
    let outcome = (|| loop {
        if length.is_some_and(|length| copied >= length) {
            return Ok(doff);
        }
        let remaining = length.map_or(u64::MAX, |length| length - copied);
        let chunk_len = remaining.min(1 << 20) as u32;
        let (chunk, eof) = read(client, so, chunk_len)?;
        if chunk.len() > chunk_len as usize {
            return Err(std::io::Error::from_raw_os_error((ERR_IO) as i32));
        }
        if chunk.is_empty() {
            return if eof {
                Ok(doff)
            } else {
                Err(std::io::Error::from_raw_os_error((ERR_IO) as i32))
            };
        }
        let chunk_size = u64::try_from(chunk.len())
            .map_err(|_| std::io::Error::from_raw_os_error(libc::EOVERFLOW))?;
        super::io::write_all_at(client, doff, &chunk, |client, offset, suffix| {
            let written = write(client, offset, suffix)?;
            if written <= suffix.len() {
                copied = copied
                    .checked_add(written as u64)
                    .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EOVERFLOW))?;
            }
            Ok(written)
        })?;
        so = so
            .checked_add(chunk_size)
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EOVERFLOW))?;
        doff = doff
            .checked_add(chunk_size)
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EOVERFLOW))?;
        if eof {
            return Ok(doff);
        }
    })();
    outcome.map_err(|cause| copy_after_effect(copy_error(cause), copied))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Destination {
    OpenOrCreate,
    Existing,
    Exclusive,
}

impl NfsVecFs {
    /// Copy a whole file between connections, returning the number of bytes copied.
    ///
    /// With server COPY enabled on both v4.2 connections the destination pulls
    /// data directly from the source. Otherwise this streams bounded chunks
    /// through the client. Existing destination files are resized on success.
    /// Errors can leave a created or partially updated destination. An uncertain
    /// or partially completed COPY is never restarted as a streaming copy.
    pub fn copy_to(
        &mut self,
        source: impl AsRef<Path>,
        destination: &mut Self,
        target: impl AsRef<Path>,
    ) -> vfsi_core::OpResult<u64> {
        if vfsi_core::path::requires_directory(source.as_ref())
            || vfsi_core::path::requires_directory(target.as_ref())
        {
            return Err(vfsi_core::OpError::not_attempted(
                std::io::Error::from_raw_os_error(libc::ENOTDIR),
            ));
        }
        destination.ensure_writable(1).map_err(copy_error)?;
        let input = self
            .open_raw_impl(source.as_ref(), libc::O_RDONLY, 0)
            .map_err(copy_error)?;
        let src = &self.open_files[&input.fd().unwrap()];
        let (fh, id) = (src.fh.clone(), src.stateid);
        let result = (|| {
            let size = self.file_size(&fh).map_err(copy_error)?;
            #[cfg(all(target_os = "linux", feature = "cache"))]
            let guard = destination.fence_raw_paths();
            let output = destination
                .open_raw_impl(target.as_ref(), libc::O_WRONLY | libc::O_CREAT, 0o644)
                .map_err(copy_error)?;
            let dst = &destination.open_files[&output.fd().unwrap()];
            let op = crate::client::CopyOp {
                src_fh: fh,
                src_stateid: id,
                dst_fh: dst.fh.clone(),
                dst_stateid: dst.stateid,
                src_offset: 0,
                dst_offset: 0,
                count: size,
            };
            let result = self.transfer_to(destination, op);
            #[cfg(all(target_os = "linux", feature = "cache"))]
            if let Some(guard) = guard {
                guard.resolve(
                    true,
                    result
                        .as_ref()
                        .is_err_and(|e| e.state() == vfsi_core::FailureState::Unknown),
                );
            }
            finish_copy_cleanup(
                result,
                copy_slots(destination.close_temporary_descriptors(vec![output]), 1)
                    .pop()
                    .unwrap(),
            )
        })();
        finish_copy_cleanup(
            result,
            copy_slots(self.close_temporary_descriptors(vec![input]), 1)
                .pop()
                .unwrap(),
        )
    }

    fn transfer_to(
        &mut self,
        dst: &mut Self,
        mut op: crate::client::CopyOp,
    ) -> vfsi_core::OpResult<u64> {
        use vfsi_core::internal::errors::from_rpc;
        let same = self.server_identity() == dst.server_identity();
        if same && op.src_fh == op.dst_fh {
            return Err(copy_error(same_file_copy_error()));
        }
        let size = op.count;
        let mut copied = 0;
        if !same
            && size > 0
            && self.server_copy_enabled
            && dst.server_copy_enabled
            && let Some(peer) = dst.nfs.peer_addr()
        {
            match self.nfs.notify_copy(&op.src_fh, op.src_stateid, peer) {
                Ok(grant) => {
                    let id = grant.copy_grant().cnr_stateid;
                    let result = dst.pull_granted(&mut op, &grant);
                    // A cancellation failure must not cause a second copy. The
                    // lease and the close of the source bound grant lifetime.
                    let _ = self.nfs.cancel_copy(&op.src_fh, id);
                    copied = result?;
                }
                Err(error) => {
                    let error = copy_error(from_rpc(error));
                    if !inter_server_rejection(&error) {
                        return Err(error);
                    }
                }
            }
            if copied == 0 {
                dst.server_copy_stats.fallbacks += 1;
            }
        }
        if copied == 0 && size != 0 {
            copied = copy_extent_data(
                &mut dst.nfs,
                0,
                0,
                Some(size),
                |_, off, n| {
                    let chunk = self
                        .nfs
                        .read(&op.src_fh, &op.src_stateid, off, n)
                        .map_err(from_rpc)?;
                    // The source size was sampled before opening the target.
                    // A shorter stream must not cause a successful truncation.
                    if chunk.1 && (chunk.0.len() as u64) < size - off {
                        return Err(std::io::ErrorKind::UnexpectedEof.into());
                    }
                    Ok(chunk)
                },
                |nfs, off, data| {
                    nfs.write(
                        &op.dst_fh,
                        &op.dst_stateid,
                        off,
                        &data[..data.len().min(nfs.per_op_bytes())],
                    )
                    .map(|(n, _)| n as usize)
                    .map_err(from_rpc)
                },
            )?;
        }
        dst.nfs
            .setattr(&op.dst_fh, None, Some(copied))
            .map_err(from_rpc)
            .map_err(|e| copy_after_effect(copy_error(e), copied))?;
        Ok(copied)
    }

    // A zero return permits streaming. No failure after an acknowledged
    // prefix, or of uncertain completion, can take that path.
    fn pull_granted(
        &mut self,
        op: &mut crate::client::CopyOp,
        grant: &crate::compound::CompoundRes,
    ) -> vfsi_core::OpResult<u64> {
        if grant.copy_grant().cnr_source_server_len == 0 {
            // An empty list denotes a local COPY. Never reinterpret a foreign handle.
            return Ok(0);
        }
        let size = op.count;
        let mut copied = 0;
        while copied < size {
            op.src_offset = copied;
            op.dst_offset = copied;
            op.count = (size - copied).min(8 << 20);
            self.server_copy_stats.requests += 1;
            let results = self
                .nfs
                .copy_many_from(std::slice::from_ref(op), Some(grant));
            let result = copy_slots(results, 1).pop().unwrap();
            if copied == 0 && result.as_ref().is_err_and(inter_server_rejection) {
                return Ok(0);
            }
            let n = result.map_err(|e| copy_after_effect(e, copied))?;
            if n == 0 {
                return Err(copy_after_effect(
                    copy_error(std::io::ErrorKind::UnexpectedEof.into()),
                    copied,
                ));
            }
            self.server_copy_stats.operations += 1;
            copied += n;
        }
        Ok(copied)
    }
}

fn inter_server_rejection(error: &vfsi_core::OpError) -> bool {
    if error.state() == vfsi_core::FailureState::Unknown || error.progress().is_some() {
        return false;
    }
    let Some(vfsi_core::StatusCode::Nfs(status)) = vfsi_core::native_status(error.cause()) else {
        return false;
    };
    is_server_copy_fallback_status(status)
        || matches!(
            status,
            nfsstat4_NFS4ERR_PARTNER_NO_AUTH
                | nfsstat4_NFS4ERR_PARTNER_NOTSUPP
                | nfsstat4_NFS4ERR_BADHANDLE
                | nfsstat4_NFS4ERR_STALE
        )
}

impl NfsVecFs {
    fn pinned_source_handles(&mut self, paths: &[&Path]) -> Vec<vfsi_core::OpResult<NfsFh>> {
        let files: Vec<_> = paths
            .iter()
            .map(|path| FileOperand::from_os_path(path))
            .collect();
        let refs: Vec<_> = files.iter().collect();
        copy_slots(self.resolve_files_nfs(&refs, false), paths.len())
            .into_iter()
            .map(pinned_source_handle)
            .collect()
    }

    fn pinned_source_rejection(
        &self,
        pinned: Option<vfsi_core::OpResult<NfsFh>>,
        file: &FileOperand,
    ) -> Option<vfsi_core::OpError> {
        match pinned? {
            Ok(expected) => {
                let opened = file.fd().and_then(|fd| self.open_files.get(&fd));
                (!opened.is_some_and(|open| open.fh == expected)).then_some(
                    vfsi_core::OpError::failed(
                        std::io::Error::from_raw_os_error(libc::ELOOP),
                        None,
                    ),
                )
            }
            Err(error) => Some(error),
        }
    }

    fn copy_extent(
        &mut self,
        src_root_rel: &Path,
        dst_root_rel: &Path,
        p: &ExtentPair,
        no_follow_source: bool,
        alias_policy: CopyAliasPolicy,
    ) -> vfsi_core::OpResult<u64> {
        let pinned = if no_follow_source {
            // Resolve from the caller's namespace before comparing server handles.
            Some(
                self.pinned_source_handles(&[p.src_path.as_path()])
                    .pop()
                    .expect("one pinned source")?,
            )
        } else {
            None
        };
        let (sdir, sname) = split_path_bytes(path_bytes(src_root_rel))
            .map_err(|_| copy_error(std::io::Error::from_raw_os_error((ERR_NOENT) as i32)))?;
        let (ddir, dname) = split_path_bytes(path_bytes(dst_root_rel))
            .map_err(|_| copy_error(std::io::Error::from_raw_os_error((ERR_NOENT) as i32)))?;
        let sdirfh = self
            .resolve_path(&path_from_bytes(sdir), true)
            .map_err(copy_error)?;
        let ddirfh = self
            .resolve_path(&path_from_bytes(ddir), true)
            .map_err(copy_error)?;
        let (sfh, ssid) = self
            .nfs
            .open_path(
                &sdirfh,
                sname,
                OPEN4_SHARE_ACCESS_READ,
                crate::client::OpenCreate::NoCreate,
            )
            .map_err(|error| {
                let error = vfsi_core::internal::errors::from_rpc(error);
                if no_follow_source {
                    super::open::nofollow_open_error(error)
                } else {
                    error
                }
            })
            .map_err(copy_error)?;
        if pinned.as_ref().is_some_and(|expected| &sfh != expected) {
            // The source changed between lookup and OPEN. Do not open the destination.
            let close = self
                .nfs
                .close_temporary_path(&sfh, &ssid)
                .map_err(vfsi_core::internal::errors::from_rpc)
                .map_err(copy_error);
            return Err(merge_copy_failure(
                copy_error(std::io::Error::from_raw_os_error(libc::ELOOP)),
                close,
            ));
        }

        if copy_range_may_overflow(p)
            && let Err(cause) = self.validate_copy_destination_range(p, &sfh)
        {
            let closed = self
                .nfs
                .close_temporary_path(&sfh, &ssid)
                .map_err(vfsi_core::internal::errors::from_rpc)
                .map_err(copy_error);
            return Err(merge_copy_failure(copy_error(cause), closed));
        }

        // Kernel nfsd rejects CREATE_GUARDED on an existing file, so open the
        // destination without create and fall back to create only on NOENT.
        // Any failed destination open must release the already-open source.
        let (dfh, dsid) = open_destination_with_create_fallback(
            &mut self.nfs,
            |nfs, create| {
                nfs.open_path(&ddirfh, dname, OPEN4_SHARE_ACCESS_WRITE, create)
                    .map_err(vfsi_core::internal::errors::from_rpc)
            },
            |nfs| {
                nfs.close_temporary_path(&sfh, &ssid)
                    .map_err(vfsi_core::internal::errors::from_rpc)
            },
        )?;

        let same_file = sfh == dfh;
        let read_state = if same_file { &dsid } else { &ssid };
        // Compare the opened handles before copying or resizing. Different
        // paths (including hard links) can name the same file.
        let result = if same_file && matches!(alias_policy, CopyAliasPolicy::Reject) {
            Err(copy_error(same_file_copy_error()))
        } else {
            self.copy_opened_extent(&sfh, read_state, &dfh, &dsid, p)
        };
        let source_close = if same_file {
            Ok(())
        } else {
            self.nfs
                .close_temporary_path(&sfh, &ssid)
                .map_err(vfsi_core::internal::errors::from_rpc)
        };
        let destination_close = self
            .nfs
            .close_temporary_path(&dfh, &dsid)
            .map_err(vfsi_core::internal::errors::from_rpc);
        let result = finish_copy_cleanup(result, source_close.map_err(copy_error));
        finish_copy_cleanup(result, destination_close.map_err(copy_error))
    }

    fn validate_copy_destination_range(
        &mut self,
        pair: &ExtentPair,
        source: &NfsFh,
    ) -> IoResult<()> {
        let available = self.file_size(source)?.saturating_sub(pair.src_offset);
        let length = pair.length.unwrap_or(available).min(available);
        pair.dst_offset
            .checked_add(length)
            .map(|_| ())
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EOVERFLOW))
    }

    fn copy_opened_extent(
        &mut self,
        sfh: &NfsFh,
        ssid: &stateid4,
        dfh: &NfsFh,
        dsid: &stateid4,
        p: &ExtentPair,
    ) -> vfsi_core::OpResult<u64> {
        let length = if sfh == dfh && p.dst_offset > p.src_offset {
            // Forward writes can extend their own source. Bound both the
            // overlap check and every READ by the original available data.
            let Some(length) = p.length else {
                return Err(copy_error(std::io::Error::from(
                    std::io::ErrorKind::InvalidInput,
                )));
            };
            let length = if length == 0 {
                0
            } else {
                length.min(
                    self.file_size(sfh)
                        .map_err(copy_error)?
                        .saturating_sub(p.src_offset),
                )
            };
            if p.dst_offset - p.src_offset < length {
                return Err(copy_error(std::io::Error::from(
                    std::io::ErrorKind::InvalidInput,
                )));
            }
            Some(length)
        } else {
            p.length
        };
        let final_size = copy_extent_data(
            &mut self.nfs,
            p.src_offset,
            p.dst_offset,
            length,
            |nfs, offset, count| {
                nfs.read(sfh, ssid, offset, count)
                    .map_err(vfsi_core::internal::errors::from_rpc)
            },
            |nfs, offset, data| {
                nfs.write(dfh, dsid, offset, data)
                    .map(|(written, _)| written as usize)
                    .map_err(vfsi_core::internal::errors::from_rpc)
            },
        )?;
        let copied = final_size - p.dst_offset;
        // Truncate any stale tail beyond what was copied (cp semantics).
        self.nfs
            .setattr(dfh, None, Some(final_size))
            .map_err(vfsi_core::internal::errors::from_rpc)
            .map_err(|cause| copy_after_effect(copy_error(cause), copied))?;
        Ok(copied)
    }

    pub(super) fn copy_data_client_side(
        &mut self,
        pairs: &[ExtentPair],
        no_follow_source: bool,
        alias_policy: CopyAliasPolicy,
    ) -> vfsi_core::EachResult<u64> {
        self.ensure_writable(pairs.len())?;
        let mut fatal: Option<std::sync::Arc<std::io::Error>> = None;
        Ok(pairs
            .iter()
            .map(|pair| {
                if let Some(cause) = &fatal {
                    return Err(vfsi_core::OpError::not_attempted(
                        vfsi_core::internal::errors::from_shared(cause),
                    ));
                }
                let result = (|| {
                    vfsi_core::internal::validate_copy_paths(pair)?;
                    let source = if no_follow_source {
                        self.server_path(&pair.src_path)
                    } else {
                        self.follow_target_path(&self.server_path(&pair.src_path))
                            .map_err(copy_error)?
                    };
                    let destination = self
                        .follow_target_path(&self.server_path(&pair.dst_path))
                        .map_err(copy_error)?;
                    self.copy_extent(&source, &destination, pair, no_follow_source, alias_policy)
                })();
                result.map_err(|mut error| {
                    if copy_blocks_later_admission(&error) {
                        fatal = Some(vfsi_core::internal::errors::share_op_cause(&mut error));
                    }
                    error
                })
            })
            .collect())
    }

    pub(super) fn copy_tree_files(
        &mut self,
        pairs: &[ExtentPair],
        create: bool,
    ) -> vfsi_core::EachResult<()> {
        let destination = if create {
            Destination::Exclusive
        } else {
            Destination::Existing
        };
        // TreeBuilder supplies independent paths. Wider batches amortize OPEN,
        // COPY and CLOSE while bounding the number of simultaneous owners.
        self.with_raw_path_batch(
            || !pairs.is_empty(),
            |client| {
                Ok(copy_extent_batches(pairs, 32, |batch| {
                    client.copy_extents_server_side(batch, true, destination)
                })
                .into_iter()
                .map(|r| r.map(|_| ()))
                .collect())
            },
        )
    }

    fn copy_extents_server_side(
        &mut self,
        pairs: &[ExtentPair],
        no_follow_source: bool,
        destination: Destination,
    ) -> Vec<vfsi_core::OpResult<u64>> {
        use vfsi_core::{OpError, OpResult};
        let sources: Vec<_> = pairs.iter().map(|pair| pair.src_path.as_path()).collect();
        let mut pinned: Vec<Option<OpResult<NfsFh>>> = if no_follow_source {
            self.pinned_source_handles(&sources)
                .into_iter()
                .map(Some)
                .collect()
        } else {
            (0..pairs.len()).map(|_| None).collect()
        };
        let source_flags = if no_follow_source {
            libc::O_RDONLY | libc::O_NOFOLLOW
        } else {
            libc::O_RDONLY
        };
        // Tree copies must not turn a rejected LOOKUP into a scalar OPEN
        // through a substituted symlink, on either side of the transfer.
        let opened = copy_slots(
            self.open_paths(
                &sources,
                &vec![source_flags; pairs.len()],
                &vec![0; pairs.len()],
                destination == Destination::OpenOrCreate,
            ),
            pairs.len(),
        );
        let open_attempted = |result: &OpResult<FileOperand>| !matches!(result, Err(error) if error.state() == vfsi_core::FailureState::NotAttempted);
        let mut source_attempted: Vec<_> = opened.iter().map(open_attempted).collect();
        let mut output: Vec<Option<OpResult<u64>>> = (0..pairs.len()).map(|_| None).collect();
        let mut src = (0..pairs.len()).map(|_| None).collect::<Vec<_>>();
        let mut dst = (0..pairs.len()).map(|_| None).collect::<Vec<_>>();
        let mut active = Vec::new();
        let mut retry_from = pairs.len();
        let source_missing = |error: &OpError| {
            error.state() != vfsi_core::FailureState::Unknown
                && error.cause().kind() == std::io::ErrorKind::NotFound
        };
        for (index, result) in opened.into_iter().enumerate() {
            match result {
                Ok(file) => {
                    let rejected = self.pinned_source_rejection(pinned[index].take(), &file);
                    src[index] = Some(file);
                    match rejected {
                        Some(error) => output[index] = Some(Err(error)),
                        None => active.push(index),
                    }
                }
                Err(error) => {
                    if !active.is_empty() && source_missing(&error) {
                        retry_from = retry_from.min(index);
                    }
                    output[index] = Some(Err(error));
                }
            }
        }
        let prefix = active.partition_point(|&index| index < retry_from);
        self.copy_admitted_extents(
            pairs,
            destination,
            &src,
            &mut dst,
            &active[..prefix],
            &mut output,
        );
        // An absent source can be created by an earlier copy, including
        // through an alias. Recheck only definite missing sources, in order.
        // Keep already-open owners until cleanup and preserve other failures.
        if retry_from < pairs.len() {
            use vfsi_core::FailureState;
            let mut failed = Vec::new();
            let mut replacements = std::collections::HashMap::new();
            let record_copy =
                |fs: &Self,
                 index: usize,
                 slot: &mut Option<OpResult<u64>>,
                 destination: Option<&FileOperand>,
                 failed: &mut Vec<_>,
                 replacements: &mut std::collections::HashMap<NfsFh, usize>| {
                    match slot.as_mut()? {
                        Ok(_) => {
                            // Only a copy from destination offset zero replaces
                            // the full contents, including any failed older prefix.
                            if pairs[index].dst_offset == 0
                                && let Some(fd) = destination.and_then(FileOperand::fd)
                            {
                                replacements.insert(fs.open_files[&fd].fh.clone(), index);
                            }
                            None
                        }
                        Err(error) if copy_blocks_later_admission(error) => {
                            Some(vfsi_core::internal::errors::share_op_cause(error))
                        }
                        Err(error) => match error.state() {
                            FailureState::Failed => {
                                failed.push((
                                    index,
                                    vfsi_core::internal::errors::share_op_cause(error),
                                ));
                                None
                            }
                            _ => None,
                        },
                    }
                };
            let mut uncertain = active[..prefix].iter().find_map(|&index| {
                record_copy(
                    self,
                    index,
                    &mut output[index],
                    dst[index].as_ref(),
                    &mut failed,
                    &mut replacements,
                )
            });
            for index in retry_from..pairs.len() {
                let retry_source = output[index]
                    .as_ref()
                    .and_then(|result| result.as_ref().err())
                    .is_some_and(source_missing);
                // A no-follow source rejected after OPEN keeps its temporary
                // owner only for cleanup; never re-admit it below.
                if !retry_source && output[index].is_some() {
                    continue;
                }
                let blocker = if retry_source || src[index].is_some() {
                    uncertain.as_ref()
                } else {
                    None
                };
                if blocker.is_none() && retry_source {
                    let opened = self.vopen_raw_impl(
                        &[pairs[index].src_path.as_path()],
                        &[source_flags],
                        &[0],
                    );
                    let opened = copy_slots(opened, 1).pop().expect("one source slot");
                    source_attempted[index] |= open_attempted(&opened);
                    match opened {
                        Ok(file) => {
                            let rejected =
                                self.pinned_source_rejection(pinned[index].take(), &file);
                            src[index] = Some(file);
                            if let Some(error) = rejected {
                                output[index] = Some(Err(error));
                                continue;
                            }
                            output[index] = None;
                        }
                        Err(error) => output[index] = Some(Err(error)),
                    }
                }
                // Re-admitted and preopened sources use the same pinned
                // identity check. A failure on a different file cannot
                // suppress an otherwise valid dependent copy.
                let blocker = blocker.or_else(|| {
                    let source_fd = src[index].as_ref()?.fd()?;
                    let source = self.open_files[&source_fd].fh.clone();
                    let replacement = replacements.get(&source).copied();
                    failed.iter().find_map(|&(failed_index, ref cause)| {
                        if replacement.is_some_and(|index| index > failed_index) {
                            return None;
                        }
                        let affected = match dst[failed_index].as_ref().and_then(FileOperand::fd) {
                            Some(fd) => self.open_files[&fd].fh == source,
                            // OPEN may create a file before registration
                            // fails. A matching filehandle proves dependency;
                            // a failed lookup does not identify the source.
                            None if retry_source => {
                                let path = self.server_path(&pairs[failed_index].dst_path);
                                self.resolve_path(&path, true)
                                    .is_ok_and(|destination| destination == source)
                            }
                            None => false,
                        };
                        affected.then_some(cause)
                    })
                });
                if let Some(cause) = blocker {
                    output[index] = Some(Err(OpError::not_attempted(
                        vfsi_core::internal::errors::from_shared(cause),
                    )));
                } else if src[index].is_some() {
                    self.copy_admitted_extents(
                        pairs,
                        destination,
                        &src,
                        &mut dst,
                        &[index],
                        &mut output,
                    );
                    uncertain = record_copy(
                        self,
                        index,
                        &mut output[index],
                        dst[index].as_ref(),
                        &mut failed,
                        &mut replacements,
                    );
                }
            }
        }
        let mut cleanup = Vec::new();
        let mut owners = Vec::new();
        for (index, (source, destination)) in src.into_iter().zip(dst).enumerate() {
            for file in [source, destination].into_iter().flatten() {
                owners.push(index);
                cleanup.push(file);
            }
        }
        let count = cleanup.len();
        for (index, result) in owners
            .into_iter()
            .zip(copy_slots(self.close_temporary_descriptors(cleanup), count))
        {
            if let Err(error) = result
                && let Some(outcome) = output[index].take()
            {
                output[index] = Some(finish_copy_cleanup(outcome, Err(error)));
            }
        }
        output
            .into_iter()
            .zip(source_attempted)
            .map(|(slot, source_attempted)| {
                let outcome = slot.unwrap_or_else(|| {
                    Err(OpError::unknown(
                        vfsi_core::internal::errors::invalid_reply("missing COPY outcome"),
                        None,
                    ))
                });
                if source_attempted {
                    // Dependency planning preserves whether COPY was unsent.
                    // The public outcome also accounts for the source OPEN.
                    outcome.map_err(copy_failure_after_source_open)
                } else {
                    outcome
                }
            })
            .collect()
    }

    fn copy_admitted_extents(
        &mut self,
        pairs: &[ExtentPair],
        destination: Destination,
        src: &[Option<FileOperand>],
        dst: &mut [Option<FileOperand>],
        active: &[usize],
        output: &mut [Option<vfsi_core::OpResult<u64>>],
    ) {
        let groups = active.chunk_by(|&left, &right| {
            !copy_range_may_overflow(&pairs[left]) && !copy_range_may_overflow(&pairs[right])
        });
        // The surrounding batch owns dependency outcomes and source OPENs.
        copy_admitted_in_order(groups, output, |group, output| {
            self.copy_admitted_group(pairs, destination, src, dst, group, output);
        });
    }

    fn copy_admitted_group(
        &mut self,
        pairs: &[ExtentPair],
        destination: Destination,
        src: &[Option<FileOperand>],
        dst: &mut [Option<FileOperand>],
        active: &[usize],
        output: &mut [Option<vfsi_core::OpResult<u64>>],
    ) {
        if active.is_empty() {
            return;
        }
        if let &[index] = active
            && copy_range_may_overflow(&pairs[index])
        {
            let fd = src[index]
                .as_ref()
                .and_then(FileOperand::fd)
                .expect("admitted source");
            let source = self.open_files[&fd].fh.clone();
            if let Err(cause) = self.validate_copy_destination_range(&pairs[index], &source) {
                output[index] = Some(Err(copy_error(cause)));
                return;
            }
        }
        let paths: Vec<_> = active
            .iter()
            .map(|&index| pairs[index].dst_path.as_path())
            .collect();
        let (flags, mode) = match destination {
            Destination::OpenOrCreate => (libc::O_WRONLY | libc::O_CREAT, 0o644),
            Destination::Existing => (libc::O_WRONLY | libc::O_NOFOLLOW, 0),
            Destination::Exclusive => (
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
                0o600,
            ),
        };
        let opened = copy_slots(
            self.open_paths(
                &paths,
                &vec![flags; paths.len()],
                &vec![mode; paths.len()],
                destination == Destination::OpenOrCreate,
            ),
            paths.len(),
        );
        let mut ready = Vec::new();
        for (index, result) in active.iter().copied().zip(opened) {
            match result {
                Ok(file) => {
                    dst[index] = Some(file);
                    ready.push(index);
                }
                Err(error) => output[index] = Some(Err(error)),
            }
        }
        // Identity dependencies retain the existing serial backend semantics;
        // unique OPEN owners let us reuse the admitted handles without reopening.
        let aliases = copy_pairs_alias(ready.iter().map(|&index| {
            let source = &self.open_files[&src[index].as_ref().unwrap().fd().unwrap()];
            let destination = &self.open_files[&dst[index].as_ref().unwrap().fd().unwrap()];
            (&source.fh, &destination.fh)
        }));
        if aliases {
            copy_admitted_in_order(ready.chunks(1), output, |group, output| {
                self.copy_opened_batch(pairs, src, dst, group, output);
            });
        } else {
            self.copy_opened_batch(pairs, src, dst, &ready, output);
        }
    }

    fn copy_opened_batch(
        &mut self,
        pairs: &[ExtentPair],
        sources: &[Option<FileOperand>],
        destinations: &[Option<FileOperand>],
        indices: &[usize],
        output: &mut [Option<vfsi_core::OpResult<u64>>],
    ) {
        use vfsi_core::OpError;
        let explicit = indices
            .iter()
            .copied()
            .enumerate()
            .filter(|&(_, index)| pairs[index].length.is_some_and(|length| length > 0));
        let mut attrs: Vec<_> = explicit
            .clone()
            .map(|(_, index)| VfAttrs {
                file: sources[index].as_ref().unwrap().clone(),
                masks: AttrMask::SIZE,
                ..VfAttrs::default()
            })
            .collect();
        #[cfg(feature = "test-faults")]
        let readiness = if attrs.is_empty() {
            Ok(())
        } else {
            self.inject_open_fault(OpenFaultPoint::BeforeCopySourceAttrs)
        };
        #[cfg(not(feature = "test-faults"))]
        let readiness: IoResult<()> = Ok(());
        let results = if attrs.is_empty() {
            Ok(Vec::new())
        } else {
            readiness.and_then(|()| self.vgetattrs_impl(&mut attrs))
        };
        #[cfg(feature = "test-faults")]
        let results = results.map(|mut outcomes| {
            for (index, outcome) in outcomes.iter_mut().enumerate() {
                if let Err(cause) =
                    self.inject_open_fault(OpenFaultPoint::AfterCopySourceAttrs { index })
                {
                    *outcome = Err(copy_error(cause));
                }
            }
            outcomes
        });
        let mut lengths: Vec<_> = indices.iter().map(|&index| pairs[index].length).collect();
        let count = attrs.len();
        for (((position, index), attrs), result) in
            explicit.zip(attrs).zip(copy_slots(results, count))
        {
            match result.and_then(|()| {
                effective_copy_length(&pairs[index], &attrs).map_err(OpError::not_attempted)
            }) {
                Ok(length) => lengths[position] = length,
                Err(error) => output[index] = Some(Err(copy_after_effect(error, 0))),
            }
        }
        // GETATTR can recover the session and replace every retained stateid.
        // Snapshot only after that recovery, including each serial alias batch.
        let copies: Vec<_> = indices
            .iter()
            .map(|&index| {
                let source = &self.open_files[&sources[index].as_ref().unwrap().fd().unwrap()];
                let destination =
                    &self.open_files[&destinations[index].as_ref().unwrap().fd().unwrap()];
                crate::client::CopyOp {
                    src_fh: source.fh.clone(),
                    src_stateid: source.stateid,
                    dst_fh: destination.fh.clone(),
                    dst_stateid: destination.stateid,
                    src_offset: pairs[index].src_offset,
                    dst_offset: pairs[index].dst_offset,
                    count: pairs[index].length.unwrap_or(0),
                }
            })
            .collect();
        let mut totals = vec![0u64; copies.len()];
        // Reject same-object copies before skipping empty payloads: even a
        // zero-byte copy can reach the destination resize below.
        let mut pending: Vec<_> = (0..indices.len())
            .filter(|&position| {
                let index = indices[position];
                if output[index].is_some() {
                    return false;
                }
                let op = &copies[position];
                match should_copy_payload(&op.src_fh, &op.dst_fh, lengths[position]) {
                    Err(error) => {
                        output[index] = Some(Err(error));
                        false
                    }
                    Ok(false) => false,
                    Ok(true) if !self.server_copy_enabled => {
                        output[index] = Some(self.copy_opened_extent(
                            &op.src_fh,
                            &op.src_stateid,
                            &op.dst_fh,
                            &op.dst_stateid,
                            &pairs[index],
                        ));
                        false
                    }
                    Ok(true) => true,
                }
            })
            .collect();
        while !pending.is_empty() {
            let active: Vec<_> = pending
                .iter()
                .map(|&position| {
                    let op = &copies[position];
                    crate::client::CopyOp {
                        src_fh: op.src_fh.clone(),
                        src_stateid: op.src_stateid,
                        dst_fh: op.dst_fh.clone(),
                        dst_stateid: op.dst_stateid,
                        src_offset: op.src_offset + totals[position],
                        dst_offset: op.dst_offset + totals[position],
                        count: lengths[position]
                            .map(|length| length - totals[position])
                            .unwrap_or(0),
                    }
                })
                .collect();
            self.server_copy_stats.requests += 1;
            let outcomes = copy_slots(self.nfs.copy_many(&active), active.len());
            let mut next = Vec::new();
            for (&position, result) in pending.iter().zip(outcomes) {
                let index = indices[position];
                if copy_rejection_allows_fallback(&result, totals[position]) {
                    self.server_copy_enabled = false;
                    self.server_copy_stats.fallbacks += 1;
                    let op = &copies[position];
                    output[index] = Some(self.copy_opened_extent(
                        &op.src_fh,
                        &op.src_stateid,
                        &op.dst_fh,
                        &op.dst_stateid,
                        &pairs[index],
                    ));
                    continue;
                }
                match result {
                    Ok(count) => {
                        self.server_copy_stats.operations += 1;
                        let op = &copies[position];
                        let updated = totals[position].checked_add(count).filter(|&total| {
                            op.src_offset.checked_add(total).is_some()
                                && op.dst_offset.checked_add(total).is_some()
                        });
                        let Some(total) = updated else {
                            let error = OpError::unknown(
                                std::io::Error::from_raw_os_error(libc::EOVERFLOW),
                                None,
                            );
                            output[index] = Some(Err(copy_after_effect(error, totals[position])));
                            continue;
                        };
                        totals[position] = total;
                        if count != 0 && lengths[position].is_none_or(|length| total < length) {
                            next.push(position);
                        }
                    }
                    Err(error) => {
                        // Destination OPEN may already have created an entry.
                        // Never advertise a logical copy as untouched afterwards.
                        output[index] = Some(Err(copy_after_effect(error, totals[position])));
                    }
                }
            }
            pending = next;
        }
        let finished: Vec<_> = (0..indices.len())
            .filter(|&position| output[indices[position]].is_none())
            .collect();
        let attrs: Vec<_> = finished
            .iter()
            .map(|&position| crate::client::SetattrOp {
                fh: copies[position].dst_fh.clone(),
                mode: None,
                uid: None,
                gid: None,
                size: copies[position].dst_offset.checked_add(totals[position]),
                atime: None,
                mtime: None,
            })
            .collect();
        for (&position, result) in finished
            .iter()
            .zip(copy_slots(self.nfs.setattr_many(&attrs), attrs.len()))
        {
            output[indices[position]] = Some(
                result
                    .map(|()| totals[position])
                    .map_err(|error| copy_after_effect(error, totals[position])),
            );
        }
    }

    pub(super) fn vcopy_data_nfs(&mut self, pairs: &[ExtentPair]) -> vfsi_core::EachResult<()> {
        self.vcopy_data_nfs_with_follow(pairs, true)
    }

    pub(super) fn vcopy_data_nfs_with_follow(
        &mut self,
        pairs: &[ExtentPair],
        follow_source_symlinks: bool,
    ) -> vfsi_core::EachResult<()> {
        self.copy_data_with_counts_mode(pairs, follow_source_symlinks)
            .map(|results| {
                results
                    .into_iter()
                    .map(|result| result.map(|_| ()))
                    .collect()
            })
    }

    /// Copy extents with the acknowledged byte count, including EOF-short copies.
    #[doc(hidden)]
    pub fn copy_data_with_counts(&mut self, pairs: &[ExtentPair]) -> vfsi_core::EachResult<u64> {
        self.copy_data_with_counts_mode(pairs, true)
    }

    fn copy_data_with_counts_mode(
        &mut self,
        pairs: &[ExtentPair],
        follow_source_symlinks: bool,
    ) -> vfsi_core::EachResult<u64> {
        self.ensure_writable(pairs.len())?;
        self.with_raw_path_batch(
            || !pairs.is_empty(),
            |client| {
                Ok(copy_extent_batches(pairs, 8, |batch| {
                    if client.server_copy_enabled {
                        client.copy_extents_server_side(
                            batch,
                            !follow_source_symlinks,
                            Destination::OpenOrCreate,
                        )
                    } else {
                        copy_slots(
                            client.copy_data_client_side(
                                batch,
                                !follow_source_symlinks,
                                CopyAliasPolicy::Reject,
                            ),
                            batch.len(),
                        )
                    }
                }))
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_alias_detection_matches_cross_pair_identity_conflicts() {
        let handles: Vec<_> = (0u64..128)
            .map(|value| NfsFh::test_from_bytes(value.to_be_bytes().to_vec()))
            .collect();
        for seed in 0usize..32 {
            for count in 0..64 {
                let pairs: Vec<_> = (0..count)
                    .map(|i| {
                        let source = (i * 17 + seed) % handles.len();
                        let destination = (i * (seed + 1) + 7) % handles.len();
                        (&handles[source], &handles[destination])
                    })
                    .collect();
                let expected = pairs.iter().enumerate().any(|(i, (source, destination))| {
                    pairs[i + 1..]
                        .iter()
                        .any(|(other_source, other_destination)| {
                            source == other_source
                                || source == other_destination
                                || destination == other_source
                                || destination == other_destination
                        })
                });
                assert_eq!(copy_pairs_alias(pairs.into_iter()), expected);
            }
        }
        let same_bytes = handles[0].clone();
        assert!(!copy_pairs_alias([(&handles[0], &same_bytes)].into_iter()));
        assert!(copy_pairs_alias(
            [(&handles[0], &handles[1]), (&handles[2], &same_bytes),].into_iter()
        ));
    }

    #[test]
    fn copy_alias_detection_handles_large_independent_and_fanout_batches() {
        let handles: Vec<_> = (0u64..8192)
            .map(|value| NfsFh::test_from_bytes(value.to_be_bytes().to_vec()))
            .collect();
        assert!(!copy_pairs_alias(
            handles
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| (&pair[0], &pair[1]))
        ));
        assert!(copy_pairs_alias(
            (1..4096).map(|index| (&handles[0], &handles[index]))
        ));
    }

    #[test]
    fn destination_create_race_reopens_existing_without_replaying_create() {
        use crate::client::OpenCreate;
        for terminal in [None, Some(nfsstat4_NFS4ERR_ACCESS)] {
            let mut client = (Vec::new(), false);
            let result = open_destination_with_create_fallback(
                &mut client,
                |client, create| {
                    client.0.push(create);
                    let status = match client.0.len() {
                        1 => Some(nfsstat4_NFS4ERR_NOENT),
                        2 => Some(nfsstat4_NFS4ERR_EXIST),
                        3 => terminal,
                        _ => panic!("create race retry must be bounded"),
                    };
                    match status {
                        Some(status) => Err(vfsi_core::internal::errors::from_status(
                            vfsi_core::StatusCode::Nfs(status),
                        )),
                        None => Ok(17),
                    }
                },
                |client| {
                    client.1 = true;
                    Ok(())
                },
            );
            assert_eq!(
                client.0,
                [
                    OpenCreate::NoCreate,
                    OpenCreate::Guarded,
                    OpenCreate::NoCreate
                ]
            );
            assert_eq!(client.1, terminal.is_some());
            match terminal {
                Some(code) => {
                    assert_eq!(crate::test_native_code(result.unwrap_err().cause()), code)
                }
                None => assert_eq!(result.unwrap(), 17),
            }
        }
    }

    #[test]
    fn uncertain_destination_create_is_not_replayed() {
        let mut client = (Vec::new(), false);
        let result = open_destination_with_create_fallback(
            &mut client,
            |client, create| {
                client.0.push(create);
                if client.0.len() == 1 {
                    Err::<(), _>(std::io::Error::from(std::io::ErrorKind::NotFound))
                } else {
                    Err(vfsi_core::internal::errors::invalid_reply(
                        "lost create reply",
                    ))
                }
            },
            |client| {
                client.1 = true;
                Ok(())
            },
        );
        assert_eq!(client.0.len(), 2);
        assert!(client.1);
        assert_eq!(
            vfsi_core::transport_kind(result.unwrap_err().cause()),
            Some(vfsi_core::TransportKind::InvalidReply)
        );
    }

    #[test]
    fn failed_guarded_destination_open_closes_the_source() {
        #[derive(Default)]
        struct Client {
            attempts: Vec<crate::client::OpenCreate>,
            source_closed: bool,
        }

        let mut client = Client::default();
        let error = open_destination_with_create_fallback(
            &mut client,
            |client, create| {
                client.attempts.push(create);
                Err::<(), _>(vfsi_core::internal::errors::from_status(
                    vfsi_core::StatusCode::Nfs(match create {
                        crate::client::OpenCreate::NoCreate => nfsstat4_NFS4ERR_NOENT,
                        crate::client::OpenCreate::Guarded => nfsstat4_NFS4ERR_ACCESS,
                        _ => unreachable!(),
                    }),
                ))
            },
            |client| {
                client.source_closed = true;
                Err(vfsi_core::internal::errors::transport(
                    vfsi_core::TransportKind::Timeout,
                    "lost source CLOSE reply",
                ))
            },
        )
        .unwrap_err();

        assert_eq!(error.state(), vfsi_core::FailureState::Unknown);
        assert_eq!(
            crate::test_native_code(error.cause()),
            nfsstat4_NFS4ERR_ACCESS
        );
        assert_eq!(
            client.attempts,
            [
                crate::client::OpenCreate::NoCreate,
                crate::client::OpenCreate::Guarded,
            ]
        );
        assert!(client.source_closed);
    }

    #[test]
    fn explicit_copy_lengths_require_confirmed_size_and_preserve_zero_and_eof() {
        let mut pair = ExtentPair::new("/source", 3, "/destination", 0, Some(4));
        let mut source = VfAttrs {
            size: 9,
            returned: AttrMask::SIZE,
            ..Default::default()
        };
        assert_eq!(effective_copy_length(&pair, &source).unwrap(), Some(4));
        pair.src_offset = 8;
        assert_eq!(effective_copy_length(&pair, &source).unwrap(), Some(1));
        pair.src_offset = u64::MAX;
        assert_eq!(effective_copy_length(&pair, &source).unwrap(), Some(0));
        source.returned = AttrMask::empty();
        source.size = 999; // A stale payload cannot substitute for a returned field.
        let error = effective_copy_length(&pair, &source).unwrap_err();
        assert_eq!(
            vfsi_core::transport_kind(&(error)),
            Some(vfsi_core::TransportKind::InvalidReply)
        );
        for length in [None, Some(0)] {
            pair.length = length;
            assert_eq!(effective_copy_length(&pair, &source).unwrap(), length);
        }
    }

    #[test]
    fn copy_fallback_requires_an_individual_rejection_without_confirmed_progress() {
        use vfsi_core::{IoProgress, OpError};
        let rejected = |status| {
            Err(OpError::failed(
                vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Nfs(status)),
                None,
            ))
        };
        let unsupported = nfsstat4_NFS4ERR_OFFLOAD_DENIED;
        assert!(copy_rejection_allows_fallback(&rejected(unsupported), 0));
        assert!(!copy_rejection_allows_fallback(&rejected(unsupported), 8));
        for count in [0, 8] {
            assert!(
                !copy_rejection_allows_fallback(&Ok(count), 0),
                "successful siblings are never replayed"
            );
        }
        assert!(!copy_rejection_allows_fallback(
            &Err(OpError::unknown(
                vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Nfs(unsupported)),
                None
            )),
            0
        ));
        assert!(!copy_rejection_allows_fallback(
            &Err(OpError::failed(
                vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Nfs(unsupported)),
                Some(IoProgress::Write { bytes_written: 1 })
            )),
            0
        ));
        for status in [nfsstat4_NFS4ERR_ACCESS, nfsstat4_NFS4ERR_MOVED] {
            assert!(!copy_rejection_allows_fallback(&rejected(status), 0));
        }
    }

    #[test]
    fn copy_fallback_accepts_eof_and_returns_final_destination_size() {
        let mut client = ();
        let mut reads = 0;
        let mut writes = Vec::new();
        let final_size = copy_extent_data(
            &mut client,
            40,
            12,
            None,
            |_, offset, _| {
                reads += 1;
                assert_eq!(offset, 40);
                Ok((b"abc".to_vec(), true))
            },
            |_, offset, data| {
                writes.push((offset, data.to_vec()));
                Ok(data.len())
            },
        )
        .unwrap();
        assert_eq!(final_size, 15);
        assert_eq!(reads, 1);
        assert_eq!(writes, [(12, b"abc".to_vec())]);

        let final_size = copy_extent_data(
            &mut client,
            40,
            24,
            None,
            |_, _, _| Ok((Vec::new(), true)),
            |_, _, _| panic!("EOF must not write"),
        )
        .unwrap();
        assert_eq!(final_size, 24);
    }

    #[test]
    fn copy_fallback_rejects_empty_non_eof_read() {
        let mut client = ();
        let mut writes = 0;
        let error = copy_extent_data(
            &mut client,
            0,
            0,
            None,
            |_, _, _| Ok((Vec::new(), false)),
            |_, _, data| {
                writes += 1;
                Ok(data.len())
            },
        )
        .unwrap_err();

        assert_eq!(crate::test_native_code(error.cause()), ERR_IO);
        assert_eq!(writes, 0);
    }

    #[test]
    fn fallback_extent_preserves_confirmed_bytes_from_prior_reads_and_short_writes() {
        let mut writes = Vec::new();
        let error = copy_extent_data(
            &mut writes,
            0,
            12,
            None,
            |_, offset, _| Ok((vec![0; 4], offset != 0)),
            |calls, offset, data| {
                calls.push((offset, data.len()));
                match offset {
                    12 => Ok(4),
                    16 => Ok(2),
                    _ => Err(std::io::Error::from_raw_os_error(libc::ENOSPC)),
                }
            },
        )
        .unwrap_err();
        assert_eq!(writes, [(12, 4), (16, 4), (18, 2)]);
        assert_eq!(error.cause().raw_os_error(), Some(libc::ENOSPC));
        assert_eq!(
            error.progress(),
            Some(&vfsi_core::IoProgress::Write { bytes_written: 6 })
        );
    }

    #[test]
    fn copy_cleanup_retains_primary_status_and_bytes_across_lost_close() {
        let rejected = || {
            vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Nfs(
                nfsstat4_NFS4ERR_ACCESS,
            ))
        };
        let uncertain_close = || {
            Err(copy_error(vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Timeout,
                "lost destination CLOSE reply",
            )))
        };
        let failed = vfsi_core::OpError::failed(
            rejected(),
            Some(vfsi_core::IoProgress::Write { bytes_written: 3 }),
        );
        for result in [
            finish_copy_cleanup(Err(failed), uncertain_close()),
            finish_copy_cleanup(
                finish_copy_cleanup(Ok(3), Err(copy_error(rejected()))),
                uncertain_close(),
            ),
        ] {
            let error = result.unwrap_err();
            assert_eq!(error.state(), vfsi_core::FailureState::Unknown);
            assert_eq!(
                crate::test_native_code(error.cause()),
                nfsstat4_NFS4ERR_ACCESS
            );
            assert_eq!(
                error.progress(),
                Some(&vfsi_core::IoProgress::Write { bytes_written: 3 })
            );
        }
    }

    #[test]
    fn empty_same_object_copy_is_rejected_before_destination_resize() {
        let source = NfsFh::test_from_bytes(vec![1]);
        let distinct = NfsFh::test_from_bytes(vec![2]);
        let attrs = VfAttrs {
            size: 4,
            returned: AttrMask::SIZE,
            ..Default::default()
        };
        for (offset, requested) in [(0, 0), (5, 1)] {
            let pair = ExtentPair::new("/source", offset, "/destination", 0, Some(requested));
            let length = effective_copy_length(&pair, &attrs).unwrap();
            assert_eq!(length, Some(0));
            let error = should_copy_payload(&source, &source, length).unwrap_err();
            assert_eq!(crate::test_native_code(error.cause()), ERR_INVAL);
            assert!(!should_copy_payload(&source, &distinct, length).unwrap());
        }
    }

    #[test]
    fn admitted_copy_is_failed_when_its_later_phase_was_unsent() {
        let error = vfsi_core::OpError::not_attempted(std::io::Error::from_raw_os_error(libc::EIO));
        let error = copy_failure_after_source_open(error);
        assert_eq!(error.state(), vfsi_core::FailureState::Failed);
        assert_eq!(crate::test_native_code(error.cause()), ERR_IO);
        assert!(error.progress().is_none());
    }

    #[test]
    fn copy_cleanup_combines_prior_and_current_progress_without_losing_uncertainty() {
        let error = copy_after_effect(
            vfsi_core::OpError::unknown(
                vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Nfs(
                    nfsstat4_NFS4ERR_DELAY,
                )),
                Some(vfsi_core::IoProgress::Write { bytes_written: 3 }),
            ),
            4,
        );
        assert_eq!(
            error.progress(),
            Some(&vfsi_core::IoProgress::Write { bytes_written: 7 })
        );
        assert_eq!(error.state(), vfsi_core::FailureState::Unknown);
        assert_eq!(
            vfsi_core::native_status(error.cause()),
            Some(vfsi_core::StatusCode::Nfs(nfsstat4_NFS4ERR_DELAY))
        );
    }

    #[test]
    fn copy_fallback_rejects_zero_progress_write() {
        let mut client = ();
        let mut writes = 0;
        let error = copy_extent_data(
            &mut client,
            0,
            0,
            None,
            |_, _, _| Ok((b"data".to_vec(), false)),
            |_, _, _| {
                writes += 1;
                Ok(0)
            },
        )
        .unwrap_err();

        assert_eq!(crate::test_native_code(error.cause()), ERR_IO);
        assert_eq!(writes, 1);
    }
}

#[cfg(test)]
mod uncached_reply_tests {
    use super::*;

    #[test]
    fn uncertain_copy_stops_dispatch_after_current_batch() {
        use vfsi_core::{FailureState, IoProgress, OpError, StatusCode};

        let pairs: Vec<_> = (0..18)
            .map(|index| {
                ExtentPair::from_os_paths(
                    Path::new("/source"),
                    0,
                    &PathBuf::from(format!("/destination-{index}")),
                    0,
                    Some(12),
                )
            })
            .collect();
        for unknown in [false, true] {
            let cause = if unknown {
                StatusCode::Nfs(nfsstat4_NFS4ERR_RETRY_UNCACHED_REP)
            } else {
                StatusCode::Errno(libc::EACCES as u32)
            };
            let mut dispatched = Vec::new();
            let results = copy_extent_batches(&pairs, 8, |batch| {
                dispatched.push(batch.len());
                (0..batch.len())
                    .map(|index| {
                        if dispatched.len() != 1 || index != 2 {
                            return Ok(12);
                        }
                        let error = vfsi_core::internal::errors::from_status(cause);
                        let progress = Some(IoProgress::Write { bytes_written: 5 });
                        Err(if unknown {
                            OpError::unknown(error, progress)
                        } else {
                            OpError::failed(error, progress)
                        })
                    })
                    .collect()
            });

            assert_eq!(results.len(), pairs.len());
            let error = results[2].as_ref().unwrap_err();
            assert_eq!(
                error.progress(),
                Some(&IoProgress::Write { bytes_written: 5 })
            );
            assert_eq!(vfsi_core::native_status(error.cause()), Some(cause));
            assert_eq!(
                error.state(),
                if unknown {
                    FailureState::Unknown
                } else {
                    FailureState::Failed
                }
            );
            for slot in [0, 1, 3, 4, 5, 6, 7] {
                assert_eq!(*results[slot].as_ref().unwrap(), 12);
            }

            if unknown {
                assert_eq!(dispatched, [8]);
                for result in &results[8..] {
                    let skipped = result.as_ref().unwrap_err();
                    assert_eq!(skipped.state(), FailureState::NotAttempted);
                    assert_eq!(skipped.progress(), None);
                    assert_eq!(vfsi_core::native_status(skipped.cause()), Some(cause));
                }
            } else {
                assert_eq!(dispatched, [8, 8, 2]);
                assert!(
                    results[8..]
                        .iter()
                        .all(|result| result.as_ref().is_ok_and(|count| *count == 12))
                );
            }
        }
    }

    #[test]
    fn lost_cached_copy_reply_is_unknown_and_cannot_fall_back() {
        let result = Err(copy_error(vfsi_core::internal::errors::from_status(
            vfsi_core::StatusCode::Nfs(nfsstat4_NFS4ERR_RETRY_UNCACHED_REP),
        )));
        let error = result.as_ref().unwrap_err();
        assert_eq!(error.state(), vfsi_core::FailureState::Unknown);
        assert_eq!(
            vfsi_core::native_status(error.cause()),
            Some(vfsi_core::StatusCode::Nfs(
                nfsstat4_NFS4ERR_RETRY_UNCACHED_REP
            ))
        );
        assert!(!copy_rejection_allows_fallback(&result, 0));
    }
}

#[cfg(all(test, feature = "test-faults", feature = "server-copy"))]
mod copy_metadata_recovery_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use vfsi_core::internal::faults::FaultInjector;

    struct RejectMetadataOnce {
        calls: AtomicUsize,
        fail_on: usize,
    }

    impl FaultInjector for RejectMetadataOnce {
        fn check(&self, point: &OpenFaultPoint) -> IoResult<()> {
            if matches!(point, OpenFaultPoint::BeforeGetattrDispatch)
                && self.calls.fetch_add(1, Ordering::Relaxed) == self.fail_on
            {
                return Err(vfsi_core::internal::errors::from_status(
                    vfsi_core::StatusCode::Nfs(nfsstat4_NFS4ERR_BADSESSION),
                ));
            }
            Ok(())
        }
    }

    fn copy_after_metadata_recovery(aliases: bool) {
        let server = std::env::var("VFSI_NFS_SERVER").expect("requires an NFS 4.2 COPY fixture");
        let name = format!("copy-metadata-recovery-{}-{aliases}", std::process::id());
        let mut fs = NfsVecFs::connect_with_options(
            &server,
            NfsConnectOptions {
                minorversion: Some(2),
                client_owner: Some(name.as_bytes().to_vec()),
                ..Default::default()
            },
        )
        .unwrap();
        let root = PathBuf::from(format!("/git/{name}"));
        fs.ensure_dir_impl(&root, 0o755).unwrap();
        let source = root.join("source");
        let file = fs
            .open_raw_impl(&source, libc::O_CREAT | libc::O_TRUNC | libc::O_RDWR, 0o600)
            .unwrap();
        fs.write_raw_impl(&file, 0, b"payload").unwrap();
        fs.close_impl(&file).unwrap();
        let targets: Vec<_> = (0..if aliases { 2 } else { 1 })
            .map(|index| root.join(format!("target-{index}")))
            .collect();
        let pairs: Vec<_> = targets
            .iter()
            .map(|target| ExtentPair::from_os_paths(&source, 0, target, 0, Some(7)))
            .collect();
        let injector = Arc::new(RejectMetadataOnce {
            calls: AtomicUsize::new(0),
            fail_on: usize::from(aliases),
        });
        fs.set_fault_injector(injector.clone());
        let outcomes = fs.vcopy_data_nfs(&pairs).unwrap();
        let enabled = fs.server_copy_enabled();
        let stats = fs.server_copy_stats();
        let handles = fs.open_files.len();
        let contents: Vec<_> = targets
            .iter()
            .map(|target| {
                fs.read_file_impl(&FileOperand::from_os_path(target), 16)
                    .unwrap()
            })
            .collect();
        fs.remove_impl(&root, true).unwrap();

        assert!(
            injector.calls.load(Ordering::Relaxed) > injector.fail_on + 1,
            "the rejected metadata query must recover and retry"
        );
        assert!(outcomes.iter().all(Result::is_ok), "{outcomes:?}");
        assert!(enabled, "metadata recovery must not disable server COPY");
        assert_eq!(stats.fallbacks, 0);
        assert_eq!(stats.operations, pairs.len() as u64);
        assert_eq!(stats.requests, if aliases { 2 } else { 1 });
        assert_eq!(handles, 0, "all admitted owners must close after recovery");
        assert!(contents.iter().all(|data| data == b"payload"));
    }

    #[test]
    #[ignore = "requires live NFSv4.2 server COPY"]
    fn independent_copy_metadata_recovery_refreshes_stateids() {
        copy_after_metadata_recovery(false);
    }

    #[test]
    #[ignore = "requires live NFSv4.2 server COPY"]
    fn aliased_copy_metadata_recovery_refreshes_later_pair_stateids() {
        copy_after_metadata_recovery(true);
    }
}
