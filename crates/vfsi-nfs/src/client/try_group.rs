//! Optional metadata and whole-file read groups. Only the first chunk resolves a name.
use super::*;
use std::path::PathBuf;
use vfsi_core::{FailureState, IoProgress, OpError, OpResult, StatusCode, internal::errors};

type GroupRows = Vec<Option<OpResult<Vec<u8>>>>;

fn failure(status: u32) -> std::io::Error {
    errors::from_status(StatusCode::Nfs(status))
}

fn invalid() -> OpError {
    OpError::unknown(errors::invalid_reply("malformed TRY_GROUP result"), None)
}

fn after_read(error: OpError, data: Vec<u8>, eof: bool) -> OpError {
    let progress = Some(IoProgress::Read(vfsi_core::api::ReadOutput::owned(
        0, data, eof,
    )));
    if error.state() == FailureState::Unknown {
        OpError::unknown(error.into_cause(), progress)
    } else {
        OpError::failed(error.into_cause(), progress)
    }
}

fn metadata_result(
    reply: &CompoundRes,
    index: usize,
    recipe: u32,
    last: u32,
    attrs: &[u32],
) -> OpResult<ReturnedAttrs> {
    // SAFETY: the caller passes an outer success in a validated group wave.
    let g = unsafe { reply.op(index).nfs_resop4_u.optry_group };
    if g.version != VNFS_TRY_GROUP_V2 || g.recipe != recipe || !(1..=last).contains(&g.step) {
        return Err(invalid());
    }
    if g.inner != 0 {
        return Err(OpError::failed(failure(g.inner), None));
    }
    if g.step != last {
        return Err(invalid());
    }
    for (i, word) in g.returned.map.iter().enumerate() {
        let mut remaining = *word;
        while remaining != 0 {
            if !attrs.contains(&(i as u32 * 32 + remaining.trailing_zeros())) {
                return Err(invalid());
            }
            remaining &= remaining - 1;
        }
    }
    let len = g.payload.attrlist4_len as usize;
    let bytes = if len == 0 {
        Vec::new()
    } else {
        // SAFETY: validated v2 success owns the counted opaque until reply drop.
        unsafe { std::slice::from_raw_parts(g.payload.attrlist4_val.cast::<u8>(), len) }.to_vec()
    };
    Ok((g.returned, bytes))
}

impl NfsClient {
    pub(crate) fn probe_try_group(&mut self) -> RpcResult<bool> {
        if self.minorversion() != 2 || self.session.max_cached_reply < 256 {
            return Ok(false);
        }
        let mut c = Compound::new();
        c.tag(b"vnfs.try.v1");
        c.try_group(&[], &[], 0);
        let res = self.call_compound(&mut c)?;
        if res.nops() != 2 || res.status() != 0 {
            return Ok(false);
        }
        // SAFETY: call_compound validated the successful TRY_GROUP discriminant.
        let g = unsafe { res.op(1).nfs_resop4_u.optry_group };
        if !(g.version == VNFS_TRY_GROUP_V1
            && g.step == 0
            && g.inner == 0
            && g.cleanup == 0
            && g.retained.nfs_fh4_len == 0
            && g.state.seqid == 0
            && g.state.other == [0; 12]
            && g.read.data.data_len == 0
            && g.read.eof == 0)
        {
            return Ok(false);
        }
        // A v1 peer decodes the same empty envelope and rejects its version.
        let mut c = Compound::new();
        c.tag(b"vnfs.try.v2");
        c.metadata_group(&[], 0, &[]);
        let res = self.call_compound(&mut c)?;
        if res.nops() == 2 && res.op_status(1) == nfsstat4_NFS4ERR_NOTSUPP {
            self.metadata_groups = false;
            return Ok(true);
        }
        if res.nops() != 2 || res.status() != 0 {
            return Ok(false);
        }
        // SAFETY: successful TRY_GROUP validated by call_compound.
        let g = unsafe { res.op(1).nfs_resop4_u.optry_group };
        self.metadata_groups =
            g.version == VNFS_TRY_GROUP_V2 && g.step == 0 && g.inner == 0 && g.recipe == 0;
        Ok(self.metadata_groups)
    }

    pub(crate) fn metadata_groups(&self) -> bool {
        self.metadata_groups
    }

    // Empty slots use ordinary resolution. Handles, unrepresentable names and
    // paths over the negotiated budget never enter a group.
    pub(crate) fn try_metadata(
        &mut self,
        ops: &[PathGetattrOp],
        recipe: u32,
        rejected: &mut MetadataRejections,
    ) -> Vec<Option<OpResult<ReturnedAttrs>>> {
        rejected.0.clear();
        let mut slots: Vec<_> = (0..ops.len()).map(|_| None).collect();
        if !self.metadata_groups {
            return slots;
        }
        // These paths start at PUTROOTFH. V2 encodes that root with zero
        // bytes, avoiding a repeated opaque filehandle on every sibling.
        let overhead = 20
            + if recipe == nfs_opnum4_NFS4_OP_GETATTR {
                16
            } else {
                0
            };
        let request = self.max_request_arg_bytes().saturating_sub(128);
        let limit = self.max_ops.saturating_sub(1).min(
            self.session
                .max_cached_reply
                .min(self.max_response_bytes)
                .saturating_sub(256)
                / (44 + VNFS_TRY_META_MAX as usize),
        );
        if limit == 0 {
            return slots;
        }
        let mut next = 0;
        while next < ops.len() {
            let mut c = Compound::new();
            c.tag(b"trymeta");
            let mut left = request;
            let mut wave = Vec::new();
            while next < ops.len() && wave.len() < limit {
                let index = next;
                let op = &ops[index];
                next += 1;
                let FileRef::Path(path) = &op.file else {
                    continue;
                };
                let name = path.strip_prefix(b"/").unwrap_or(path);
                if name.is_empty() || name.len() > 4096 || name.contains(&0) {
                    continue;
                }
                let mut depth = 0;
                if name.split(|&b| b == b'/').any(|part| {
                    depth += 1;
                    part.is_empty() || part == b"." || part == b".." || depth > 29
                }) {
                    continue;
                }
                let size = overhead + name.len().next_multiple_of(4);
                if size > request {
                    continue;
                }
                if size > left {
                    next = index;
                    break;
                }
                left -= size;
                c.metadata_group(name, recipe, &op.attrs);
                wave.push((index, depth + 2));
            }
            if wave.is_empty() {
                break;
            }
            let before = self.dispatch_count;
            let reply = match self.call_compound_with_safety(&mut c, RequestSafety::ReadOnly) {
                Ok(reply) => reply,
                Err(e) => {
                    // Local session and size checks can reject an entire wave
                    // before any of its operations reach the transport.
                    let submitted: Vec<_> = if self.dispatch_count == before {
                        Vec::new()
                    } else {
                        wave.iter().map(|&(index, _)| (index, 0, 0)).collect()
                    };
                    return completion::finish_slots(slots, &submitted, errors::from_rpc(e))
                        .into_iter()
                        .map(Some)
                        .collect();
                }
            };
            for (i, (index, last)) in wave.into_iter().enumerate() {
                if i + 1 >= reply.nops() || reply.op_status(i + 1) != 0 {
                    let status = reply.status();
                    // finish_slots propagates the same status to every pending
                    // input, including skipped paths and later waves.
                    rejected.0.extend(slots.iter().map(Option::is_none));
                    if i + 1 < reply.nops() {
                        slots[index] = Some(Err(OpError::failed(failure(status), None)));
                    }
                    return completion::finish_slots(slots, &[], failure(status))
                        .into_iter()
                        .map(Some)
                        .collect();
                }
                slots[index] = Some(metadata_result(
                    &reply,
                    i + 1,
                    recipe,
                    last,
                    &ops[index].attrs,
                ));
            }
        }
        slots
    }

    // None requests ordinary resolution for links or a path that cannot fit.
    // An outer error is retryable only before any group has been executed.
    pub(crate) fn try_read_files(
        &mut self,
        paths: &[PathBuf],
        mut remaining: usize,
    ) -> std::io::Result<(GroupRows, usize)> {
        let mut results = Vec::with_capacity(paths.len());
        // Local fallback placeholders do not mean a group reached the server.
        let mut dispatched = false;
        let limit = self
            .session
            .max_cached_reply
            .min(self.read_compound_bytes())
            .saturating_sub(256);
        while results.len() < paths.len() {
            let rest = &paths[results.len()..];
            // Only pre-dispatch failure may trigger recovery of the entire call.
            // Never reconnect and repeat a wave whose reply might have been lost.
            if let Err(error) = self
                .ensure_usable()
                .and_then(|()| self.drain_deferred_path_closes())
            {
                let cause = errors::from_rpc(error);
                if !dispatched {
                    return Err(cause);
                }
                results.extend(
                    errors::fanout(cause, rest.len()).map(|e| Some(Err(OpError::not_attempted(e)))),
                );
                break;
            }
            let mut request = self.max_request_arg_bytes().saturating_sub(128);
            let mut c = Compound::new();
            c.tag(b"tryread");
            let (capacity, count) = crate::planner::try_group_window(
                rest.len(),
                self.max_ops,
                limit,
                self.read_per_op_bytes(),
                remaining,
            );
            for path in rest.iter().take(capacity) {
                let name = path.as_os_str().as_encoded_bytes();
                let size = 20
                    + self.root.as_bytes().len().next_multiple_of(4)
                    + name.len().next_multiple_of(4);
                if size > request {
                    break;
                }
                request -= size;
                c.try_group(self.root.as_bytes(), name, count);
            }
            let n = c.op_count();
            if n == 0 {
                results.push(None);
                continue;
            }
            let reply = match self.call_compound(&mut c) {
                Ok(reply) => reply,
                Err(error) => {
                    let cause = errors::from_rpc(error);
                    results.extend(errors::fanout(cause, rest.len()).enumerate().map(|(i, e)| {
                        Some(Err(if i < n {
                            OpError::unknown(e, None)
                        } else {
                            OpError::not_attempted(e)
                        }))
                    }));
                    break;
                }
            };
            if !dispatched && reply.nops() <= 1 && reply.status() != 0 {
                return Err(failure(reply.status()));
            }
            dispatched = true;
            let mut owners = Vec::new();
            for (index, path) in rest.iter().take(n).enumerate() {
                let i = index + 1;
                if i >= reply.nops() || reply.op_status(i) != 0 {
                    let status = reply.status();
                    // The outer rejection guarantees this group never opened.
                    // Releasing at least one earlier owner guarantees progress.
                    if status == nfsstat4_NFS4ERR_RESOURCE && !owners.is_empty() {
                        break;
                    }
                    results.extend((index..rest.len()).map(|j| {
                        Some(Err(if j == index && i < reply.nops() {
                            OpError::failed(failure(status), None)
                        } else {
                            OpError::not_attempted(failure(status))
                        }))
                    }));
                    break;
                }
                // SAFETY: matching opcode and outer success were checked above.
                let g = unsafe { reply.op(i).nfs_resop4_u.optry_group };
                let last = path.components().count() as u32 + 3;
                let mut retained = None;
                let result = self.group_result(&g, last, count, &mut remaining, &mut retained);
                if let Some(close) = retained {
                    owners.push((results.len(), close));
                }
                results.push(result);
            }
            drop(reply);
            if !owners.is_empty() {
                self.finish_group_reads(owners, &mut results, &mut remaining);
            }
        }
        Ok((results, remaining))
    }

    fn group_result(
        &mut self,
        g: &TRY_GROUP4res,
        last: u32,
        count: u32,
        remaining: &mut usize,
        owner: &mut Option<CloseOp>,
    ) -> Option<OpResult<Vec<u8>>> {
        let len = g.read.data.data_len;
        let retained = g.retained.nfs_fh4_len != 0;
        let eof = g.read.eof != 0;
        let close_failed = g.step == last && g.cleanup != 0 && g.cleanup == g.inner;
        if g.version != VNFS_TRY_GROUP_V1
            || !(1..=last).contains(&g.step)
            || len > count
            || (g.cleanup != 0 && g.step < last - 1)
            || (g.step == last && g.cleanup != 0 && g.cleanup != g.inner)
            || (g.inner == 0 && (g.step != last || g.cleanup != 0 || retained == eof))
            || (close_failed && (retained || !eof))
            || (g.inner != 0 && !close_failed && (retained || len != 0 || eof))
            || (!retained && (g.state.seqid != 0 || g.state.other != [0; 12]))
            || (retained && (g.state.other == [0; 12] || g.retained.nfs_fh4_len > NFS4_FHSIZE))
        {
            self.quarantine_open_identity();
            return Some(Err(invalid()));
        }
        if g.inner != 0 && !close_failed {
            if g.inner == nfsstat4_NFS4ERR_SYMLINK && g.step <= last - 2 {
                return None;
            }
            let mut cause = failure(g.inner);
            if g.cleanup != 0 && g.step != last {
                cause = errors::append_message(
                    cause,
                    format!(
                        "TRY_GROUP cleanup also failed with NFS status {}",
                        g.cleanup
                    ),
                );
            }
            return Some(Err(OpError::failed(cause, None)));
        }
        let data = if len == 0 {
            Vec::new()
        } else {
            // SAFETY: The successful XDR decoder owns len bytes through this call.
            unsafe { std::slice::from_raw_parts(g.read.data.data_val.cast::<u8>(), len as usize) }
                .to_vec()
        };
        if retained {
            // SAFETY: The validated, nonempty counted handle lives in the reply.
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    g.retained.nfs_fh4_val.cast::<u8>(),
                    g.retained.nfs_fh4_len as usize,
                )
            };
            let fh = NfsFh::from_copy_handle(bytes).expect("validated fh");
            *owner = Some(CloseOp {
                fh,
                stateid: g.state,
            });
            if data.is_empty() {
                return Some(Err(invalid()));
            }
        }
        if data.len() > *remaining {
            return Some(Err(OpError::failed(errors::file_too_large(), None)));
        }
        *remaining -= data.len();
        if close_failed {
            return Some(Err(after_read(
                OpError::failed(failure(g.inner), None),
                data,
                true,
            )));
        }
        Some(Ok(data))
    }

    // Keep continuations on the exact OPEN state returned by the group. Batch
    // both reads and cleanup, including owners whose read hit the byte limit.
    fn finish_group_reads(
        &mut self,
        owners: Vec<(usize, CloseOp)>,
        rows: &mut [Option<OpResult<Vec<u8>>>],
        remaining: &mut usize,
    ) {
        let mut active: Vec<_> = (0..owners.len())
            .filter(|&index| matches!(rows[owners[index].0], Some(Ok(_))))
            .collect();
        while !active.is_empty() {
            // Each request needs at least a byte. With no budget left, allow
            // just one EOF probe and leave the other owners in queue order.
            let mut next = active.split_off(active.len().min((*remaining).max(1)));
            // Amortize a continuation over the negotiated reply window. Keep
            // 64 KiB requests for wide vectors, which readv splits as needed.
            let share =
                (self.read_compound_bytes().saturating_sub(128) / active.len()).saturating_sub(128);
            let window = self
                .read_per_op_bytes()
                .min(share.max(64 * 1024))
                .min((*remaining / active.len()).max(1));
            let mut requests = Vec::with_capacity(active.len());
            for &index in &active {
                let (i, open) = &owners[index];
                let Some(Ok(data)) = &rows[*i] else {
                    unreachable!()
                };
                requests.push(ReadOp {
                    fh: open.fh.clone(),
                    stateid: open.stateid,
                    offset: data.len() as u64,
                    count: window as u32,
                });
            }
            // Append while the reply is live instead of allocating a second
            // buffer for each chunk. The callback index is local to requests.
            let replies = self.readv_decode(&requests, |local, chunk, eof| {
                let Some(Ok(data)) = &mut rows[owners[active[local]].0] else {
                    unreachable!()
                };
                Ok(append_chunk(data, chunk, eof, remaining))
            });
            let replies = vfsi_core::internal::vec_result_slots(replies, active.len());
            for (index, reply) in active.into_iter().zip(replies) {
                match reply.and_then(std::convert::identity) {
                    Ok(true) => (),
                    Ok(false) => next.push(index),
                    Err(error) => {
                        let row = &mut rows[owners[index].0];
                        let Some(Ok(data)) = row else { unreachable!() };
                        *row = Some(Err(after_read(error, std::mem::take(data), false)));
                    }
                }
            }
            active = next;
        }
        let (indices, closes): (Vec<_>, Vec<_>) = owners.into_iter().unzip();
        let replies =
            vfsi_core::internal::vec_result_slots(self.close_descriptors(&closes), closes.len());
        for ((index, close), reply) in indices.into_iter().zip(closes).zip(replies) {
            if let Err(error) = reply {
                if error.state() != FailureState::Failed
                    || !matches!(vfsi_core::native_status(error.cause()),Some(StatusCode::Nfs(status)) if is_terminal_close_status(status))
                {
                    self.deferred_path_closes.push(close);
                }
                if let Some(Ok(data)) = &mut rows[index] {
                    rows[index] = Some(Err(after_read(error, std::mem::take(data), true)));
                } else if error.state() == FailureState::Unknown
                    && let Some(Err(read)) = rows[index].take()
                {
                    let (cause, _, progress) = read.into_parts();
                    rows[index] = Some(Err(OpError::unknown(cause, progress)));
                }
            }
        }
    }
}

fn append_chunk(
    data: &mut Vec<u8>,
    chunk: &[u8],
    eof: bool,
    remaining: &mut usize,
) -> OpResult<bool> {
    if chunk.is_empty() && !eof {
        return Err(invalid());
    }
    if chunk.len() > *remaining {
        return Err(OpError::failed(errors::file_too_large(), None));
    }
    data.try_reserve(chunk.len())
        .map_err(|_| OpError::failed(std::io::ErrorKind::OutOfMemory.into(), None))?;
    data.extend_from_slice(chunk);
    *remaining -= chunk.len();
    Ok(eof)
}
