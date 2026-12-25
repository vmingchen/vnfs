use super::*;
use vfsi_core::{FailureState, IoProgress, OpError, OpResult};

// QUERY_INFO gives a size snapshot. A short nonempty response before
// that boundary is progress, not by itself evidence of EOF.
pub(super) fn read_eof(offset: u64, requested: usize, received: usize, size: u64) -> bool {
    requested != 0 && (received == 0 || offset + received as u64 >= size)
}

pub(super) async fn read_chunk_on(
    connection: &Connection,
    tree_id: TreeId,
    file_id: FileId,
    offset: u64,
    length: u32,
) -> OpResult<Vec<u8>> {
    let request = ReadRequest {
        padding: 0x50,
        flags: 0,
        length,
        offset,
        file_id,
        minimum_count: 0,
        channel: SMB2_CHANNEL_NONE,
        remaining_bytes: 0,
        read_channel_info: Vec::new(),
    };
    let frame = connection
        .execute_with_credits(
            Command::Read,
            &request,
            Some(tree_id),
            CreditCharge(credit_charge(length as usize)),
        )
        .await
        .map_err(request_wire_error)?;
    decode_read_response(&frame, length as usize).map_err(|cause| wire_failure(cause, None))
}

impl SmbVecFs {
    pub(super) fn raw_read(
        &mut self,
        file_id: FileId,
        offset: u64,
        length: usize,
    ) -> OpResult<Vec<u8>> {
        if length == 0 {
            return Ok(Vec::new());
        }
        if length > isize::MAX as usize {
            return Err(OpError::not_attempted(std::io::Error::from_raw_os_error(
                libc::EFBIG,
            )));
        }
        let length_u64 = u64::try_from(length).map_err(|_| {
            OpError::not_attempted(std::io::Error::from_raw_os_error(libc::EOVERFLOW))
        })?;
        checked_offset(offset, length_u64).map_err(OpError::not_attempted)?;
        let max_read = self
            .client
            .params()
            .map(|params| params.max_read_size as usize)
            .unwrap_or(65_536)
            .max(1);
        let tree_id = self.tree.tree_id;
        // A single response already owns its final payload; move it to the caller.
        let single_chunk = length <= max_read;
        let mut data = if single_chunk {
            Vec::new()
        } else {
            vfsi_core::internal::reserve_read_buffer(length).map_err(OpError::not_attempted)?
        };
        let mut position = offset;
        #[cfg(feature = "test-faults")]
        let mut chunk_index = 0;
        while data.len() < length {
            #[cfg(feature = "test-faults")]
            {
                if let Err(cause) =
                    self.inject_open_fault(OpenFaultPoint::BeforeReadChunk { chunk: chunk_index })
                {
                    return Err(read_error_with_prefix(
                        OpError::not_attempted(cause),
                        offset,
                        data,
                    ));
                }
                chunk_index += 1;
            }
            let chunk = (length - data.len()).min(max_read).min(u32::MAX as usize) as u32;
            let result = self.runtime.block_on(read_chunk_on(
                self.client.connection(),
                tree_id,
                file_id,
                position,
                chunk,
            ));
            let response = match result {
                Ok(response) => response,
                Err(error) => return Err(read_error_with_prefix(error, offset, data)),
            };
            if single_chunk {
                return Ok(response);
            }
            let count = response.len();
            data.extend_from_slice(&response);
            position += count as u64; // whole requested range was preflighted
            if count < chunk as usize {
                break;
            }
        }
        Ok(data)
    }

    pub(super) fn raw_write(
        &mut self,
        file_id: FileId,
        offset: u64,
        data: &[u8],
    ) -> OpResult<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        let length = u64::try_from(data.len()).map_err(|_| {
            OpError::not_attempted(std::io::Error::from_raw_os_error(libc::EOVERFLOW))
        })?;
        checked_offset(offset, length).map_err(OpError::not_attempted)?;
        if self.client.is_disconnected() {
            return Err(OpError::not_attempted(
                vfsi_core::internal::errors::transport(
                    vfsi_core::TransportKind::Connection,
                    "SMB connection is disconnected",
                ),
            ));
        }
        let max_write = self
            .client
            .params()
            .map(|p| p.max_write_size as usize)
            .unwrap_or(65_536)
            .max(1);
        let tree_id = self.tree.tree_id;
        let mut written = 0usize;
        #[cfg(feature = "test-faults")]
        let mut chunk_index = 0usize;
        while written < data.len() {
            #[cfg(feature = "test-faults")]
            if let Err(cause) =
                self.inject_open_fault(OpenFaultPoint::BeforeWriteChunk { chunk: chunk_index })
            {
                return Err(unsent_write_error(cause, written));
            }
            let end = (written + max_write).min(data.len());
            let chunk = &data[written..end];
            let request = WriteRequest {
                data_offset: 0x70,
                offset: offset + written as u64,
                file_id,
                channel: 0,
                remaining_bytes: (data.len() - end).min(u32::MAX as usize) as u32,
                write_channel_info_offset: 0,
                write_channel_info_length: 0,
                flags: SMB2_WRITEFLAG_WRITE_THROUGH,
                data: chunk.to_vec(),
            };
            let frame = self
                .runtime
                .block_on(self.client.connection_mut().execute_with_credits(
                    Command::Write,
                    &request,
                    Some(tree_id),
                    CreditCharge(credit_charge(chunk.len())),
                ))
                .map_err(|error| write_dispatch_error(error, written))?;
            require_status(&frame, Command::Write)
                .map_err(|cause| write_wire_error(cause, written))?;
            #[cfg(feature = "test-faults")]
            self.inject_open_fault(OpenFaultPoint::AfterWriteReply { chunk: chunk_index })
                .map_err(|cause| write_wire_error(cause, written))?;
            let response = WriteResponse::unpack(&mut ReadCursor::new(&frame.body))
                .map_err(|e| write_wire_error(smb_error(e), written))?;
            let count = response.count as usize;
            if count == 0 {
                return Err(OpError::failed(
                    std::io::Error::from_raw_os_error((ERR_IO) as i32),
                    (written != 0).then_some(IoProgress::Write {
                        bytes_written: written,
                    }),
                ));
            }
            if count > chunk.len() {
                return Err(write_wire_error(
                    vfsi_core::internal::errors::invalid_reply(
                        "SMB server reported writing more bytes than requested",
                    ),
                    written,
                ));
            }
            written += count;
            #[cfg(feature = "test-faults")]
            self.inject_open_fault(OpenFaultPoint::AfterWriteChunk { chunk: chunk_index })
                .map_err(|cause| {
                    OpError::failed(
                        cause,
                        Some(IoProgress::Write {
                            bytes_written: written,
                        }),
                    )
                })?;
            #[cfg(feature = "test-faults")]
            {
                chunk_index += 1;
            }
        }
        Ok(written)
    }

    /// Read a range from a path as CREATE + READ + CLOSE in one related
    /// compound. This is the SMB counterpart of a path-based NFSv4 COMPOUND.
    pub(super) fn compound_read_path(
        &mut self,
        path: &str,
        offset: u64,
        length: usize,
    ) -> OpResult<(Vec<u8>, bool)> {
        if length == 0 {
            return Ok((Vec::new(), false));
        }
        checked_offset(offset, length as u64).map_err(OpError::not_attempted)?;
        let max_read = self
            .client
            .params()
            .map(|params| params.max_read_size as usize)
            .unwrap_or(65_536);
        if length > max_read || length > u32::MAX as usize {
            let opened = self.open_response_outcome(path, libc::O_RDONLY)?;
            let file_id = opened.file_id;
            let result = self.raw_read(file_id, offset, length);
            let close = self.close_temporary_handle_outcome(file_id);
            return finish_read_result(result, close, None, offset, length, opened.end_of_file);
        }
        let create = self
            .open_request(path, libc::O_RDONLY)
            .map_err(OpError::not_attempted)?;
        let mut deferred_close = None;
        let result = self.runtime.block_on(concurrent_compound_read_inner(
            self.client.connection_mut().clone(),
            self.tree.clone(),
            create,
            offset,
            length,
            &mut deferred_close,
        ));
        self.deferred_closes
            .extend(deferred_close.map(|state| DeferredClose::new(self.tree.clone(), state)));
        result
    }

    /// Write a range as CREATE + WRITE + FLUSH + CLOSE in one related
    /// compound when it fits the negotiated MaxWriteSize.
    pub(super) fn compound_write_path(
        &mut self,
        path: &str,
        offset: u64,
        data: &[u8],
        creation: bool,
        truncate: bool,
    ) -> OpResult<usize> {
        let flags = libc::O_WRONLY
            | if creation { libc::O_CREAT } else { 0 }
            | if truncate { libc::O_TRUNC } else { 0 };
        self.compound_write_with_flags(path, offset, data, flags, None)
    }

    pub(super) fn compound_write_with_flags(
        &mut self,
        path: &str,
        offset: u64,
        data: &[u8],
        flags: i32,
        create_collision: Option<&mut bool>,
    ) -> OpResult<usize> {
        checked_offset(offset, data.len() as u64).map_err(OpError::not_attempted)?;
        let max_write = self
            .client
            .params()
            .map(|params| params.max_write_size as usize)
            .unwrap_or(65_536);
        if data.is_empty() || data.len() > max_write || data.len() > u32::MAX as usize {
            let opened = self
                .open_response_outcome(path, flags)
                .inspect_err(|error| {
                    if let Some(collision) = create_collision {
                        *collision = vfsi_core::native_status(error.cause())
                            == Some(vfsi_core::StatusCode::Smb(
                                NtStatus::OBJECT_NAME_COLLISION.0,
                            ));
                    }
                })?;
            let file_id = opened.file_id;
            let result = self.raw_write(file_id, offset, data).and_then(|written| {
                self.flush_outcome(file_id)
                    .map(|()| written)
                    .map_err(|error| write_cleanup_error(error, written))
            });
            let close = self.close_temporary_handle_outcome(file_id);
            return finish_write_result(result, close, None);
        }
        let create = self
            .open_request(path, flags)
            .map_err(OpError::not_attempted)?;
        let mut deferred_close = None;
        let result = self.runtime.block_on(concurrent_compound_write_inner(
            self.client.connection_mut().clone(),
            self.tree.clone(),
            create,
            offset,
            data.to_vec(),
            &mut deferred_close,
            create_collision,
        ));
        self.deferred_closes
            .extend(deferred_close.map(|state| DeferredClose::new(self.tree.clone(), state)));
        result
    }

    /// Reconnect only before any bytes are confirmed. A pathname can identify
    /// a replacement object after reconnect, so never append its bytes to an
    /// earlier prefix or replay a completed read whose temporary CLOSE failed.
    fn recover_path_read(
        &mut self,
        path: &str,
        offset: u64,
        length: usize,
        error: OpError,
        recovery: &mut connection::PathReadRecovery,
    ) -> OpResult<(Vec<u8>, bool)> {
        if !self.client.is_disconnected()
            || !self.path_read_reconnect_enabled()
            || !protocol::is_path_read_reconnect_error(error.cause())
            || error.progress().is_some_and(|progress| {
                matches!(progress, IoProgress::Read(read)
                if read.eof() || read.bytes_read() > 0 || read.bytes_read() >= length)
            })
        {
            return Err(error);
        }
        let (_, original_state, progress) = error.into_parts();
        if progress.as_ref().is_some_and(
            |progress| !matches!(progress, IoProgress::Read(read) if read.data().is_some()),
        ) {
            return Err(OpError::unknown(
                vfsi_core::internal::errors::invalid_reply("invalid SMB read progress"),
                None,
            ));
        }
        if let Err(cause) = self.client_stat_with_recovery(path, recovery) {
            return Err(
                if vfsi_core::transport_kind(&cause).is_some()
                    || original_state == FailureState::Unknown
                {
                    OpError::unknown(cause, None)
                } else {
                    OpError::failed(cause, None)
                },
            );
        }
        self.compound_read_path(path, offset, length)
            .map_err(|error| {
                let (cause, state, progress) = error.into_parts();
                match &progress {
                    Some(IoProgress::Read(read)) if read.data().is_some() => {}
                    None => {}
                    _ => {
                        return OpError::unknown(
                            vfsi_core::internal::errors::invalid_reply(
                                "invalid SMB retry progress",
                            ),
                            None,
                        );
                    }
                }
                if state == FailureState::Unknown || original_state == FailureState::Unknown {
                    OpError::unknown(cause, progress)
                } else {
                    OpError::failed(cause, progress)
                }
            })
    }

    #[cfg(all(test, feature = "test-faults"))]
    pub(super) fn read_one(&mut self, op: &ReadOp) -> OpResult<ReadOutput> {
        self.read_one_with_recovery(op, &mut connection::PathReadRecovery::default())
    }

    pub(super) fn read_one_with_recovery(
        &mut self,
        op: &ReadOp,
        recovery: &mut connection::PathReadRecovery,
    ) -> OpResult<ReadOutput> {
        if op.length > isize::MAX as usize {
            return Err(OpError::not_attempted(std::io::Error::from_raw_os_error(
                libc::EFBIG,
            )));
        }
        if let VfOffset::At(offset) = op.offset {
            checked_offset(offset, op.length as u64).map_err(OpError::not_attempted)?;
        }
        let Some(fd) = op.file.fd() else {
            if matches!(op.file, FileOperand::Saved) {
                return Err(OpError::not_attempted(std::io::Error::from(
                    std::io::ErrorKind::Unsupported,
                )));
            }
            let path = self
                .path_string(&self.file_path(&op.file).map_err(OpError::not_attempted)?)
                .map_err(OpError::not_attempted)?;
            let offset = match op.offset {
                VfOffset::At(offset) => offset,
                VfOffset::End => {
                    self.client_stat_with_recovery(&path, recovery)
                        .map_err(|cause| wire_failure(cause, None))?
                        .size
                }
                _ => {
                    return Err(OpError::not_attempted(std::io::Error::from(
                        std::io::ErrorKind::InvalidInput,
                    )));
                }
            };
            let result = match self.compound_read_path(&path, offset, op.length) {
                Ok(data) => Ok(data),
                Err(error) => self.recover_path_read(&path, offset, op.length, error, recovery),
            };
            let (data, eof) = result.map_err(|error| {
                if op.offset == VfOffset::End {
                    after_prior_dispatch(error)
                } else {
                    error
                }
            })?;
            return Ok(ReadOutput {
                file: op.file.clone(),
                offset,
                eof,
                data,
            });
        };
        let open = self.live_file(fd).map_err(OpError::not_attempted)?;
        if !open.readable {
            return Err(OpError::not_attempted(std::io::Error::from_raw_os_error(
                (ERR_EBADF) as i32,
            )));
        }
        let file_id = open.file_id;
        let size = self.query_size_outcome(file_id)?;
        let offset = self
            .resolve_offset(Some(fd), op.offset, size)
            .map_err(|cause| OpError::failed(cause, None))?;
        let result = self
            .raw_read(file_id, offset, op.length)
            .map_err(after_prior_dispatch);
        let count = match &result {
            Ok(data) => data.len(),
            Err(error) => match error.progress() {
                Some(IoProgress::Read(read)) => read.bytes_read(),
                _ => 0,
            },
        };
        let end = offset + count as u64; // raw_read preflights the whole range
        if op.offset == VfOffset::Cur
            && let Some(open) = self.open_files.get_mut(&fd)
        {
            open.cur_offset = end;
        }
        let data = result?;
        let eof = read_eof(offset, op.length, data.len(), size);
        Ok(ReadOutput {
            file: op.file.clone(),
            offset,
            data,
            eof,
        })
    }

    pub(super) fn writable_file(&self, fd: Fd) -> IoResult<&SmbOpen> {
        let open = self.live_file(fd)?;
        if !open.writable {
            return Err(std::io::Error::from_raw_os_error(libc::EBADF));
        }
        Ok(open)
    }

    pub(super) fn prepare_write_path(
        &self,
        file: &FileOperand,
        offset: VfOffset,
    ) -> IoResult<String> {
        let path = self
            .file_path(file)
            .and_then(|path| self.path_string(&path))?;
        if !matches!(offset, VfOffset::At(_) | VfOffset::End) {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        Ok(path)
    }

    pub(super) fn write_one(&mut self, op: WriteOp<&FileOperand, &[u8]>) -> OpResult<WriteOutput> {
        let Some(fd) = op.file().fd() else {
            let path = self
                .prepare_write_path(op.file(), op.offset())
                .map_err(OpError::not_attempted)?;
            let offset = match op.offset() {
                VfOffset::At(offset) => offset,
                VfOffset::End => {
                    self.client_stat(&path)
                        .map_err(|cause| OpError::failed(cause, None))?
                        .size
                }
                _ => unreachable!("prepared WRITE offset"),
            };
            let written = self
                .compound_write_path(&path, offset, op.data(), op.creates(), op.truncates())
                .map_err(|error| {
                    if op.offset() == VfOffset::End {
                        after_prior_dispatch(error)
                    } else {
                        error
                    }
                })?;
            return Ok(WriteOutput {
                file: op.file().clone(),
                offset,
                bytes_written: written,
                stable: true,
            });
        };
        let open = self.writable_file(fd).map_err(OpError::not_attempted)?;
        let (file_id, append) = (open.file_id, open.append);
        let needs_size = append || op.offset() == VfOffset::End;
        let size = if needs_size {
            self.query_size_outcome(file_id).map_err(|error| {
                if error.state() == FailureState::Unknown {
                    // A lost size-query reply cannot conceal a WRITE.
                    OpError::failed(error.into_cause(), None)
                } else {
                    error
                }
            })?
        } else {
            0
        };
        let offset = if append {
            size
        } else {
            self.resolve_offset(Some(fd), op.offset(), size)
                .map_err(|cause| {
                    if needs_size {
                        OpError::failed(cause, None)
                    } else {
                        OpError::not_attempted(cause)
                    }
                })?
        };
        let mut write_result = self.raw_write(file_id, offset, op.data());
        if needs_size {
            write_result = write_result.map_err(after_prior_dispatch);
        }
        let completed = write_result.and_then(|written| {
            self.flush_outcome(file_id)
                .map(|()| written)
                .map_err(|error| {
                    if written == 0 && !needs_size {
                        // With no payload or size query, FLUSH is the first request.
                        error
                    } else {
                        write_cleanup_error(error, written)
                    }
                })
        });
        let confirmed = match &completed {
            Ok(written) => *written,
            Err(error) => match error.progress() {
                Some(IoProgress::Write { bytes_written }) => *bytes_written,
                _ => 0,
            },
        };
        if op.offset() == VfOffset::Cur
            && confirmed != 0
            && let Some(open) = self.open_files.get_mut(&fd)
        {
            open.cur_offset = offset + confirmed as u64;
        }
        let written = completed?;
        Ok(WriteOutput {
            file: op.file().clone(),
            offset,
            bytes_written: written,
            stable: true,
        })
    }

    pub(super) fn resolve_offset(
        &self,
        fd: Option<Fd>,
        offset: VfOffset,
        size: u64,
    ) -> IoResult<u64> {
        match offset {
            VfOffset::At(offset) => Ok(offset),
            VfOffset::End => Ok(size),
            VfOffset::Cur => fd
                .and_then(|fd| self.open_files.get(&fd).map(|open| open.cur_offset))
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput)),
            _ => Err(std::io::Error::from(std::io::ErrorKind::InvalidInput)),
        }
    }
}

#[test]
fn read_eof_distinguishes_short_progress_from_end() {
    assert!(!read_eof(0, 6, 3, 8));
    assert!(read_eof(5, 6, 3, 8));
    assert!(read_eof(5, 3, 3, 8));
    assert!(read_eof(0, 6, 0, 8));
    assert!(!read_eof(8, 0, 0, 8));
}
