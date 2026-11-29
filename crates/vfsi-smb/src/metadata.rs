use super::*;

pub(super) async fn query_size_on(
    connection: &Connection,
    tree_id: TreeId,
    file_id: FileId,
) -> OpResult<u64> {
    use smb2::msg::query_info::{InfoType, QueryInfoRequest, QueryInfoResponse};
    let request = QueryInfoRequest {
        info_type: InfoType::File,
        file_info_class: 5,
        output_buffer_length: 24,
        additional_information: 0,
        flags: 0,
        file_id,
        input_buffer: Vec::new(),
    };
    let frame = connection
        .execute(Command::QueryInfo, &request, Some(tree_id))
        .await
        .map_err(|error| request_wire_error(error, Some(0)))?;
    let decoded = (|| {
        require_status(&frame, Command::QueryInfo, 0)?;
        let response = QueryInfoResponse::unpack(&mut ReadCursor::new(&frame.body))
            .map_err(|error| smb_error(error, 0))?;
        let size = response.output_buffer.get(8..16).ok_or_else(|| {
            vfsi_core::internal::errors::invalid_reply("short SMB FileStandardInformation response")
        })?;
        Ok(u64::from_le_bytes(
            size.try_into().expect("size field length"),
        ))
    })();
    decoded.map_err(|cause| wire_failure(cause, None))
}

impl SmbVecFs {
    pub(super) fn query_size_outcome(&mut self, file_id: FileId) -> OpResult<u64> {
        #[cfg(feature = "test-faults")]
        self.inject_open_fault(OpenFaultPoint::BeforeSizeQuery)
            .map_err(OpError::not_attempted)?;
        self.runtime.block_on(query_size_on(
            self.client.connection(),
            self.tree.tree_id,
            file_id,
        ))
    }

    /// Query the retained object, never its possibly stale saved pathname.
    pub(super) fn query_handle_info(
        &mut self,
        file_id: FileId,
    ) -> VfResult<smb2::client::FileInfo> {
        let requests =
            [(FILE_BASIC_INFORMATION, 40), (5, 24)].map(|(class, length)| QueryInfoRequest {
                info_type: smb2::msg::query_info::InfoType::File,
                file_info_class: class,
                output_buffer_length: length,
                additional_information: 0,
                flags: 0,
                file_id,
                input_buffer: Vec::new(),
            });
        let operations = requests.each_ref().map(|request| CompoundOp {
            command: Command::QueryInfo,
            body: request,
            tree_id: Some(self.tree.tree_id),
            credit_charge: CreditCharge(1),
        });
        let responses = self
            .runtime
            .block_on(self.client.connection_mut().execute_compound(&operations))
            .map_err(|error| smb_error(error, 0))?;
        let responses = collect_compound(responses, operations.len())?;
        for response in &responses {
            require_status(response, Command::QueryInfo, 0)?;
        }
        let basic = QueryInfoResponse::unpack(&mut ReadCursor::new(&responses[0].body))
            .map_err(|error| smb_error(error, 0))?;
        let standard = QueryInfoResponse::unpack(&mut ReadCursor::new(&responses[1].body))
            .map_err(|error| smb_error(error, 0))?;
        handle_info(&basic.output_buffer, &standard.output_buffer)
    }

    pub(super) fn file_end_of_file(size: u64) -> VfResult<i64> {
        // MS-FSCC FILE_END_OF_FILE_INFORMATION accepts only nonnegative signed offsets.
        i64::try_from(size).map_err(|_| std::io::Error::from_raw_os_error(libc::EOVERFLOW))
    }

    pub(super) fn set_size_outcome(
        &mut self,
        file_id: FileId,
        size: u64,
        index: usize,
    ) -> OpResult<()> {
        let size = Self::file_end_of_file(size).map_err(OpError::not_attempted)?;
        let request = SetInfoRequest {
            info_type: InfoType::File,
            file_info_class: FILE_END_OF_FILE_INFORMATION,
            additional_information: 0,
            file_id,
            buffer: size.to_le_bytes().to_vec(),
        };
        self.execute_set_info(&request, index)?;
        #[cfg(feature = "test-faults")]
        self.inject_open_fault(OpenFaultPoint::AfterSmbSetSize)
            .map_err(|cause| wire_failure(cause, None))?;
        Ok(())
    }

    pub(super) fn filetime_value(seconds: i64, nanoseconds: u32) -> VfResult<u64> {
        if nanoseconds >= 1_000_000_000 {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        const WINDOWS_EPOCH_SECONDS: i128 = 11_644_473_600;
        let ticks = (i128::from(seconds) + WINDOWS_EPOCH_SECONDS)
            .checked_mul(10_000_000)
            .and_then(|value| value.checked_add(i128::from(nanoseconds / 100)))
            // FileBasicInformation timestamps are signed. Zero and the
            // negative values select update policies rather than a date.
            .filter(|value| (1..=i128::from(i64::MAX)).contains(value))
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        Ok(ticks as u64)
    }

    pub(super) fn set_times_handle(
        &mut self,
        file_id: FileId,
        atime: u64,
        mtime: u64,
        index: usize,
    ) -> OpResult<()> {
        let mut buffer = Vec::with_capacity(40);
        buffer.extend_from_slice(&0u64.to_le_bytes()); // creation: unchanged
        buffer.extend_from_slice(&atime.to_le_bytes());
        buffer.extend_from_slice(&mtime.to_le_bytes());
        buffer.extend_from_slice(&0u64.to_le_bytes()); // change: unchanged
        buffer.extend_from_slice(&0u32.to_le_bytes()); // attributes: unchanged
        buffer.extend_from_slice(&0u32.to_le_bytes()); // reserved
        let request = SetInfoRequest {
            info_type: InfoType::File,
            file_info_class: FILE_BASIC_INFORMATION,
            additional_information: 0,
            file_id,
            buffer,
        };
        self.execute_set_info(&request, index)
    }

    fn execute_set_info(&mut self, request: &SetInfoRequest, index: usize) -> OpResult<()> {
        #[cfg(feature = "test-faults")]
        self.inject_open_fault(OpenFaultPoint::BeforeSmbSetInfo { index })
            .map_err(OpError::not_attempted)?;
        let tree_id = self.tree.tree_id;
        let frame = self
            .runtime
            .block_on(self.client.connection_mut().execute(
                Command::SetInfo,
                request,
                Some(tree_id),
            ))
            .map_err(|error| request_wire_error(error, Some(index)))?;
        require_status(&frame, Command::SetInfo, index).map_err(|cause| wire_failure(cause, None))
    }

    pub(super) fn set_times_path(
        &mut self,
        path: &str,
        atime: u64,
        mtime: u64,
        index: usize,
    ) -> OpResult<()> {
        let mut request = self
            .open_request(path, libc::O_RDONLY)
            .map_err(OpError::not_attempted)?;
        // FILE_OPEN accepts either file type and follows the final link.
        request.create_options = 0;
        request.desired_access = FileAccessMask::new(
            FileAccessMask::FILE_READ_ATTRIBUTES
                | FileAccessMask::FILE_WRITE_ATTRIBUTES
                | FileAccessMask::SYNCHRONIZE,
        );
        let mut retried = false;
        let frame = loop {
            let result = self.runtime.block_on(self.client.connection_mut().execute(
                Command::Create,
                &request,
                Some(self.tree.tree_id),
            ));
            match result {
                Ok(frame) => break frame,
                Err(error) if !retried && self.can_recover_path_read(&error) => {
                    // Preserve path-stat recovery without replaying SET_INFO.
                    self.reconnect_share()
                        .map_err(|cause| wire_failure(cause, None))?;
                    retried = true;
                }
                Err(error) => {
                    let error = request_wire_error(error, Some(index));
                    return Err(if retried {
                        after_prior_dispatch(error)
                    } else {
                        error
                    });
                }
            }
        };
        let response = self
            .decode_create_or_retire(&frame, index)
            .map_err(|cause| wire_failure(cause, None))?;
        let result = self.set_times_handle(response.file_id, atime, mtime, index);
        self.finish_temporary_update(response.file_id, result)
    }

    pub(super) fn with_temporary_write_handle(
        &mut self,
        path: &str,
        update: impl FnOnce(&mut Self, FileId) -> OpResult<()>,
    ) -> OpResult<()> {
        let file_id = self.open_response_outcome(path, libc::O_WRONLY)?.file_id;
        let result = update(self, file_id);
        self.finish_temporary_update(file_id, result)
    }

    fn finish_temporary_update(&mut self, file_id: FileId, result: OpResult<()>) -> OpResult<()> {
        let close = self.close_temporary_handle_outcome(file_id);
        match result {
            Ok(()) => close.map_err(after_prior_dispatch),
            Err(error) => Err(merge_cleanup_failure(error, close)),
        }
    }

    pub(super) fn client_stat(&mut self, path: &str) -> VfResult<smb2::client::FileInfo> {
        self.client_stat_with_recovery(path, &mut connection::PathReadRecovery::default())
    }

    pub(super) fn client_stat_with_recovery(
        &mut self,
        path: &str,
        recovery: &mut connection::PathReadRecovery,
    ) -> VfResult<smb2::client::FileInfo> {
        let mut connection = self.client.connection().clone();
        let info = match self.runtime.block_on(self.tree.stat(&mut connection, path)) {
            Err(error) if self.can_recover_path_read(&error) => {
                recovery.reattach(self)?;
                let mut connection = self.client.connection().clone();
                self.runtime.block_on(self.tree.stat(&mut connection, path))
            }
            result => result,
        };
        self.follow_stat_link(path, info.map_err(|error| smb_error(error, 0))?)
    }

    pub(super) fn follow_stat_link(
        &mut self,
        path: &str,
        info: smb2::client::FileInfo,
    ) -> VfResult<smb2::client::FileInfo> {
        if info.attributes.0 & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
            return Ok(info);
        }
        // The SMB client's stat can describe the final link. Our followed metadata
        // contract needs its target instead. Only links pay for this fallback;
        // ordinary files retain the concurrent, single-compound fast path.
        let mut request = self.open_request(path, libc::O_RDONLY)?;
        request.desired_access =
            FileAccessMask::new(FileAccessMask::FILE_READ_ATTRIBUTES | FileAccessMask::SYNCHRONIZE);
        request.create_options = 0; // Follow links, accepting files or directories.
        let frame = self
            .runtime
            .block_on(self.client.connection_mut().execute(
                Command::Create,
                &request,
                Some(self.tree.tree_id),
            ))
            .map_err(|error| smb_error(error, 0))?;
        let opened = self.decode_create_or_retire(&frame, 0)?;
        let result = self.query_handle_info(opened.file_id);
        let close = self.close_temporary_handle(opened.file_id);
        result.and_then(|info| close.map(|()| info))
    }

    pub(super) fn fill_attrs(a: &mut VfAttrs, info: &smb2::client::FileInfo) {
        a.ftype = if info.is_directory {
            VfType::Directory
        } else {
            VfType::Regular
        };
        a.returned = AttrMask::empty();
        if a.masks.contains(AttrMask::MODE) {
            a.mode = if info.is_directory {
                libc::S_IFDIR | 0o777
            } else {
                libc::S_IFREG | 0o666
            };
            a.returned.insert(AttrMask::MODE);
        }
        if a.masks.contains(AttrMask::SIZE) {
            a.size = info.size;
            a.returned.insert(AttrMask::SIZE);
        }
        if a.masks.contains(AttrMask::ATIME) {
            (a.atime_sec, a.atime_nsec) = filetime_parts(info.accessed);
            a.returned.insert(AttrMask::ATIME);
        }
        if a.masks.contains(AttrMask::MTIME) {
            (a.mtime_sec, a.mtime_nsec) = filetime_parts(info.modified);
            a.returned.insert(AttrMask::MTIME);
        }
        // Only the portable fields projected above are reported here. Other
        // returned bits remain clear instead of inventing values.
    }
}
