//! The dependency's reader hides its handle, so it cannot anchor fallback
//! reparse probes. Retain one handle for enumeration, identity and name queries;
//! directory entry codecs and session-scoped close remain in smb2.
//! A fresh read-only open can recover a dead session once. Enumeration never
//! replays: reject a cursor whose connection generation or session has changed.
use super::*;
use futures_util::FutureExt;
use smb2::msg::directory_info::parse_entries;
use smb2::msg::query_directory::{
    FileInformationClass, QueryDirectoryFlags, QueryDirectoryRequest, QueryDirectoryResponse,
};

pub(super) struct DirectoryReader {
    connection: Connection,
    tree: Arc<ShareSession>,
    runtime: tokio::runtime::Handle,
    file_id: Option<FileId>,
    class: FileInformationClass,
    restart: bool,
    buffer_len: u32,
    names_supported: bool,
}

impl DirectoryReader {
    pub(super) fn open(
        fs: &mut SmbVecFs,
        path: &str,
        index_numbers: bool,
    ) -> vfsi_core::OpResult<Self> {
        let mut request = fs
            .open_request(path, libc::O_RDONLY | libc::O_DIRECTORY)
            .map_err(vfsi_core::OpError::not_attempted)?;
        request.create_options = 1; // FILE_DIRECTORY_FILE; preserve ordinary root following.
        let mut retried = false;
        let (connection, frame) = loop {
            let connection = fs.client.connection_mut().clone();
            match fs.runtime.block_on(connection.execute(
                Command::Create,
                &request,
                Some(fs.tree.tree_id),
            )) {
                Ok(frame) => break (connection, frame),
                Err(error) if !retried && fs.can_recover_path_read(&error) => {
                    // FILE_OPEN has not mutated the namespace, and no
                    // enumeration has started.
                    fs.reconnect_share()
                        .map_err(|cause| wire_failure(cause, None))?;
                    retried = true;
                }
                Err(error) => {
                    let error = request_wire_error(error, Some(0));
                    return Err(if retried {
                        after_prior_dispatch(error)
                    } else {
                        error
                    });
                }
            }
        };
        let opened = fs
            .decode_create_or_retire(&frame, 0)
            .map_err(|cause| wire_failure(cause, None))?;
        Ok(Self {
            buffer_len: connection
                .params()
                .map_or(65536, |p| p.max_transact_size.min(65536)),
            connection,
            tree: fs.tree.clone(),
            runtime: fs.runtime.handle().clone(),
            file_id: Some(opened.file_id),
            class: if index_numbers {
                FileInformationClass::FileIdBothDirectoryInformation
            } else {
                FileInformationClass::FileBothDirectoryInformation
            },
            restart: true,
            names_supported: true,
        })
    }

    pub(super) fn file_id(&self) -> VfResult<FileId> {
        if !self.tree.is_current() {
            return Err(vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Other,
                "SMB directory cursor session was invalidated",
            ));
        }
        self.file_id
            .ok_or_else(|| std::io::Error::from_raw_os_error((ERR_EBADF) as i32))
    }

    pub(super) async fn current_path(
        &mut self,
        fallback: &Path,
    ) -> vfsi_core::OpResult<(PathBuf, u64)> {
        let wire = |cause| wire_failure(cause, None);
        let file_id = self.file_id().map_err(vfsi_core::OpError::not_attempted)?;
        // Put the mandatory identity query first so an unsupported name class
        // cannot cascade into it. Older servers can use the saved spelling
        // only while the caller verifies that it still names this identity.
        let requests = [
            QueryInfoRequest {
                info_type: smb2::msg::query_info::InfoType::File,
                file_info_class: 6, // FileInternalInformation.
                output_buffer_length: 8,
                additional_information: 0,
                flags: 0,
                file_id,
                input_buffer: Vec::new(),
            },
            QueryInfoRequest {
                info_type: smb2::msg::query_info::InfoType::File,
                file_info_class: 48, // FileNormalizedNameInformation: share-relative.
                output_buffer_length: self.buffer_len,
                additional_information: 0,
                flags: 0,
                file_id,
                input_buffer: Vec::new(),
            },
        ];
        let count = if self.names_supported { 2 } else { 1 };
        let operations: Vec<_> = requests[..count]
            .iter()
            .map(|request| CompoundOp {
                command: Command::QueryInfo,
                body: request,
                tree_id: Some(self.tree.tree_id),
                credit_charge: CreditCharge(1),
            })
            .collect();
        let frames = self
            .connection
            .execute_compound(&operations)
            .await
            .map_err(|error| request_wire_error(error, Some(0)))?;
        let frames = collect_compound(frames, count).map_err(wire)?;
        require_status(&frames[0], Command::QueryInfo, 0).map_err(wire)?;
        let identity = QueryInfoResponse::unpack(&mut ReadCursor::new(&frames[0].body))
            .map_err(|error| wire(smb_error(error, 0)))?;
        let identity = u64::from_le_bytes(
            identity
                .output_buffer
                .get(..8)
                .ok_or_else(|| {
                    wire(vfsi_core::internal::errors::invalid_reply(
                        "short SMB directory identity",
                    ))
                })?
                .try_into()
                .expect("identity length checked"),
        );
        let path = if self.names_supported {
            let frame = &frames[1];
            require_command(frame, Command::QueryInfo, 0).map_err(wire)?;
            if matches!(
                frame.header.status,
                NtStatus::INVALID_INFO_CLASS
                    | NtStatus::NOT_SUPPORTED
                    | NtStatus::INVALID_PARAMETER
            ) {
                self.names_supported = false;
                fallback.to_path_buf()
            } else {
                require_status(frame, Command::QueryInfo, 0).map_err(wire)?;
                let response = QueryInfoResponse::unpack(&mut ReadCursor::new(&frame.body))
                    .map_err(|error| wire(smb_error(error, 0)))?;
                directory_name(&response.output_buffer).map_err(wire)?
            }
        } else {
            fallback.to_path_buf()
        };
        Ok((path, identity))
    }

    pub(super) async fn close(&mut self) -> vfsi_core::OpResult<()> {
        if let Some(owner) = self.take_close_owner() {
            Self::close_owner(owner).await?;
        }
        Ok(())
    }

    fn take_close_owner(&mut self) -> Option<DeferredClose> {
        self.file_id
            .take()
            .map(|file_id| DeferredClose::new(self.tree.clone(), CloseState::Ready(file_id)))
    }

    async fn close_owner(mut owner: DeferredClose) -> vfsi_core::OpResult<()> {
        owner.attempt().await.inspect_err(|_| {
            owner.tree.retain_directory_close(owner.state);
        })
    }

    pub(super) async fn next_batch(
        &mut self,
        mut dispatched: bool,
    ) -> vfsi_core::OpResult<Option<Vec<DirectoryEntry>>> {
        let wire = |cause| wire_failure(cause, None);
        loop {
            let request = QueryDirectoryRequest {
                file_information_class: self.class,
                flags: QueryDirectoryFlags(if self.restart {
                    QueryDirectoryFlags::RESTART_SCANS
                } else {
                    0
                }),
                file_index: 0,
                file_id: self.file_id().map_err(|cause| {
                    if dispatched {
                        vfsi_core::OpError::failed(cause, None)
                    } else {
                        vfsi_core::OpError::not_attempted(cause)
                    }
                })?,
                output_buffer_length: self.buffer_len,
                file_name: "*".to_owned(),
            };
            let frame = self
                .connection
                .execute(Command::QueryDirectory, &request, Some(self.tree.tree_id))
                .await
                .map_err(|error| directory_query_error(error, dispatched))?;
            match directory_query_reply(&frame, self.restart, self.class).map_err(wire)? {
                DirectoryQueryReply::Exhausted => {
                    // Keep the handle for final-page metadata probes. The caller
                    // closes it after projection (or Drop closes it on failure).
                    return Ok(None);
                }
                DirectoryQueryReply::RetryWithoutFileIds => {
                    self.class = FileInformationClass::FileBothDirectoryInformation;
                    dispatched = true;
                    continue;
                }
                DirectoryQueryReply::Data => {}
            }
            let response = QueryDirectoryResponse::unpack(&mut ReadCursor::new(&frame.body))
                .map_err(|error| wire(smb_error(error, 0)))?;
            let raw = parse_entries(self.class, &response.output_buffer)
                .map_err(|error| wire(smb_error(error, 0)))?;
            if raw.is_empty() {
                return Err(wire(vfsi_core::internal::errors::invalid_reply(
                    "SMB directory page made no progress",
                )));
            }
            self.restart = false;
            return Ok(Some(
                raw.into_iter()
                    .map(|raw| {
                        let mut entry = DirectoryEntry::default();
                        entry.name = smb2::name::decode_name(&raw.file_name).into_owned();
                        entry.size = raw.end_of_file;
                        entry.attributes =
                            smb2::types::flags::FileAttributes::new(raw.file_attributes);
                        entry.is_directory = entry.attributes.is_directory();
                        entry.created = raw.creation_time;
                        entry.modified = raw.last_write_time;
                        entry.changed = raw.change_time;
                        entry.index_number = raw.file_id.filter(|&id| id != 0);
                        entry
                    })
                    .collect(),
            ));
        }
    }
}

impl Drop for DirectoryReader {
    fn drop(&mut self) {
        if let Some(owner) = self.take_close_owner() {
            let mut close = Box::pin(async move {
                let _ = Self::close_owner(owner).await;
            });
            // Queue CLOSE before the owner's next request when credits permit,
            // without blocking Drop. Keep the same future if it must wait.
            let _entered = self.runtime.enter();
            if close.as_mut().now_or_never().is_none() {
                self.runtime.spawn(close);
            }
        }
    }
}

fn directory_query_error(error: SmbError, dispatched: bool) -> vfsi_core::OpError {
    let error = request_wire_error(error, Some(0));
    if dispatched {
        after_prior_dispatch(error)
    } else {
        error
    }
}

enum DirectoryQueryReply {
    Exhausted,
    RetryWithoutFileIds,
    Data,
}

fn directory_query_reply(
    frame: &smb2::client::Frame,
    first_query: bool,
    class: FileInformationClass,
) -> VfResult<DirectoryQueryReply> {
    require_command(frame, Command::QueryDirectory, 0)?;
    match frame.header.status {
        NtStatus::NO_MORE_FILES => Ok(DirectoryQueryReply::Exhausted),
        // MS-FSA §2.1.5.6.3 reports no wildcard matches on the first
        // QUERY_DIRECTORY this way, after CREATE has already opened the directory.
        NtStatus::NO_SUCH_FILE if first_query => Ok(DirectoryQueryReply::Exhausted),
        NtStatus::INVALID_INFO_CLASS | NtStatus::NOT_SUPPORTED | NtStatus::INVALID_PARAMETER
            if first_query && class == FileInformationClass::FileIdBothDirectoryInformation =>
        {
            Ok(DirectoryQueryReply::RetryWithoutFileIds)
        }
        _ => {
            require_status(frame, Command::QueryDirectory, 0)?;
            Ok(DirectoryQueryReply::Data)
        }
    }
}

fn directory_name(bytes: &[u8]) -> VfResult<PathBuf> {
    let invalid =
        || vfsi_core::internal::errors::invalid_reply("invalid SMB normalized directory name");
    let length = u32::from_le_bytes(
        bytes
            .get(..4)
            .ok_or_else(invalid)?
            .try_into()
            .expect("checked name header"),
    ) as usize;
    let raw = bytes
        .get(4..)
        .and_then(|bytes| bytes.get(..length))
        .ok_or_else(invalid)?;
    let (pairs, trailing) = raw.as_chunks::<2>();
    if !trailing.is_empty() {
        return Err(invalid());
    }
    let units: Vec<_> = pairs.iter().copied().map(u16::from_le_bytes).collect();
    let wire = String::from_utf16(&units).map_err(|_| invalid())?;
    let relative = wire.strip_prefix('\\').unwrap_or(&wire);
    if relative.contains(['\0', '/'])
        || (!relative.is_empty()
            && relative
                .split('\\')
                .any(|p| p.is_empty() || matches!(p, "." | "..")))
    {
        return Err(invalid());
    }
    Ok(PathBuf::from(smb2::name::decode_path(relative)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_query_credit_starvation_allows_later_pages() {
        use vfsi_core::FailureState;
        use vfsi_sync::backend::helpers::collect_directory_page_outcomes;

        let starved = || SmbError::CreditStarvation {
            needed: 1,
            available: 0,
            waited: Duration::from_millis(1),
        };
        let dirs = [Path::new("/starved"), Path::new("/buffered")];
        for (dispatched, expected) in [
            (false, FailureState::NotAttempted),
            (true, FailureState::Failed),
        ] {
            let outcomes = collect_directory_page_outcomes(&dirs, vec![None, None], 1, |dir, _| {
                if dir == dirs[0] {
                    return Err(directory_query_error(starved(), dispatched));
                }
                Ok((vec![VfAttrs::default()], None))
            })
            .unwrap();
            let error = outcomes[0].as_ref().err().expect("credit failure");
            assert_eq!(error.state(), expected);
            assert!(vfsi_core::transport_kind(error.cause()).is_some());
            assert_eq!(outcomes[1].as_ref().unwrap().0.len(), 1);
        }
    }

    #[test]
    fn no_such_file_is_eof_only_for_the_first_directory_query() {
        let mut frame = smb2::client::Frame {
            header: smb2::msg::header::Header::new_request(Command::QueryDirectory),
            body: Vec::new(),
            raw: Vec::new(),
        };
        let class = FileInformationClass::FileBothDirectoryInformation;
        frame.header.status = NtStatus::NO_SUCH_FILE;
        assert!(matches!(
            directory_query_reply(&frame, true, class),
            Ok(DirectoryQueryReply::Exhausted)
        ));
        let error = directory_query_reply(&frame, false, class).err().unwrap();
        assert_eq!(
            vfsi_core::native_status(&error),
            Some(vfsi_core::StatusCode::Smb(NtStatus::NO_SUCH_FILE.0))
        );
        frame.header.command = Command::Create;
        let error = directory_query_reply(&frame, true, class).err().unwrap();
        assert_eq!(
            vfsi_core::transport_kind(&error),
            Some(vfsi_core::TransportKind::InvalidReply)
        );
    }

    /// Runs in SMB CI with a required live fixture. Tear down only this
    /// client's real transport; no server restart or timing-based proxy needed.
    #[test]
    fn live_directory_open_recovers_without_replaying_retained_cursors() {
        let (server, share) = match (
            std::env::var("VFSI_SMB_SERVER"),
            std::env::var("VFSI_SMB_SHARE"),
        ) {
            (Ok(server), Ok(share)) => (server, share),
            _ => {
                assert_ne!(
                    std::env::var("VFSI_SMB_REQUIRED").as_deref(),
                    Ok("1"),
                    "live SMB directory recovery requires server and share"
                );
                eprintln!("skipping SMB integration test: VFSI_SMB_SERVER/SHARE not set");
                return;
            }
        };
        let username = std::env::var("VFSI_SMB_USERNAME").unwrap_or_default();
        let password = std::env::var("VFSI_SMB_PASSWORD").unwrap_or_default();
        let domain = std::env::var("VFSI_SMB_DOMAIN").unwrap_or_default();
        for auto_reconnect in [true, false] {
            let mut fs = SmbVecFs::connect_with_options(
                &server,
                &share,
                &username,
                &password,
                &domain,
                SmbConnectOptions::default().with_auto_reconnect(auto_reconnect),
            )
            .unwrap();
            let generation = fs.client.connection().generation();
            let missing = format!(
                "vfsi-missing-directory-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            );
            let error = DirectoryReader::open(&mut fs, &missing, false)
                .err()
                .expect("a semantic open failure must not be retried");
            assert_eq!(error.state(), vfsi_core::FailureState::Failed);
            assert_eq!(error.cause().kind(), std::io::ErrorKind::NotFound);
            assert_eq!(fs.client.connection().generation(), generation);

            let mut retained = DirectoryReader::open(&mut fs, "", false).unwrap();
            fs.client.connection().mark_dead();
            assert!(fs.client.is_disconnected());
            let fresh = DirectoryReader::open(&mut fs, "", false);
            if auto_reconnect {
                let mut fresh = fresh.expect("a fresh directory open must reconnect");
                assert_eq!(fs.client.connection().generation(), generation + 1);
                fs.runtime.block_on(fresh.next_batch(false)).unwrap();
                fs.runtime.block_on(fresh.close()).unwrap();
            } else {
                let error = fresh.err().expect("reconnect is disabled");
                assert!(vfsi_core::transport_kind(error.cause()).is_some());
                assert_eq!(fs.client.connection().generation(), generation);
                assert!(fs.client.is_disconnected());
            }
            let error = fs.runtime.block_on(retained.next_batch(false)).unwrap_err();
            assert!(vfsi_core::transport_kind(error.cause()).is_some());
            assert_eq!(error.state(), vfsi_core::FailureState::NotAttempted);
            if auto_reconnect {
                assert!(
                    error.to_string().contains("session was invalidated"),
                    "{error}"
                );
                let root = Path::new("/");
                let stale = DirPageCursor::new(SmbDirectoryCursor {
                    reader: retained,
                    buffered: VecDeque::from([{
                        let mut entry = DirectoryEntry::default();
                        entry.name = "valid-entry".into();
                        entry
                    }]),
                    directory: fs.abs_path(root),
                    probe_files: false,
                });
                let results = fs
                    .vlistdir_pages_impl(
                        &[root, root],
                        AttrMask::MODE,
                        vec![Some(stale), None],
                        1,
                        1,
                        true,
                    )
                    .unwrap();
                assert_eq!(results.len(), 2);
                let error = results[0].as_ref().err().expect("stale cursor");
                assert_eq!(error.state(), vfsi_core::FailureState::NotAttempted);
                assert!(vfsi_core::transport_kind(error.cause()).is_some());
                assert!(results[1].is_ok());
            }
        }
    }

    #[test]
    fn normalized_names_preserve_mapping_and_reject_malformed_or_escaping_replies() {
        let reply = |text: &str| {
            let bytes: Vec<_> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
            [(bytes.len() as u32).to_le_bytes().as_slice(), &bytes].concat()
        };
        assert_eq!(
            directory_name(&reply(r"\parent\moved")).unwrap(),
            Path::new("parent/moved")
        );
        assert_eq!(directory_name(&reply("")).unwrap(), Path::new(""));
        for text in [r"\..\outside", r"parent\\child", "a/b", "bad\0name"] {
            assert!(directory_name(&reply(text)).is_err(), "{text:?}");
        }
        for bytes in [vec![], vec![1, 0, 0, 0, 1], vec![8, 0, 0, 0, 1, 0]] {
            assert!(directory_name(&bytes).is_err());
        }
    }
}
