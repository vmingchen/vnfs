use super::*;
use std::time::Instant;
use vfsi_core::internal::errors::{from_shared, shared_source};

pub(super) struct ShareReattachFailure {
    share_name: String,
    when: Instant,
    cause: Arc<std::io::Error>,
}

/// Share a failed tree reattachment across one vector of path reads.
/// A successful reattachment leaves later, independent recovery possible.
#[derive(Default)]
pub(super) struct PathReadRecovery {
    failed_reattachment: Option<Arc<std::io::Error>>,
}

impl PathReadRecovery {
    pub(super) fn reattach(&mut self, backend: &mut SmbVecFs) -> IoResult<()> {
        if let Some(cause) = &self.failed_reattachment {
            return Err(from_shared(cause));
        }
        backend.reconnect_share().map_err(|cause| {
            let cause = shared_source(cause);
            let error = from_shared(&cause);
            self.failed_reattachment = Some(cause);
            error
        })
    }
}

impl SmbVecFs {
    /// Whether server-side copy was enabled for this connection.
    pub fn server_copy_enabled(&self) -> bool {
        self.server_copy_enabled
    }

    /// Connect to an SMB share using NTLM credentials (or guest access when
    /// `username` and `password` are empty).
    ///
    /// In async applications, create, use and drop the [`SmbVecFs`] in a blocking worker.
    pub fn connect(
        server: &str,
        share: &str,
        username: &str,
        password: &str,
        domain: &str,
    ) -> IoResult<Self> {
        Self::connect_with_options(
            server,
            share,
            username,
            password,
            domain,
            SmbConnectOptions::default(),
        )
    }

    /// Connect with explicit setup and per-request deadlines.
    ///
    /// DFS shares are rejected with `Unsupported`; referral following is disabled.
    ///
    /// In async applications, create, use and drop the [`SmbVecFs`] in a blocking worker.
    pub fn connect_with_options(
        server: &str,
        share: &str,
        username: &str,
        password: &str,
        domain: &str,
        options: SmbConnectOptions,
    ) -> IoResult<Self> {
        if server.is_empty() || share.is_empty() {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        if options.connect_timeout.is_zero() || options.request_timeout.is_zero() {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        let runtime = smb_runtime()?;
        let config = ClientConfig {
            addr: normalize_server(server),
            timeout: options.connect_timeout,
            response_timeout: Some(options.request_timeout),
            username: username.to_owned(),
            password: password.to_owned(),
            domain: domain.to_owned(),
            auto_reconnect: options.auto_reconnect(),
            compression: options.compression(),
            one_frame_small_writes: false,
            require_encryption: false,
            // Custom compounds are bound to the primary connection. Never let
            // the dependency redirect a tree to an untracked DFS connection.
            dfs_enabled: false,
            dfs_target_policy: smb2::client::DfsTargetPolicy::SameServerOnly,
            dfs_target_overrides: HashMap::new(),
            connect_options: None,
            previous_session_id: None,
        };
        // `smb2` performs TCP connect, negotiate, and session setup in one
        // future. Give TCP its full connect budget plus one request budget for
        // the protocol handshake; ordinary requests use request_timeout alone.
        let setup_timeout = options
            .connect_timeout
            .saturating_add(options.request_timeout);
        // Construct the timeout while the runtime is entered. Creating a
        // Tokio timer before `Runtime::block_on` panics because no reactor is
        // active yet.
        let mut client = runtime
            .block_on(async {
                tokio::time::timeout(setup_timeout, SmbClient::connect(config)).await
            })
            .map_err(|_| {
                vfsi_core::internal::errors::transport(
                    vfsi_core::TransportKind::Timeout,
                    "SMB session setup timed out",
                )
            })?
            .map_err(smb_error)?;
        client
            .connection_mut()
            .set_response_timeout(Some(options.request_timeout));
        client
            .connection_mut()
            .set_send_timeout(Some(options.request_timeout));
        client
            .connection_mut()
            .set_credit_wait_timeout(options.request_timeout);
        let tree = runtime
            .block_on(async {
                tokio::time::timeout(options.request_timeout, client.connect_share(share)).await
            })
            .map_err(|_| {
                vfsi_core::internal::errors::transport(
                    vfsi_core::TransportKind::Timeout,
                    "SMB share connection timed out",
                )
            })?
            .map_err(smb_error)?;
        check_share_routing(tree.is_dfs || tree.dfs_origin.is_some(), share)?;
        let tree = Arc::new(ShareSession::new(tree, client.connection().clone()));
        Ok(Self {
            runtime,
            client,
            tree,
            last_share_reattach_failure: None,
            cwd: PathBuf::new(),
            next_fd: 0,
            open_files: HashMap::new(),
            close_receipts: HashSet::new(),
            deferred_closes: Vec::new(),
            server_copy_enabled: cfg!(feature = "server-copy"),
            disconnected: false,
            #[cfg(feature = "test-faults")]
            fault_injector: None,
            #[cfg(feature = "test-faults")]
            last_writev_was_concurrent: false,
        })
    }

    pub(super) fn path_read_reconnect_enabled(&self) -> bool {
        self.client.config().auto_reconnect && self.client.connection().can_reconnect()
    }

    pub(super) fn can_recover_path_read(&self, error: &SmbError) -> bool {
        self.path_read_reconnect_enabled()
            && matches!(
                error,
                SmbError::Disconnected
                    | SmbError::ServerUnresponsive { .. }
                    | SmbError::HandleInvalidated { .. }
            )
    }

    pub(super) fn reconnect_share(&mut self) -> IoResult<()> {
        // The SDK cools down failed session revival. Successful revival
        // followed by failed TREE_CONNECT needs the same protection across
        // separate OPEN cohorts and directory pages on this backend.
        let cooldown = self.client.connection().reconnect_policy().failure_cooldown;
        if let Some(failure) = &self.last_share_reattach_failure
            && failure.share_name == self.tree.share_name
            && failure.when.elapsed() < cooldown
        {
            return Err(from_shared(&failure.cause));
        }
        self.last_share_reattach_failure = None;
        if self.client.is_disconnected()
            && let Err(error) = self.runtime.block_on(self.client.reconnect())
        {
            self.client.connection().mark_dead();
            return Err(smb_error(error));
        }
        let tree = self
            .runtime
            .block_on(self.client.connect_share(&self.tree.share_name))
            .map_err(smb_error)
            .and_then(|tree| {
                check_share_routing(tree.is_dfs || tree.dfs_origin.is_some(), &tree.share_name)?;
                Ok(tree)
            });
        match tree {
            Ok(tree) => {
                self.tree = Arc::new(ShareSession::new(tree, self.client.connection().clone()));
                Ok(())
            }
            Err(error) => {
                // A revived transport without a usable tree must not accept
                // requests carrying IDs from the old session.
                self.client.connection().mark_dead();
                let cause = shared_source(error);
                let error = from_shared(&cause);
                self.last_share_reattach_failure = Some(ShareReattachFailure {
                    share_name: self.tree.share_name.clone(),
                    when: Instant::now(),
                    cause,
                });
                Err(error)
            }
        }
    }

    /// Close every open handle and disconnect the share, reporting failures.
    ///
    /// `Drop` performs the same cleanup on a best-effort basis when callers do
    /// not need the result.
    pub fn shutdown(mut self) -> IoResult<()> {
        self.shutdown_inner()
    }

    pub(super) fn shutdown_inner(&mut self) -> IoResult<()> {
        if self.disconnected {
            return Ok(());
        }
        self.close_receipts.clear();
        let mut owners = self.take_cleanup_owners();
        owners.extend(
            self.open_files
                .drain()
                .map(|(_, open)| DeferredClose::new(open.tree, CloseState::Ready(open.file_id))),
        );
        let mut trees = vec![self.tree.clone()];
        for owner in &owners {
            if owner.tree.is_current() && !trees.iter().any(|tree| tree.same_tree(&owner.tree)) {
                trees.push(owner.tree.clone());
            }
        }
        let jobs = owners
            .iter_mut()
            .enumerate()
            .filter(|(_, owner)| owner.can_attempt())
            .map(|(index, owner)| async move { (index, owner.attempt().await) });
        let close_result = self
            .runtime
            .block_on(join_all(jobs))
            .into_iter()
            .find_map(|(_index, result)| result.err().map(|error| error.into_cause()))
            .map_or(Ok(()), Err);
        // Already attempted CLOSEs are never submitted again. Disconnecting
        // each original live tree releases its remaining session-owned state.
        let disconnect_result = self
            .runtime
            .block_on(join_all(trees.iter().map(|tree| tree.disconnect())))
            .into_iter()
            .find_map(Result::err)
            .map_or(Ok(()), Err);
        self.disconnected = true;
        close_result.and(disconnect_result)
    }

    #[cfg(feature = "test-faults")]
    #[doc(hidden)]
    pub fn set_fault_injector(&mut self, injector: Arc<dyn FaultInjector>) {
        self.fault_injector = Some(injector);
    }

    #[cfg(feature = "test-faults")]
    #[doc(hidden)]
    pub fn test_open_handle_count(&self) -> usize {
        self.open_files.len()
    }

    #[cfg(feature = "test-faults")]
    #[doc(hidden)]
    pub fn test_deferred_close_count(&self) -> usize {
        self.deferred_closes.len()
    }

    #[cfg(feature = "test-faults")]
    #[doc(hidden)]
    pub fn test_last_writev_was_concurrent(&self) -> bool {
        self.last_writev_was_concurrent
    }

    #[cfg(feature = "test-faults")]
    pub(super) fn inject_open_fault(&self, point: OpenFaultPoint) -> IoResult<()> {
        self.fault_injector
            .as_ref()
            .map_or(Ok(()), |injector| injector.check(&point))
    }

    /// The dialect negotiated with the server.
    pub fn dialect(&self) -> Dialect {
        self.client
            .params()
            .expect("SMB negotiation completed before SmbVecFs construction")
            .dialect
    }

    pub(super) fn path_string(&self, path: &Path) -> IoResult<String> {
        if path_bytes(path).contains(&0) {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        std::str::from_utf8(path_bytes(path))
            .map(str::to_owned)
            .map_err(|_| std::io::Error::from_raw_os_error(libc::EILSEQ))
    }

    pub(super) fn live_file(&self, fd: Fd) -> IoResult<&SmbOpen> {
        let open = self
            .open_files
            .get(&fd)
            .ok_or_else(|| std::io::Error::from_raw_os_error((ERR_EBADF) as i32))?;
        if !self.tree.owns_live_file(&open.tree) {
            return Err(vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Connection,
                "SMB file handle belongs to an invalidated session or tree",
            ));
        }
        Ok(open)
    }

    pub(super) fn file_path(&self, file: &FileOperand) -> IoResult<PathBuf> {
        match file {
            // A retained handle has no namespace path. Handle operations use
            // live_file to address the original object.
            FileOperand::Fd(fd) => Err(std::io::Error::from_raw_os_error(
                if self.open_files.contains_key(fd) {
                    libc::EINVAL
                } else {
                    ERR_EBADF as i32
                },
            )),
            FileOperand::Saved => Err(std::io::Error::from(std::io::ErrorKind::Unsupported)),
            _ => self.vf_path(file),
        }
    }

    pub(super) fn local_path_string(&self, path: &Path) -> IoResult<String> {
        self.path_string(&self.abs_path(path))
    }

    pub(super) fn insert_open_file(&mut self, open: SmbOpen) -> IoResult<Fd> {
        vfsi_core::insert_fd_unreserved(&mut self.next_fd, &mut self.open_files, open, |fd| {
            self.close_receipts.contains(&fd)
        })
    }

    fn take_cleanup_owners(&mut self) -> Vec<DeferredClose> {
        let mut pending = std::mem::take(&mut self.deferred_closes);
        pending.extend(
            self.tree
                .take_directory_closes()
                .into_iter()
                .map(|state| DeferredClose::new(self.tree.clone(), state)),
        );
        pending
    }

    pub(super) fn drain_deferred_closes(&mut self) -> IoResult<()> {
        let pending = self.take_cleanup_owners();
        let mut first = None;
        for mut owner in pending {
            if !owner.tree.is_current() {
                continue;
            }
            if !owner.can_attempt() {
                self.deferred_closes.push(owner);
                continue;
            }
            if let Err(error) = self.runtime.block_on(owner.attempt()) {
                first.get_or_insert_with(|| error.into_cause());
                self.deferred_closes.push(owner);
            }
        }
        first.map_or(Ok(()), Err)
    }

    pub(super) fn wire_path(&self, path: &str) -> String {
        let encoded = smb2::name::encode_path(path);
        if self.tree.is_dfs {
            format_dfs_wire_path(&self.tree.server, &self.tree.share_name, &encoded)
        } else {
            encoded
        }
    }

    pub(super) fn open_request(&self, path: &str, flags: i32) -> IoResult<CreateRequest> {
        let access_mode = flags & libc::O_ACCMODE;
        let readable = access_mode != libc::O_WRONLY;
        let writable = access_mode != libc::O_RDONLY;
        if flags & libc::O_TRUNC != 0 && !writable {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        let mut access = FileAccessMask::FILE_READ_ATTRIBUTES | FileAccessMask::SYNCHRONIZE;
        if readable {
            access |= FileAccessMask::FILE_READ_DATA;
        }
        if writable {
            access |= FileAccessMask::FILE_WRITE_DATA | FileAccessMask::FILE_WRITE_ATTRIBUTES;
        }
        let create = flags & libc::O_CREAT != 0;
        let exclusive = flags & libc::O_EXCL != 0;
        let truncate = flags & libc::O_TRUNC != 0;
        let create_disposition = match (create, exclusive, truncate) {
            (true, true, _) => CreateDisposition::FileCreate,
            (true, false, true) => CreateDisposition::FileOverwriteIf,
            (true, false, false) => CreateDisposition::FileOpenIf,
            (false, _, true) => CreateDisposition::FileOverwrite,
            (false, _, false) => CreateDisposition::FileOpen,
        };
        let is_dir = flags & libc::O_DIRECTORY != 0;
        Ok(CreateRequest {
            requested_oplock_level: OplockLevel::None,
            impersonation_level: ImpersonationLevel::Impersonation,
            desired_access: FileAccessMask::new(access),
            file_attributes: if is_dir { 0x10 } else { FILE_ATTRIBUTE_NORMAL },
            share_access: ShareAccess(
                ShareAccess::FILE_SHARE_READ
                    | ShareAccess::FILE_SHARE_WRITE
                    | ShareAccess::FILE_SHARE_DELETE,
            ),
            create_disposition,
            create_options: if is_dir {
                FILE_DIRECTORY_FILE
            } else {
                FILE_NON_DIRECTORY_FILE
            },
            name: self.wire_path(path),
            create_contexts: Vec::new(),
        })
    }

    pub(super) fn raw_open(&mut self, path: &str, flags: i32) -> IoResult<(FileId, u64)> {
        let response = self
            .open_response_outcome(path, flags)
            .map_err(OpError::into_cause)?;
        Ok((response.file_id, response.end_of_file))
    }

    pub(super) fn open_response_outcome(
        &mut self,
        path: &str,
        flags: i32,
    ) -> OpResult<CreateResponse> {
        let request = self
            .open_request(path, flags)
            .map_err(OpError::not_attempted)?;
        self.open_request_outcome(request)
    }

    pub(super) fn open_request_outcome(
        &mut self,
        request: CreateRequest,
    ) -> OpResult<CreateResponse> {
        let tree_id = self.tree.tree_id;
        let frame = self
            .runtime
            .block_on(self.client.connection_mut().execute(
                Command::Create,
                &request,
                Some(tree_id),
            ))
            .map_err(request_wire_error)?;
        self.decode_create_or_retire(&frame, 0)
            .map_err(|cause| wire_failure(cause, None))
    }

    pub(super) fn decode_create_or_retire(
        &self,
        frame: &smb2::client::Frame,
        _index: usize,
    ) -> IoResult<CreateResponse> {
        protocol::decode_standalone_create(frame, |body| {
            #[cfg(feature = "test-faults")]
            if self
                .inject_open_fault(OpenFaultPoint::MalformedSmbCreateReply { index: _index })
                .is_err()
            {
                return &[];
            }
            body
        })
        .inspect_err(|error| {
            if vfsi_core::transport_kind(error) == Some(vfsi_core::TransportKind::InvalidReply) {
                // Without a usable FileId, end the socket to release
                // the non-durable opens on this epoch.
                self.tree.retire();
            }
        })
    }

    #[cfg(all(test, feature = "test-faults"))]
    pub(super) fn raw_close(&mut self, file_id: FileId) -> IoResult<()> {
        self.runtime
            .block_on(self.tree.close_file(file_id))
            .map_err(vfsi_core::OpError::into_cause)
    }

    pub(super) fn close_temporary_handle(&mut self, file_id: FileId) -> IoResult<()> {
        self.close_temporary_handle_outcome(file_id)
            .map_err(vfsi_core::OpError::into_cause)
    }

    pub(super) fn close_temporary_handle_outcome(
        &mut self,
        file_id: FileId,
    ) -> vfsi_core::OpResult<()> {
        let mut owner = DeferredClose::new(self.tree.clone(), CloseState::Ready(file_id));
        let result = self.runtime.block_on(owner.attempt());
        if result.is_err() {
            self.deferred_closes.push(owner);
        }
        result
    }

    pub(super) fn flush_outcome(&mut self, file_id: FileId) -> vfsi_core::OpResult<()> {
        #[cfg(feature = "test-faults")]
        self.inject_open_fault(OpenFaultPoint::BeforeSyncDispatch { index: 0 })
            .map_err(vfsi_core::OpError::not_attempted)?;
        let connection = self.client.connection_mut().clone();
        self.runtime
            .block_on(flush_file(connection, self.tree.tree_id, file_id))
    }
}
