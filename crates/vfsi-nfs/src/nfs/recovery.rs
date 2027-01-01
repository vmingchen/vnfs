//! Connection construction, reconnect, recovery, and teardown.

use super::*;

fn retry_reconnect(
    policy: NfsRecoveryPolicy,
    elapsed: impl Fn() -> Duration,
    mut sleep: impl FnMut(Duration),
    mut attempt: impl FnMut() -> IoResult<()>,
) -> IoResult<()> {
    let mut remaining_attempts = policy.reconnect_attempts();
    let mut backoff = policy.initial_backoff;
    loop {
        let Err(error) = attempt() else {
            return Ok(());
        };
        remaining_attempts -= 1;
        let remaining_time = policy.max_elapsed.saturating_sub(elapsed());
        let cannot_reopen = match vfsi_core::native_status(&error) {
            Some(vfsi_core::StatusCode::Errno(errno)) => errno == libc::ESTALE as u32,
            Some(vfsi_core::StatusCode::Nfs(status)) => {
                crate::client::is_unusable_filehandle_status(status)
            }
            _ => false,
        };
        if remaining_attempts == 0 || remaining_time.is_zero() || cannot_reopen {
            return Err(error);
        }
        let delay = backoff.min(policy.max_backoff).min(remaining_time);
        if !delay.is_zero() {
            sleep(delay);
        }
        // Sleeping to the deadline (or an oversleep) must not start a fresh
        // session establishment with its own connection and RPC timeouts.
        if elapsed() >= policy.max_elapsed {
            return Err(error);
        }
        backoff = backoff
            .checked_mul(2)
            .unwrap_or(policy.max_backoff)
            .min(policy.max_backoff);
    }
}

impl Drop for NfsVecFs {
    /// `tc_deinit()`: close every open file so the client has no state left,
    /// allowing the session teardown to destroy the clientid on the server.
    fn drop(&mut self) {
        let _ = self.close_open_descriptors();
    }
}

impl NfsVecFs {
    /// Close all descriptors and explicitly tear down NFS session state.
    /// `Drop` remains a best-effort fallback when this result is not needed.
    pub fn shutdown(mut self) -> IoResult<()> {
        self.deliver_queued_notifications();
        let close_result = self.close_open_descriptors();
        let shutdown_result = self
            .nfs
            .shutdown()
            .map_err(vfsi_core::internal::errors::from_rpc);
        let mut result = close_result.and(shutdown_result);
        if let Some(observer) = &self.observer {
            let event = NfsEvent::Shutdown {
                result: match &mut result {
                    Ok(()) => Ok(()),
                    Err(error) => {
                        let source = vfsi_core::internal::errors::share_in_place(error);
                        Err(vfsi_core::internal::errors::from_shared(&source))
                    }
                },
            };
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                observer.on_event(&event);
            }));
        }
        result
    }

    // These delivery sites own the backend outright and hold no client lock.
    pub(super) fn deliver_queued_notifications(&mut self) {
        for callback in HandleBackend::take_notifications(self) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(callback));
        }
    }

    fn close_open_descriptors(&mut self) -> IoResult<()> {
        if self.open_files.is_empty() && self.deferred_descriptor_closes.is_empty() {
            return Ok(());
        }
        let closes: Vec<crate::client::CloseOp> = self
            .open_files
            .drain()
            .map(|(_, open)| open)
            .chain(self.deferred_descriptor_closes.drain(..))
            .map(|open| crate::client::CloseOp {
                fh: open.fh,
                stateid: open.stateid,
            })
            .collect();
        // These are independent user OPEN owners. A definite item failure
        // must not prevent CLOSE for the proven unexecuted suffix.
        vfsi_core::internal::collect_vec_result(self.nfs.close_descriptors(&closes), closes.len())
            .map(|_| ())
            .map_err(vfsi_core::IndexedError::into_cause)
    }

    pub(super) fn notify(&mut self, event: NfsEvent) {
        if self.observer.is_some() {
            self.pending_events.push(event);
        }
    }

    /// Configure bounded automatic recovery for side-effect-free operations.
    pub fn set_recovery_policy(&mut self, policy: NfsRecoveryPolicy) {
        self.recovery_policy = policy;
    }

    /// Enable or disable automatic recovery of side-effect-free operations.
    pub fn set_auto_reconnect(&mut self, enabled: bool) {
        self.auto_reconnect = enabled;
    }

    /// Connect to the NFS server at `host` and resolve the export root.
    pub fn connect(host: &str) -> IoResult<NfsVecFs> {
        Self::connect_with_timeouts(host, None, Duration::from_secs(10), Duration::from_secs(5))
    }

    /// Connect using an explicit NFS minor version.
    ///
    /// To attempt server-side COPY, select minor version 2 and enable the
    /// `server-copy` Cargo feature. See [`Self::server_copy_enabled`].
    pub fn connect_minor(host: &str, minorversion: u32) -> IoResult<NfsVecFs> {
        Self::connect_with_timeouts(
            host,
            Some(minorversion),
            Duration::from_secs(10),
            Duration::from_secs(5),
        )
    }

    /// Connect with explicit setup and per-RPC timeouts.
    pub fn connect_with_timeouts(
        host: &str,
        minorversion: Option<u32>,
        connect_timeout: Duration,
        request_timeout: Duration,
    ) -> IoResult<NfsVecFs> {
        Self::connect_with_options(
            host,
            NfsConnectOptions {
                minorversion,
                connect_timeout,
                request_timeout,
                ..NfsConnectOptions::default()
            },
        )
    }

    /// Connect using explicit protocol, timeout, and authentication options.
    pub fn connect_with_options(host: &str, options: NfsConnectOptions) -> IoResult<NfsVecFs> {
        options.validate_client_owner(host)?;
        if path_bytes(&options.root).contains(&0) {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let root = OsString::from_vec(normalize_bytes(path_bytes(&options.root))).into();
        let connection = ConnectionConfig {
            telemetry: None,
            host: Box::from(host),
            root,
            minorversion: options.minorversion,
            connect_timeout: options.connect_timeout,
            request_timeout: options.request_timeout,
            authentication: options.authentication,
            client_owner: options.client_owner.map(Vec::into_boxed_slice),
            rename2: options.flags.rename2(),
            try_group: options.flags.try_group(),
            pin_server_owner: options.flags.pin_server_owner(),
            client_verifier: make_verifier(),
        };
        let nfs = Self::connect_client(&connection)?;
        let mut filesystem = Self::from_client(nfs, connection);
        filesystem.recovery_policy = options.recovery_policy;
        filesystem.auto_reconnect = options.flags.auto_reconnect();
        if let Some(bytes) = options.max_compound_bytes {
            filesystem.set_max_compound_bytes(bytes.get());
        }
        // The protocol handshake already resolved the pseudo-root. Only a
        // configured sub-root needs an eager lookup and type check.
        if !filesystem.connection.root.as_os_str().is_empty() {
            let root_attrs = filesystem.stat_impl(Path::new("/"))?;
            if root_attrs.ftype != VfType::Directory {
                return Err(std::io::Error::from_raw_os_error((ERR_NOTDIR) as i32));
            }
        }
        Ok(filesystem)
    }

    /// Resolved mount configuration for new sessions in this namespace.
    /// It pins remote identity/policy and never revisits kernel mount discovery.
    #[cfg(target_os = "linux")]
    pub fn resolved_mount(&self) -> Option<crate::mount::NfsMount> {
        self.mount_source.clone()
    }

    fn connect_client(connection: &ConnectionConfig) -> IoResult<NfsClient> {
        let mut client = match connection.minorversion {
            Some(version) => NfsClient::connect_minor_with_identity(
                &connection.host,
                version,
                connection.connect_timeout,
                connection.request_timeout,
                &connection.authentication,
                connection.client_owner.as_deref(),
                Some(connection.client_verifier),
            ),
            None => NfsClient::connect_with_identity(
                &connection.host,
                connection.connect_timeout,
                connection.request_timeout,
                &connection.authentication,
                connection.client_owner.as_deref(),
                Some(connection.client_verifier),
            ),
        }
        .map_err(vfsi_core::internal::errors::from_rpc)?;
        client.set_telemetry(connection.telemetry.clone());
        if connection.try_group
            && !client
                .probe_try_group()
                .map_err(vfsi_core::internal::errors::from_rpc)?
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "server does not support experimental NFSv4.2 TRY_GROUP",
            ));
        }
        if connection.rename2
            && !client
                .probe_rename2()
                .map_err(vfsi_core::internal::errors::from_rpc)?
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "server does not support experimental NFSv4.2 RENAME2",
            ));
        }
        Ok(client)
    }

    fn from_client(nfs: NfsClient, connection: ConnectionConfig) -> NfsVecFs {
        let server_copy_enabled = cfg!(feature = "server-copy") && nfs.minorversion() >= 2;
        // `cwd` is namespace-relative (the `/`-rooted application namespace),
        // not the server path; `server_path` adds `connection.root`.
        let cwd = PathBuf::new();
        NfsVecFs {
            nfs,
            connection,
            recovery_policy: NfsRecoveryPolicy::default(),
            auto_reconnect: true,
            recovery_in_progress: false,
            cwd,
            next_fd: 0,
            #[cfg(all(feature = "cache", target_os = "linux"))]
            cache: None,
            open_files: std::collections::HashMap::new(),
            open_object_ids: std::collections::HashMap::new(),
            object_refs_are_same_fh: false,
            open_dirs: std::collections::HashMap::new(),
            dir_owner: NEXT_DIR_OWNER.fetch_add(1, Ordering::Relaxed),
            deferred_descriptor_closes: Vec::new(),
            server_copy_enabled,
            server_copy_stats: NfsServerCopyStats::default(),
            merged_mode: MergedIoMode::Full,
            configured_max_compound_bytes: 0,
            read_only: false,
            reject_symlinks: false,
            #[cfg(target_os = "linux")]
            mount_source: None,
            observer: None,
            pending_events: Vec::new(),
            #[cfg(feature = "test-faults")]
            fault_injector: None,
            #[cfg(feature = "test-faults")]
            short_read_once: None,
            #[cfg(feature = "test-faults")]
            short_write_once: None,
        }
    }

    pub(super) fn needs_recovery(error: &std::io::Error) -> bool {
        matches!(
            vfsi_core::transport_kind(error),
            Some(
                vfsi_core::TransportKind::Timeout
                    | vfsi_core::TransportKind::Connection
                    | vfsi_core::TransportKind::Other
            )
        ) || matches!(
            vfsi_core::native_status(error),
            Some(vfsi_core::StatusCode::Nfs(
                nfsstat4_NFS4ERR_EXPIRED
                    | nfsstat4_NFS4ERR_GRACE
                    | nfsstat4_NFS4ERR_STALE_CLIENTID
                    | nfsstat4_NFS4ERR_STALE_STATEID
                    | nfsstat4_NFS4ERR_BAD_STATEID
                    | nfsstat4_NFS4ERR_BADSESSION
                    | nfsstat4_NFS4ERR_DEADSESSION
            ))
        )
    }

    fn reconnect_once(&mut self) -> IoResult<()> {
        if let Some(metrics) = &self.connection.telemetry {
            metrics.reconnect_attempt();
        }
        #[cfg(target_os = "linux")]
        if let Some(mount) = &self.mount_source {
            mount.check_credentials()?;
        }
        let snapshots: Vec<(i32, ReopenFile, u64, NfsFh)> = self
            .open_files
            .iter()
            .map(|(&fd, open)| {
                open.reopen
                    .clone()
                    .map(|reopen| (fd, reopen, open.cur_offset, open.fh.clone()))
                    .ok_or_else(|| {
                        vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Other,
                            "cannot recover while an internal temporary descriptor is live",
                        )
                    })
            })
            .collect::<IoResult<_>>()?;
        let mut connection = self.connection.clone();
        if self.nfs.needs_fresh_identity() {
            // Reusing an explicit stable owner would keep an unaddressable
            // OPEN alive. Leave that identity to teardown/lease expiration;
            // known descriptors reopen by exact FH under a new identity.
            connection.client_owner = None;
            connection.client_verifier = make_verifier();
        }
        let nfs = Self::connect_client(&connection)?;
        let mut replacement = Self::from_client(nfs, connection);
        replacement
            .nfs
            .prepare_reconnect(&self.nfs, self.connection.pin_server_owner)?;
        replacement.read_only = self.read_only;
        replacement.reject_symlinks = self.reject_symlinks;
        if self.configured_max_compound_bytes != 0 {
            replacement.set_max_compound_bytes(self.configured_max_compound_bytes);
        }
        #[cfg(target_os = "linux")]
        if let Some(mount) = &self.mount_source {
            replacement.recovery_in_progress = true;
            mount.verify(&mut replacement)?;
            replacement.recovery_in_progress = false;
            replacement.mount_source = Some(mount.clone());
        }
        replacement.recovery_policy = self.recovery_policy;
        replacement.auto_reconnect = self.auto_reconnect;
        replacement.cwd = self.cwd.clone();
        replacement.merged_mode = self.merged_mode;
        replacement.server_copy_stats = self.server_copy_stats;
        replacement.observer = self.observer.clone();
        #[cfg(feature = "test-faults")]
        {
            replacement.fault_injector = self.fault_injector.clone();
            if let Some(injector) = &replacement.fault_injector {
                replacement.nfs.set_fault_injector(injector.clone());
            }
        }

        if !snapshots.is_empty() {
            let ops: Vec<_> = snapshots
                .iter()
                .map(|(_, recipe, _, fh)| (fh.clone(), Self::flags_to_access(recipe.flags)))
                .collect();
            let outcome = match replacement.nfs.openv_handle_compound(&ops) {
                Ok(outcome) => outcome,
                Err(error) => {
                    self.nfs.retain_failed_reconnect(&mut replacement.nfs);
                    return Err(vfsi_core::internal::errors::from_rpc(error));
                }
            };
            if let Some((index, status)) = outcome.failed {
                let closes = outcome
                    .opened
                    .into_iter()
                    .flatten()
                    .map(|(fh, stateid)| crate::client::CloseOp { fh, stateid })
                    .collect();
                replacement.nfs.close_path_or_defer(closes);
                self.nfs.retain_failed_reconnect(&mut replacement.nfs);
                return Err(vfsi_core::internal::errors::with_context(
                    vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Nfs(status)),
                    "reconnect retained object",
                    &snapshots[index].1.path,
                ));
            }
            for ((old_fd, recipe, offset, _), opened) in snapshots.iter().zip(outcome.opened) {
                if let Some((fh, stateid)) = opened {
                    replacement.open_files.insert(
                        *old_fd,
                        NfsOpenState {
                            persistent: false,
                            fh,
                            stateid,
                            cur_offset: *offset,
                            append: recipe.flags & libc::O_APPEND != 0,
                            reopen: Some(recipe.clone()),
                        },
                    );
                }
            }
        }
        replacement.next_fd = self.next_fd;
        replacement.open_dirs = self.open_dirs.clone();
        replacement.dir_owner = self.dir_owner;

        // Reusing a stable client ID retains the old server OPEN state.
        // The replacement has acquired independent owners for its descriptors;
        // retire the obsolete state and session through its live transport.
        let obsolete = self
            .open_files
            .values()
            .chain(self.deferred_descriptor_closes.iter())
            .map(|open| crate::client::CloseOp {
                fh: open.fh.clone(),
                stateid: open.stateid,
            })
            .collect();
        replacement
            .nfs
            .retire_replaced_connection(&self.nfs, obsolete);

        // Publish pending lifecycle events with the new session; a failed
        // reopen must leave them in the old backend for delivery on unlock.
        replacement.pending_events = std::mem::take(&mut self.pending_events);
        #[cfg(all(feature = "cache", target_os = "linux"))]
        {
            replacement.cache = self.cache.take();
        }
        std::mem::swap(self, &mut replacement);
        // `replacement` now owns the dead session and its obsolete open
        // state. Do not turn successful recovery into several close/destroy
        // RPC timeouts while it is dropped.
        replacement.open_files.clear();
        replacement.deferred_descriptor_closes.clear();
        replacement.nfs.abandon();
        Ok(())
    }

    /// Establish a fresh session and reopen retained objects with CLAIM_FH.
    /// Descriptor numbers, independent OPEN owners, and offsets are preserved.
    /// Saved names are diagnostic; recovery never creates/truncates or follows
    /// a replacement pathname. Stale/expired object references fail closed.
    /// An identity with an unaddressable OPEN is retired, even when a stable
    /// client owner was configured, so recovery cannot renew leaked OPEN state.
    pub fn reconnect(&mut self) -> IoResult<()> {
        #[cfg(target_os = "linux")]
        if let Some(mount) = &self.mount_source {
            mount.check_credentials()?;
        }
        #[cfg(all(feature = "cache", target_os = "linux"))]
        if let Some(cache) = &self.cache {
            cache.engine.evict(None);
        }
        self.notify(NfsEvent::ReconnectStarted);
        let started = std::time::Instant::now();
        let mut error = match retry_reconnect(
            self.recovery_policy,
            || started.elapsed(),
            std::thread::sleep,
            || self.reconnect_once(),
        ) {
            Ok(()) => {
                self.notify(NfsEvent::ReconnectSucceeded);
                return Ok(());
            }
            Err(error) => error,
        };
        if self.observer.is_some() {
            let source = vfsi_core::internal::errors::share_in_place(&mut error);
            self.notify(NfsEvent::ReconnectFailed {
                error: vfsi_core::internal::errors::from_shared(&source),
            });
        }
        Err(error)
    }

    /// Recover only unsuccessful independent read inputs; retain established
    /// successes and never turn post-dispatch failures into an outer rejection.
    pub(super) fn vector_read_with_recovery<T>(
        &mut self,
        should_retry: impl Fn(usize, &vfsi_core::OpError) -> bool,
        mut operation: impl FnMut(&mut Self, Option<&[usize]>) -> vfsi_core::EachResult<T>,
    ) -> vfsi_core::EachResult<T> {
        let mut retained: Option<Vec<vfsi_core::OpResult<T>>> = None;
        let result = self.read_with_recovery(|client| {
            if let Some(previous) = retained.as_mut() {
                let indices: Vec<_> = previous
                    .iter()
                    .enumerate()
                    .filter_map(|(index, result)| match result {
                        Err(error)
                            if Self::needs_recovery(error.cause())
                                && should_retry(index, error) =>
                        {
                            Some(index)
                        }
                        _ => None,
                    })
                    .collect();
                let retry = operation(client, Some(&indices))?;
                if retry.len() == indices.len() {
                    for (index, result) in indices.into_iter().zip(retry) {
                        // A rejected retry cannot undo an earlier submission.
                        previous[index] = result.map_err(|retry| {
                            let first = previous[index]
                                .as_ref()
                                .err()
                                .expect("retry of failed slot");
                            let (cause, state, progress) = retry.into_parts();
                            let progress = progress.or_else(|| first.progress().cloned());
                            match (first.state(), state) {
                                (FailureState::Unknown, _) | (_, FailureState::Unknown) => {
                                    OpError::unknown(cause, progress)
                                }
                                (FailureState::Failed, _) | (_, FailureState::Failed) => {
                                    OpError::failed(cause, progress)
                                }
                                _ => OpError::not_attempted(cause),
                            }
                        });
                    }
                } else {
                    for index in indices {
                        previous[index] = Err(vfsi_core::OpError::unknown(
                            vfsi_core::internal::errors::invalid_reply(
                                "invalid recovery outcome count",
                            ),
                            None,
                        ));
                    }
                }
                return Ok(retained.take().expect("retained recovery outcomes"));
            }
            let mut outcomes = operation(client, None)?;
            let recover =
                outcomes
                    .iter_mut()
                    .enumerate()
                    .find_map(|(index, result)| match result {
                        Err(error)
                            if Self::needs_recovery(error.cause())
                                && should_retry(index, error) =>
                        {
                            Some(vfsi_core::internal::errors::from_shared(
                                &vfsi_core::internal::errors::share_op_cause(error),
                            ))
                        }
                        _ => None,
                    });
            if let Some(error) = recover {
                retained = Some(outcomes);
                Err(error)
            } else {
                Ok(outcomes)
            }
        });
        let recovery_error = match result {
            Ok(outcomes) => return Ok(outcomes),
            Err(error) => error,
        };
        let Some(outcomes) = retained else {
            return Err(recovery_error);
        };
        if !self.auto_reconnect {
            return Ok(outcomes);
        }

        // A failed reconnect or a retry rejected before dispatch does not
        // change the certainty or confirmed bytes of the original operation.
        // Surface the recovery failure on the slots selected for that attempt.
        use vfsi_core::{FailureState, OpError, internal::errors};
        let cause = errors::shared_source(recovery_error);
        Ok(outcomes
            .into_iter()
            .enumerate()
            .map(|(index, result)| {
                result.map_err(|error| {
                    if !Self::needs_recovery(error.cause()) || !should_retry(index, &error) {
                        return error;
                    }
                    let (original, state, progress) = error.into_parts();
                    let cause = errors::append_message(
                        errors::from_shared(&cause),
                        format!("NFS read recovery after {original}"),
                    );
                    match state {
                        FailureState::NotAttempted => OpError::not_attempted(cause),
                        FailureState::Failed => OpError::failed(cause, progress),
                        FailureState::Unknown => OpError::unknown(cause, progress),
                    }
                })
            })
            .collect())
    }

    pub(super) fn read_with_recovery<T>(
        &mut self,
        mut operation: impl FnMut(&mut Self) -> IoResult<T>,
    ) -> IoResult<T> {
        debug_assert!(!self.recovery_in_progress);
        self.recovery_in_progress = true;
        let first = operation(self);
        self.recovery_in_progress = false;
        match first {
            Err(error) if self.auto_reconnect && Self::needs_recovery(&error) => {
                self.reconnect()?;
                self.recovery_in_progress = true;
                let retry = operation(self);
                self.recovery_in_progress = false;
                retry
            }
            result => result,
        }
    }
}

#[cfg(test)]
mod vector_recovery_tests {
    use super::*;

    #[test]
    fn selective_read_reports_reconnect_failure_without_discarding_results() {
        let Some(server) = crate::live_test_server() else {
            return;
        };
        let mut fs = NfsVecFs::connect(&server).unwrap();
        fs.connection.host = "127.0.0.1:0".into();
        fs.set_recovery_policy(NfsRecoveryPolicy::new().with_max_elapsed(Duration::ZERO));
        let reconnect_error = fs.reconnect_once().unwrap_err();
        let outcomes = fs
            .vector_read_with_recovery(
                |index, _| index != 3,
                |_, indices| {
                    assert!(
                        indices.is_none(),
                        "failed reconnect cannot dispatch a retry"
                    );
                    let cause = || {
                        vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Other,
                            "initial lost read reply",
                        )
                    };
                    use vfsi_core::{IoProgress, OpError};
                    Ok(vec![
                        Err(OpError::unknown(
                            cause(),
                            Some(IoProgress::Read(vfsi_core::api::ReadOutput::owned(
                                0,
                                b"prefix".to_vec(),
                                false,
                            ))),
                        )),
                        Ok(7),
                        Err(OpError::not_attempted(cause())),
                        Err(OpError::not_attempted(cause())),
                    ])
                },
            )
            .unwrap();
        use vfsi_core::{FailureState, IoProgress, transport_kind};
        assert_eq!(*outcomes[1].as_ref().unwrap(), 7);
        for (index, state) in [(0, FailureState::Unknown), (2, FailureState::NotAttempted)] {
            let error = outcomes[index].as_ref().unwrap_err();
            assert_eq!(error.state(), state);
            assert_eq!(error.cause().kind(), reconnect_error.kind());
            assert_eq!(
                transport_kind(error.cause()),
                transport_kind(&reconnect_error)
            );
            assert!(
                error
                    .cause()
                    .to_string()
                    .contains("initial lost read reply")
            );
            assert!(error.cause().to_string().contains("read recovery"));
        }
        let Some(IoProgress::Read(prefix)) = outcomes[0].as_ref().unwrap_err().progress() else {
            panic!("recovery dropped the confirmed read prefix");
        };
        assert_eq!(prefix.data(), Some(b"prefix".as_slice()));
        let unselected = outcomes[3].as_ref().unwrap_err();
        assert_eq!(
            transport_kind(unselected.cause()),
            Some(vfsi_core::TransportKind::Other)
        );
        assert!(!unselected.cause().to_string().contains("read recovery"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires VFSI_NFS_TEST_MOUNT pointing to a direct NFS mount"]
    fn live_mount_reconnect_keeps_compound_limit_during_verification() {
        let path = std::env::var_os("VFSI_NFS_TEST_MOUNT").expect("mount fixture");
        let mut fs = NfsClientBuilder::from_mount(path)
            .unwrap()
            .connect()
            .unwrap();
        let mount = fs.mount_source.clone().unwrap();
        fs.set_max_compound_bytes(1);
        fs.recovery_in_progress = true;
        let expected = mount.verify(&mut fs).unwrap_err();
        fs.recovery_in_progress = false;
        let error = fs.reconnect_once().unwrap_err();
        assert_eq!(error.kind(), expected.kind());
        assert_eq!(
            vfsi_core::native_status(&error),
            vfsi_core::native_status(&expected)
        );
    }

    #[test]
    fn selective_metadata_recovery_retains_non_prefix_successes() {
        let Some(server) = crate::live_test_server() else {
            return;
        };
        let minor = std::env::var("VFSI_NFS_MINOR")
            .unwrap_or_else(|_| "1".into())
            .parse()
            .unwrap();
        let mut fs = NfsVecFs::connect_minor(&server, minor).unwrap();
        let mut requests = Vec::new();
        let outcomes = fs
            .vector_read_with_recovery(
                |_, _| true,
                |_, indices| {
                    requests.push(indices.map(<[usize]>::to_vec));
                    match indices {
                        None => {
                            let cause = vfsi_core::internal::errors::transport(
                                vfsi_core::TransportKind::Other,
                                "injected metadata reply loss",
                            );
                            let mut causes = vfsi_core::internal::errors::fanout(cause, 4);
                            Ok(vec![
                                Ok(7),
                                Err(vfsi_core::OpError::unknown(causes.next().unwrap(), None)),
                                Ok(9),
                                Err(vfsi_core::OpError::not_attempted(causes.next().unwrap())),
                                Err(vfsi_core::OpError::unknown(causes.next().unwrap(), None)),
                                Err(vfsi_core::OpError::unknown(causes.next().unwrap(), None)),
                            ])
                        }
                        Some(indices) => {
                            assert_eq!(indices, [1, 3, 4, 5]);
                            Ok(vec![
                                Ok(8),
                                Ok(10),
                                Err(vfsi_core::OpError::not_attempted(std::io::Error::other(
                                    "unsent",
                                ))),
                                Err(vfsi_core::OpError::failed(
                                    std::io::Error::other("rejected"),
                                    None,
                                )),
                            ])
                        }
                    }
                },
            )
            .unwrap();
        assert_eq!(requests, [None, Some(vec![1, 3, 4, 5])]);
        for (slot, cause) in outcomes[4..].iter().zip(["unsent", "rejected"]) {
            let error = slot.as_ref().unwrap_err();
            assert_eq!(error.state(), vfsi_core::FailureState::Unknown);
            assert_eq!(error.cause().to_string(), cause);
        }
        assert_eq!(
            outcomes[..4]
                .iter()
                .map(|result| result.as_ref().unwrap())
                .collect::<Vec<_>>(),
            [&(7), &(8), &(9), &(10)]
        );
    }
}

#[cfg(test)]
#[test]
fn reconnect_retry_window_stops_before_starting_another_attempt() {
    use std::cell::Cell;
    let now = Cell::new(Duration::ZERO);
    let attempt_count = Cell::new(0);

    for (window, oversleep, expected_attempts) in [(0, 0, 1), (5, 0, 1), (10, 8, 1), (10, 0, 2)] {
        now.set(Duration::ZERO);
        attempt_count.set(0);
        let policy = NfsRecoveryPolicy::new()
            .with_initial_backoff(Duration::from_millis(5))
            .with_max_elapsed(Duration::from_millis(window));
        let result = retry_reconnect(
            policy,
            || now.get(),
            |delay| now.set(now.get() + delay + Duration::from_millis(oversleep)),
            || {
                attempt_count.set(attempt_count.get() + 1);
                if attempt_count.get() == 2 {
                    return Ok(());
                }
                Err(std::io::Error::from_raw_os_error(libc::ETIMEDOUT))
            },
        );
        assert_eq!(attempt_count.get(), expected_attempts);
        if expected_attempts == 1 {
            assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::ETIMEDOUT));
        } else {
            result.unwrap();
        }
    }
}

#[test]
fn reconnect_stops_on_an_unusable_retained_handle() {
    for status in [
        nfsv41_sys::nfsstat4_NFS4ERR_STALE,
        nfsv41_sys::nfsstat4_NFS4ERR_FHEXPIRED,
    ] {
        let native = vfsi_core::StatusCode::Nfs(status);
        let error = retry_reconnect(
            NfsRecoveryPolicy::new(),
            || Duration::ZERO,
            |_| panic!("unusable handle cannot be retried"),
            || Err(vfsi_core::internal::errors::from_status(native)),
        )
        .unwrap_err();
        assert_eq!(vfsi_core::native_status(&error), Some(native));
    }
}
