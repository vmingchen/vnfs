fn test_native_code(error: &std::io::Error) -> u32 {
    match vfsi_core::native_status(error) {
        Some(
            vfsi_core::StatusCode::Errno(code)
            | vfsi_core::StatusCode::Nfs(code)
            | vfsi_core::StatusCode::Smb(code),
        ) => code,
        _ => panic!("expected a native error, got {error:?}"),
    }
}

use proptest::prelude::*;

use super::*;

const COMPOUND_TEST_FILE_ID: FileId = FileId {
    persistent: 1,
    volatile: 2,
};

fn test_close_result(succeeded: bool) -> vfsi_core::OpResult<()> {
    if succeeded {
        Ok(())
    } else {
        Err(vfsi_core::OpError::failed(
            std::io::Error::from_raw_os_error(libc::EIO),
            None,
        ))
    }
}

#[test]
fn bounded_runtime_drives_concurrent_callers_and_background_tasks() {
    let runtime = smb_runtime().unwrap();
    assert_eq!(runtime.metrics().num_workers(), 1);
    let (send, receive) = std::sync::mpsc::channel();
    runtime.spawn(async move {
        tokio::time::sleep(Duration::from_millis(5)).await;
        send.send(42).unwrap();
    });
    // Background protocol work must run even outside block_on.
    assert_eq!(receive.recv_timeout(Duration::from_secs(5)).unwrap(), 42);
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| {
                runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
            });
        }
    });
}

#[test]
fn standalone_create_distinguishes_invalid_replies_from_server_rejections() {
    let mut frame = smb2::client::Frame {
        header: smb2::msg::header::Header::new_request(Command::Close),
        body: Vec::new(),
        raw: Vec::new(),
    };
    frame.header.status = NtStatus::ACCESS_DENIED;
    let error = protocol::decode_standalone_create(&frame, 0, |_| {
        panic!("an unrelated command must not reach the CREATE decoder")
    })
    .unwrap_err();
    assert_eq!(
        vfsi_core::transport_kind(&error),
        Some(vfsi_core::TransportKind::InvalidReply)
    );
    frame.header.command = Command::Create;
    let error = protocol::decode_standalone_create(&frame, 0, |_| {
        panic!("a rejected CREATE has no success body")
    })
    .unwrap_err();
    assert_eq!(test_native_code(&error), NtStatus::ACCESS_DENIED.0);
    assert!(vfsi_core::transport_kind(&error).is_none());
}

#[test]
fn create_handle_survives_later_compound_waiter_errors() {
    enum Response {
        Create(FileId),
        SetInfo,
        Close(bool),
    }

    let parse_create = |response: &Response| match response {
        Response::Create(file_id) => Ok(*file_id),
        _ => panic!("expected CREATE response"),
    };
    let map_error =
        |error| vfsi_core::internal::errors::transport(vfsi_core::TransportKind::Other, error);

    let set_info_failed = decode_open_compound_responses(
        vec![
            Ok(Response::Create(COMPOUND_TEST_FILE_ID)),
            Err("SET_INFO waiter failed"),
            Ok(Response::Close(true)),
        ],
        3,
        parse_create,
        |response| test_close_result(matches!(response, Response::Close(true))),
        map_error,
        || panic!("known FileId retains cleanup ownership"),
    )
    .unwrap();
    assert_eq!(set_info_failed.file_id, COMPOUND_TEST_FILE_ID);
    assert!(matches!(
        set_info_failed.operation_responses.as_slice(),
        [Err("SET_INFO waiter failed")]
    ));
    assert!(set_info_failed.close_result.is_ok());
    assert!(set_info_failed.cardinality_error.is_none());

    let close_failed = decode_open_compound_responses(
        vec![
            Ok(Response::Create(COMPOUND_TEST_FILE_ID)),
            Ok(Response::SetInfo),
            Err("CLOSE waiter failed"),
        ],
        3,
        parse_create,
        |response| test_close_result(matches!(response, Response::Close(true))),
        map_error,
        || panic!("known FileId retains cleanup ownership"),
    )
    .unwrap();
    assert_eq!(close_failed.file_id, COMPOUND_TEST_FILE_ID);
    assert!(matches!(
        close_failed.operation_responses.as_slice(),
        [Ok(Response::SetInfo)]
    ));
    assert!(close_failed.close_result.is_err());
    assert!(close_failed.cardinality_error.is_none());

    let mut deferred_close = None;
    let close_result = finish_compound_close(
        &mut deferred_close,
        close_failed.file_id,
        close_failed.close_result,
    );
    assert!(vfsi_core::transport_kind(close_result.unwrap_err().cause()).is_some());
    assert_eq!(
        deferred_close,
        Some(CloseState::NoReplay(COMPOUND_TEST_FILE_ID))
    );
}

#[test]
fn create_handle_survives_truncated_compound_response() {
    enum Response {
        Create(FileId),
    }

    let truncated = decode_open_compound_responses(
        vec![
            Ok(Response::Create(COMPOUND_TEST_FILE_ID)),
            Err("READ waiter failed"),
        ],
        3,
        |Response::Create(file_id)| Ok(*file_id),
        |_| test_close_result(false),
        |error| vfsi_core::internal::errors::transport(vfsi_core::TransportKind::Other, error),
        || panic!("known FileId retains cleanup ownership"),
    )
    .unwrap();
    assert_eq!(truncated.file_id, COMPOUND_TEST_FILE_ID);
    assert!(matches!(
        truncated.operation_responses.as_slice(),
        [Err("READ waiter failed")]
    ));
    assert!(truncated.close_result.is_err());
    assert!(truncated.cardinality_error.is_some());

    let mut deferred_close = None;
    let close_result = finish_compound_close(
        &mut deferred_close,
        truncated.file_id,
        truncated.close_result,
    );
    assert!(vfsi_core::transport_kind(close_result.unwrap_err().cause()).is_some());
    assert_eq!(
        deferred_close,
        Some(CloseState::NoReplay(COMPOUND_TEST_FILE_ID))
    );
}

#[test]
fn missing_or_failed_compound_close_response_does_not_prove_success() {
    let waiter_error: Result<(), ()> = Err(());
    assert!(!response_succeeded(None::<&Result<(), ()>>, |_| true));
    assert!(!response_succeeded(Some(&waiter_error), |_| true));

    let status_failure: Result<(), ()> = Ok(());
    assert!(!response_succeeded(Some(&status_failure), |_| false));
    assert!(response_succeeded(Some(&status_failure), |_| true));
}

#[test]
fn delete_entry_request_opens_the_reparse_point_without_type_constraint() {
    let create = CreateRequest {
        requested_oplock_level: OplockLevel::None,
        impersonation_level: ImpersonationLevel::Impersonation,
        desired_access: FileAccessMask::new(FileAccessMask::FILE_READ_DATA),
        file_attributes: 0,
        share_access: ShareAccess(ShareAccess::FILE_SHARE_READ),
        create_disposition: CreateDisposition::FileOpen,
        create_options: FILE_NON_DIRECTORY_FILE,
        name: "entry".to_owned(),
        create_contexts: Vec::new(),
    };
    let request = mutation_create_request(create);
    assert_eq!(
        request.desired_access,
        FileAccessMask::new(
            FileAccessMask::DELETE
                | FileAccessMask::FILE_READ_ATTRIBUTES
                | FileAccessMask::SYNCHRONIZE,
        )
    );
    assert_eq!(request.create_options, FILE_OPEN_REPARSE_POINT);
}

fn offset_boundary() -> impl Strategy<Value = u64> {
    prop_oneof![
        0u64..=2048,
        (i64::MAX as u64 - 1024)..=(i64::MAX as u64 + 1024),
        (u64::MAX - 2048)..=u64::MAX,
    ]
}

proptest! {
    #[test]
    fn checked_offsets_match_u64_arithmetic_at_signed_and_unsigned_boundaries(
        base in offset_boundary(),
        delta in 0u64..=4096,
    ) {
        match (base.checked_add(delta), checked_offset(base, delta)) {
            (Some(expected), Ok(actual)) => prop_assert_eq!(actual, expected),
            (None, Err(error)) => {

                prop_assert_eq!(test_native_code(&(error)), libc::EOVERFLOW as u32);
            }
            (expected, actual) => prop_assert!(false, "expected {expected:?}, got {actual:?}"),
        }
    }
}

#[test]
fn unsupported_create_modes_are_rejected_before_io() {
    let flags = [
        libc::O_WRONLY | libc::O_CREAT,
        libc::O_WRONLY | libc::O_CREAT,
    ];
    let modes = [0o666, 0o600];
    let error = validate_open_modes(&flags, &modes).unwrap_err();

    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    assert!(validate_create_mode(libc::O_WRONLY, 0o600, 0).is_ok());

    // Conventional defaults intentionally delegate permissions to the
    // server/share security descriptor, as documented at the crate root.
    assert!(validate_create_mode(libc::O_WRONLY | libc::O_CREAT, 0o666, 0).is_ok());
    assert!(
        validate_mkdir_modes(&[VfAttrs {
            masks: AttrMask::MODE,
            mode: 0o777,
            ..VfAttrs::default()
        }])
        .is_ok()
    );

    let dirs = [
        VfAttrs {
            masks: AttrMask::MODE,
            mode: 0o777,
            ..VfAttrs::default()
        },
        VfAttrs {
            masks: AttrMask::MODE,
            mode: 0o700,
            ..VfAttrs::default()
        },
    ];
    let error = validate_mkdir_modes(&dirs).unwrap_err();

    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
}

#[test]
fn failed_temporary_close_is_retained_for_deferred_cleanup() {
    let file_id = FileId::SENTINEL;
    let mut deferred = None;
    let result = finish_compound_close(
        &mut deferred,
        file_id,
        Err(vfsi_core::OpError::unknown(
            vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Other,
                "injected close failure",
            ),
            None,
        )),
    );
    assert!(vfsi_core::transport_kind(result.unwrap_err().cause()).is_some());
    assert_eq!(deferred, Some(CloseState::NoReplay(file_id)));

    finish_compound_close(&mut deferred, file_id, Ok(())).unwrap();
    assert_eq!(deferred, Some(CloseState::NoReplay(file_id)));
}

#[test]
fn vectorized_compound_close_failure_returns_handle_for_deferred_cleanup() {
    let file_id = FileId::SENTINEL;
    let mut deferred_close = None;
    let result = finish_compound_close(
        &mut deferred_close,
        file_id,
        Err(vfsi_core::OpError::unknown(
            vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Other,
                "injected fallback CLOSE failure",
            ),
            None,
        )),
    );
    assert!(vfsi_core::transport_kind(result.unwrap_err().cause()).is_some());
    assert_eq!(deferred_close, Some(CloseState::NoReplay(file_id)));

    let outcome: CompoundOutcome<Vec<u8>> = CompoundOutcome {
        result: Err(vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "injected vector read failure",
        )),
        deferred_close,
    };
    let mut owner_queue = Vec::new();
    queue_deferred_closes(&[outcome], &mut owner_queue, |id| id);
    assert_eq!(owner_queue, [CloseState::NoReplay(file_id)]);

    let mut no_failed_close = None;
    finish_compound_close(&mut no_failed_close, file_id, Ok(())).unwrap();
    assert_eq!(no_failed_close, None);
}

#[test]
fn timestamp_updates_reject_protocol_controls_and_negative_filetimes() {
    for ticks in [0, u64::MAX, u64::MAX - 1, i64::MAX as u64 + 1] {
        let (seconds, nanos) = filetime_parts(FileTime(ticks));
        let error = SmbVecFs::filetime_value(seconds, nanos).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }
    for ticks in [1, 116_444_736_000_000_000, i64::MAX as u64] {
        let (seconds, nanos) = filetime_parts(FileTime(ticks));
        assert_eq!(SmbVecFs::filetime_value(seconds, nanos).unwrap(), ticks);
    }
}

#[test]
fn pre_epoch_fractional_filetimes_round_trip() {
    let ticks = SmbVecFs::filetime_value(-1, 500_000_000).unwrap();
    assert_eq!(filetime_parts(FileTime(ticks)), (-1, 500_000_000));
}

#[test]
fn dfs_wire_path_preserves_ipv6_server_name() {
    assert_eq!(
        format_dfs_wire_path("::1", "share", "dir\\file"),
        "::1\\share\\dir\\file"
    );
    assert_eq!(format_dfs_wire_path("server", "share", ""), "server\\share");
}

#[test]
fn server_address_defaults_to_port_445() {
    assert_eq!(normalize_server("samba.example"), "samba.example:445");
    assert_eq!(normalize_server("samba.example:1445"), "samba.example:1445");
    assert_eq!(normalize_server("[::1]"), "[::1]:445");
    assert_eq!(normalize_server("[::1]:445"), "[::1]:445");
}

#[test]
fn ipv6_hosts_receive_a_bracketed_default_port() {
    for host in ["::1", "2001:db8::1234", "::ffff:192.0.2.1"] {
        let endpoint = normalize_server(host);
        assert_eq!(endpoint, format!("[{host}]:445"));
        let socket: std::net::SocketAddr = endpoint.parse().unwrap();
        assert_eq!(socket.ip(), host.parse::<std::net::IpAddr>().unwrap());
        assert_eq!(socket.port(), 445);
    }
}

#[test]
fn connection_deadlines_are_configurable_and_nonzero() {
    let defaults = SmbConnectOptions::default();
    assert_eq!(defaults.connect_timeout, Duration::from_secs(10));
    assert_eq!(defaults.request_timeout, Duration::from_secs(30));

    for options in [
        SmbConnectOptions {
            connect_timeout: Duration::ZERO,
            ..defaults
        },
        SmbConnectOptions {
            request_timeout: Duration::ZERO,
            ..defaults
        },
    ] {
        let error = SmbVecFs::connect_with_options("unused.invalid", "share", "", "", "", options)
            .err()
            .expect("zero timeout must fail before network I/O");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }
}

#[test]
fn request_deadline_applies_to_the_initial_negotiate() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    listener.set_nonblocking(true).unwrap();
    let (stop, stopped) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            match listener.accept() {
                Ok((_stream, _)) => {
                    // Accept TCP but never reply to NEGOTIATE.
                    let _ = stopped.recv_timeout(Duration::from_secs(3));
                    return;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() >= deadline {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("accept silent SMB peer: {error}"),
            }
        }
    });
    let start = std::time::Instant::now();
    let result = SmbVecFs::connect_with_options(
        &address,
        "share",
        "",
        "",
        "",
        SmbConnectOptions {
            connect_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_millis(50),
            ..SmbConnectOptions::default()
        },
    );
    let elapsed = start.elapsed();
    let _ = stop.send(());
    peer.join().unwrap();
    let error = result
        .err()
        .expect("a silent server cannot negotiate successfully");
    assert!(vfsi_core::transport_kind(&(error)).is_some());
    assert!(error.to_string().contains("timed out"), "{error}");
    assert!(
        elapsed < Duration::from_secs(2),
        "NEGOTIATE ignored request timeout: {elapsed:?}"
    );
}

#[test]
fn read_eof_replies_require_the_matching_read_command() {
    let eof = write_test_frame(Command::Read, NtStatus::END_OF_FILE, None);
    assert!(decode_read_response(&eof, 8, 3).unwrap().is_empty());
    for command in [Command::Write, Command::Close, Command::QueryInfo] {
        for status in [NtStatus::END_OF_FILE, NtStatus::SUCCESS] {
            let frame = write_test_frame(command, status, None);
            let error = decode_read_response(&frame, 8, 3).unwrap_err();

            assert_eq!(
                vfsi_core::transport_kind(&(error)),
                Some(vfsi_core::TransportKind::InvalidReply)
            );
        }
    }
}

#[test]
fn directory_special_statuses_require_the_matching_response_command() {
    for expected in [Command::QueryDirectory, Command::QueryInfo] {
        for status in [
            NtStatus::NO_MORE_FILES,
            NtStatus::INVALID_INFO_CLASS,
            NtStatus::NOT_SUPPORTED,
            NtStatus::INVALID_PARAMETER,
        ] {
            let valid = write_test_frame(expected, status, None);
            require_command(&valid, expected, 2).unwrap();
            let wrong = write_test_frame(Command::Read, status, None);
            let error = require_command(&wrong, expected, 2).unwrap_err();

            assert_eq!(
                vfsi_core::transport_kind(&(error)),
                Some(vfsi_core::TransportKind::InvalidReply)
            );
        }
    }
}

#[test]
fn oversized_read_responses_are_rejected_with_invalid_reply_classification() {
    for (data, requested, index) in [(vec![1, 2, 3], 2, 0), (vec![4, 5, 6, 7], 3, 2)] {
        let mut body = smb2::pack::WriteCursor::new();
        smb2::pack::Pack::pack(
            &ReadResponse {
                data_offset: 0x50,
                data_remaining: 0,
                flags: 0,
                data,
            },
            &mut body,
        );
        let response = ReadResponse::unpack(&mut ReadCursor::new(body.as_bytes())).unwrap();
        let error = checked_read_data(response.data, requested, index).unwrap_err();

        assert_eq!(
            vfsi_core::transport_kind(&(error)),
            Some(vfsi_core::TransportKind::InvalidReply)
        );
        assert!(error.to_string().contains("READ bytes"));
    }

    assert_eq!(checked_read_data(vec![1, 2], 2, 0).unwrap(), [1, 2]);
    assert!(checked_read_data(Vec::new(), 0, 0).unwrap().is_empty());
}

#[test]
fn credit_charge_rounds_up_and_never_returns_zero() {
    assert_eq!(credit_charge(0), 1);
    assert_eq!(credit_charge(1), 1);
    assert_eq!(credit_charge(65_536), 1);
    assert_eq!(credit_charge(65_537), 2);
}

#[test]
fn checked_offsets_report_native_overflow() {
    let error = checked_offset(u64::MAX, 1).unwrap_err();

    assert_eq!(test_native_code(&(error)), libc::EOVERFLOW as u32);
}

#[test]
fn concurrent_writes_require_distinct_server_file_identities() {
    assert!(identities_are_independent(&[10, 20, 30]));
    assert!(!identities_are_independent(&[10, 20, 10]));
}

#[test]
fn smb_path_dependencies_include_case_aliases_and_serialize_unicode_batches() {
    assert!(!paths_are_independent(&[
        PathBuf::from("/a"),
        PathBuf::from("/A")
    ]));
    assert!(!paths_are_independent(&[
        PathBuf::from("/Dir/file"),
        PathBuf::from("/dir"),
    ]));
    assert!(!paths_are_independent(&[
        PathBuf::from("/\u{e9}"),
        PathBuf::from("/other"),
    ]));
    assert!(paths_are_independent(&[
        PathBuf::from("/a"),
        PathBuf::from("/b")
    ]));
    assert!(paths_are_independent(&[
        PathBuf::from("/dir/a"),
        PathBuf::from("/dir/b"),
    ]));
}

#[test]
fn handle_metadata_checks_lengths_and_decodes_only_reported_fields() {
    let mut basic = [0; 40];
    let mut standard = [0; 24];
    for (offset, ticks) in [(0, 1u64), (8, 2), (16, 3), (24, 4)] {
        basic[offset..offset + 8].copy_from_slice(&ticks.to_le_bytes());
    }
    standard[8..16].copy_from_slice(&123u64.to_le_bytes());
    basic[32..36].copy_from_slice(&0x21u32.to_le_bytes());
    for length in 0..basic.len() {
        assert!(
            vfsi_core::transport_kind(&(handle_info(&basic[..length], &standard).unwrap_err()))
                .is_some()
        );
    }
    for length in 0..standard.len() {
        assert!(
            vfsi_core::transport_kind(&(handle_info(&basic, &standard[..length]).unwrap_err()))
                .is_some()
        );
    }
    let info = handle_info(&basic, &standard).unwrap();
    assert_eq!(
        (info.created.0, info.accessed.0, info.modified.0),
        (1, 2, 3)
    );
    assert_eq!(info.size, 123);
    assert_eq!(info.changed.0, 4);
    assert_eq!(info.attributes.0, 0x21);
    assert!(!info.is_directory);
    basic[32] = 0x10;
    assert!(handle_info(&basic, &standard).unwrap().is_directory);
    basic[32] = 0;
    standard[21] = 1;
    assert!(handle_info(&basic, &standard).unwrap().is_directory);
}

#[test]
fn smb_transport_failures_preserve_the_message() {
    let error = smb_error(SmbError::Disconnected, 3);

    assert_eq!(
        vfsi_core::transport_kind(&error),
        Some(vfsi_core::TransportKind::Connection)
    );
    assert!(error.to_string().contains("Disconnected"));
    let error = smb_error(
        SmbError::SendFailed {
            command: Command::Write,
            source: std::io::Error::from(std::io::ErrorKind::BrokenPipe),
        },
        7,
    );

    assert!(vfsi_core::transport_kind(&(error)).is_some());
    assert!(error.to_string().contains("Write"));
}

#[test]
fn dfs_shares_are_rejected_but_ordinary_shares_remain_usable() {
    check_share_routing(false, "ordinary").unwrap();
    let error = check_share_routing(true, "namespace").unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    assert!(!vfsi_core::transport_kind(&(error)).is_some());
    assert_eq!(
        vfsi_core::internal::errors::path(&(error)),
        Some(Path::new("namespace"))
    );
    assert!(
        error
            .to_string()
            .contains("SMB DFS referrals are unsupported")
    );
}

#[test]
fn referral_errors_are_unsupported_and_preserve_native_status() {
    for error in [
        SmbError::Protocol {
            status: NtStatus::PATH_NOT_COVERED,
            command: Command::Create,
        },
        SmbError::DfsReferralRequired {
            path: "projects/file".into(),
        },
        SmbError::DfsTargetNotAllowed {
            path: "projects/file".into(),
            server: "primary".into(),
            target: "other".into(),
        },
        SmbError::DfsTargetUnreachable {
            path: "projects/file".into(),
            target_count: 1,
            source: Box::new(SmbError::Disconnected),
        },
    ] {
        let error = smb_error(error, 7);

        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
        assert_eq!(
            vfsi_core::native_status(&(error)),
            Some(StatusCode::Smb(NtStatus::PATH_NOT_COVERED.0))
        );
        assert!(!vfsi_core::transport_kind(&(error)).is_some());
        assert!(
            error
                .to_string()
                .contains("SMB DFS referrals are unsupported")
        );
    }
}

#[test]
fn unmapped_server_status_is_not_a_transport_failure() {
    let status = NtStatus(0xDEAD_BEEF);
    let error = smb_error(
        SmbError::Protocol {
            status,
            command: Command::Write,
        },
        2,
    );
    assert!(!vfsi_core::transport_kind(&(error)).is_some());

    assert_eq!(
        vfsi_core::native_status(&(error)),
        Some(vfsi_core::StatusCode::Smb(status.0))
    );
}

#[test]
fn cleanup_errors_preserve_read_data_and_completion_certainty() {
    use vfsi_core::{FailureState, IoProgress, OpError};
    for transport in [false, true] {
        let data = vec![1, 2, 3];
        let pointer = data.as_ptr();
        let cause = if transport {
            vfsi_core::internal::errors::transport(vfsi_core::TransportKind::Other, "lost CLOSE")
        } else {
            vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Smb(0xc000_0022))
        };
        let error =
            finish_read_result(Ok(data), Err(wire_failure(cause, None)), None, 7, 4).unwrap_err();
        assert_eq!(
            error.state(),
            if transport {
                FailureState::Unknown
            } else {
                FailureState::Failed
            }
        );
        let (_, _, progress) = error.into_parts();
        let Some(IoProgress::Read(prefix)) = progress else {
            panic!("missing data")
        };
        assert_eq!(prefix.data().unwrap(), &[1, 2, 3]);
        assert_eq!(prefix.data().unwrap().as_ptr(), pointer);
        assert_eq!(prefix.offset(), 7);
        assert!(prefix.eof());
    }
    let error = finish_read_result(
        Ok(Vec::new()),
        Err(OpError::unknown(
            vfsi_core::internal::errors::transport(vfsi_core::TransportKind::Other, "lost CLOSE"),
            None,
        )),
        None,
        4,
        9,
    )
    .unwrap_err();
    let Some(IoProgress::Read(prefix)) = error.progress() else {
        panic!("confirmed EOF was lost")
    };
    assert_eq!(prefix.bytes_read(), 0);
    assert!(prefix.eof());
    let read_error = OpError::failed(
        vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Smb(0xc000_0022)),
        Some(IoProgress::Read(vfsi_core::api::ReadOutput::owned(
            0,
            vec![7],
            false,
        ))),
    );
    let error = finish_read_result(
        Err(read_error),
        Err(OpError::unknown(
            vfsi_core::internal::errors::transport(vfsi_core::TransportKind::Other, "lost CLOSE"),
            None,
        )),
        None,
        0,
        2,
    )
    .unwrap_err();
    assert_eq!(error.state(), FailureState::Unknown);
    assert_eq!(
        vfsi_core::native_status(error.cause()),
        Some(vfsi_core::StatusCode::Smb(0xc000_0022))
    );
    assert!(error.progress().is_some());
}

#[test]
fn live_raw_reads_preserve_chunk_boundaries_short_reads_and_empty_results() {
    use vfsi_sync::test_support::borrow_writes;
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let chunk = fs.client.params().unwrap().max_read_size as usize;
    assert!(chunk > 0 && chunk <= 16 * 1024 * 1024);
    let data: Vec<_> = (0..chunk + 17).map(|index| (index % 251) as u8).collect();
    let path = format!("/vfsi-read-chunk-boundaries-{}", std::process::id());
    let outcomes = fs
        .vwrite_impl(&borrow_writes(&[WriteOp::from_path(
            &path,
            VfOffset::At(0),
            data.clone(),
        )
        .with_creation()
        .with_truncate()]))
        .unwrap();
    assert!(outcomes.into_iter().all(|outcome| outcome.is_ok()));
    let (id, _) = fs.raw_open(&path, libc::O_RDONLY).unwrap();
    for length in [0, 1, chunk - 1, chunk, chunk + 1, chunk + 17] {
        assert_eq!(fs.raw_read(id, 0, length).unwrap(), data[..length]);
    }
    // Short and empty replies must stay owned successes, including a request
    // spanning several chunks whose first response already reaches EOF.
    for length in [1, chunk, chunk + 1] {
        let offset = data.len() - 1;
        assert_eq!(
            fs.raw_read(id, offset as u64, length).unwrap(),
            data[offset..]
        );
        assert!(
            fs.raw_read(id, data.len() as u64, length)
                .unwrap()
                .is_empty()
        );
    }
    fs.close_temporary_handle(id).unwrap();
    assert!(fs.deferred_closes.is_empty());
    fs.unlink_impl(Path::new(&path)).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn live_raw_and_compound_reads_retain_prefix_after_later_chunk_failure() {
    use vfsi_core::internal::faults::{FaultScript, OpenFaultPoint};
    use vfsi_core::{FailureState, IoProgress};
    use vfsi_sync::test_support::borrow_writes;
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let max_read = fs.client.params().unwrap().max_read_size as usize;
    assert!(max_read > 0 && max_read <= 16 * 1024 * 1024);
    let data: Vec<_> = (0..max_read + 17)
        .map(|index| (index % 251) as u8)
        .collect();
    for mode in 0..4 {
        let path = format!("/vfsi-rich-read-prefix-{}-{mode}", std::process::id());
        fs.vwrite_impl(&borrow_writes(&[WriteOp::from_path(
            &path,
            VfOffset::At(0),
            data.clone(),
        )
        .with_creation()
        .with_truncate()]))
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        let fault = Arc::new(FaultScript::one(
            OpenFaultPoint::BeforeReadChunk { chunk: 1 },
            vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Other,
                "injected before second READ",
            ),
        ));
        fs.set_fault_injector(fault.clone());
        let error = match mode {
            0 => {
                let (id, _) = fs.raw_open(&path, libc::O_RDONLY).unwrap();
                let error = fs.raw_read(id, 0, data.len()).unwrap_err();
                fs.close_temporary_handle(id).unwrap();
                error
            }
            1 => fs.compound_read_path(&path, 0, data.len()).unwrap_err(),
            2 => {
                let file = fs
                    .open_raw_impl(Path::new(&path), libc::O_RDONLY, 0)
                    .unwrap();
                let error = fs
                    .read_one(&ReadOp::new(file.clone(), VfOffset::Cur, data.len()))
                    .unwrap_err();
                let tail = fs
                    .read_one(&ReadOp::new(file.clone(), VfOffset::Cur, 17))
                    .unwrap();
                assert_eq!(tail.offset, max_read as u64);
                assert_eq!(tail.data, data[max_read..]);
                fs.close_impl(&file).unwrap();
                error
            }
            _ => fs
                .read_one(&ReadOp::from_path(&path, VfOffset::At(0), data.len()))
                .unwrap_err(),
        };
        assert!(fault.is_consumed());
        assert_eq!(
            error.state(),
            FailureState::Failed,
            "no second READ was submitted"
        );
        assert!(vfsi_core::transport_kind(error.cause()).is_some());
        let Some(IoProgress::Read(prefix)) = error.progress() else {
            panic!("missing prefix")
        };
        assert_eq!(prefix.offset(), 0);
        assert_eq!(prefix.data().unwrap(), &data[..max_read]);
        assert!(!prefix.eof());
        assert!(fs.deferred_closes.is_empty());
        fs.unlink_impl(Path::new(&path)).unwrap();
    }
}

#[test]
fn truncated_compound_keeps_validated_read_bytes_while_reporting_structure_error() {
    use vfsi_core::{FailureState, IoProgress};
    enum Reply {
        Create,
        Read(Vec<u8>),
    }
    let decoded = decode_open_compound_responses::<_, &str>(
        vec![Ok(Reply::Create), Ok(Reply::Read(vec![1, 2, 3]))],
        3,
        |_| Ok(COMPOUND_TEST_FILE_ID),
        |_| test_close_result(false),
        |error| vfsi_core::internal::errors::transport(vfsi_core::TransportKind::Other, error),
        || panic!("known FileId retains cleanup ownership"),
    )
    .unwrap();
    assert!(decoded.close_result.is_err());
    let Reply::Read(data) = decoded
        .operation_responses
        .into_iter()
        .next()
        .unwrap()
        .unwrap()
    else {
        panic!("READ payload missing");
    };
    let error = finish_read_result(Ok(data), Ok(()), decoded.cardinality_error, 9, 4).unwrap_err();
    assert_eq!(error.state(), FailureState::Unknown);
    assert!(vfsi_core::transport_kind(error.cause()).is_some());
    let Some(IoProgress::Read(prefix)) = error.progress() else {
        panic!("confirmed bytes lost")
    };
    assert_eq!(prefix.offset(), 9);
    assert_eq!(prefix.data().unwrap(), &[1, 2, 3]);
}

#[cfg(all(feature = "test-faults", unix))]
#[test]
fn live_vector_read_results_preserve_missing_and_invalid_siblings() {
    use std::os::unix::ffi::OsStringExt;
    use vfsi_core::FailureState;
    use vfsi_sync::test_support::borrow_writes;
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let path = format!("/vfsi-rich-read-vector-{}", std::process::id());
    fs.vwrite_impl(&borrow_writes(&[WriteOp::from_path(
        &path,
        VfOffset::At(0),
        b"abcdef".to_vec(),
    )
    .with_creation()
    .with_truncate()]))
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                .map_err(vfsi_core::IndexedError::into_cause)
        })
        .unwrap();
    let invalid = PathBuf::from(std::ffi::OsString::from_vec(vec![b'/', 0xff]));
    let reads = [
        ReadOp::from_path(&path, VfOffset::At(0), 2),
        ReadOp::from_path(&format!("{path}-missing"), VfOffset::At(0), 2),
        ReadOp::from_os_path(&invalid, VfOffset::At(0), 2),
        ReadOp::from_path(&path, VfOffset::At(4), 2),
        ReadOp::from_path(&path, VfOffset::At(u64::MAX), 2),
    ];
    let result = fs.read_results(&reads).unwrap();
    assert_eq!(result.len(), reads.len());
    assert_eq!(result[0].as_ref().unwrap().data, b"ab");
    assert_eq!(result[3].as_ref().unwrap().data, b"ef");
    assert_eq!(
        result[1].as_ref().unwrap_err().state(),
        FailureState::Failed
    );
    assert_eq!(
        result[1].as_ref().unwrap_err().cause().kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(
        result[2].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    assert_eq!(
        result[4].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    assert!(fs.read_results(&[]).unwrap().is_empty());
    assert!(fs.deferred_closes.is_empty());
    fs.unlink_impl(Path::new(&path)).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn live_native_read_hook_preserves_per_input_outcomes() {
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    vfsi_sync::test_support::read_vector_outcomes(
        &mut fs,
        Path::new(&format!(
            "/vfsi-native-read-outcomes-{}",
            std::process::id()
        )),
    );
}

fn sync_test_backend() -> Option<SmbVecFs> {
    let (Ok(server), Ok(share)) = (
        std::env::var("VFSI_SMB_SERVER"),
        std::env::var("VFSI_SMB_SHARE"),
    ) else {
        assert_ne!(std::env::var("VFSI_SMB_REQUIRED").as_deref(), Ok("1"));
        eprintln!("skipping SMB integration test: VFSI_SMB_SERVER/SHARE not set");
        return None;
    };
    Some(
        SmbVecFs::connect(
            &server,
            &share,
            &std::env::var("VFSI_SMB_USERNAME").unwrap_or_default(),
            &std::env::var("VFSI_SMB_PASSWORD").unwrap_or_default(),
            &std::env::var("VFSI_SMB_DOMAIN").unwrap_or_default(),
        )
        .unwrap(),
    )
}

fn disconnect_with_missing_share(fs: &mut SmbVecFs) -> Arc<ShareSession> {
    let reachable = fs.tree.clone();
    let mut missing = (**reachable).clone();
    missing.share_name = format!("vfsi-missing-{}", std::process::id());
    fs.tree = Arc::new(ShareSession::new(missing, fs.client.connection().clone()));
    fs.client.connection().mark_dead();
    reachable
}

#[test]
fn live_failed_share_reattachment_keeps_the_client_disconnected() {
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let reachable = disconnect_with_missing_share(&mut fs);
    let before = fs.client.connection().generation();
    let error = fs.client_stat("").unwrap_err();
    assert_eq!(
        vfsi_core::native_status(&error),
        Some(vfsi_core::StatusCode::Smb(NtStatus::BAD_NETWORK_NAME.0))
    );
    assert!(fs.client.connection().generation() > before);
    assert!(fs.client.is_disconnected());
    assert!(!fs.tree.is_current());

    // Restore the configured share name while keeping the previous Tree's
    // stale identity. A fresh, safe metadata lookup must establish a new tree.
    fs.tree = reachable;
    assert!(fs.client_stat("").unwrap().is_directory);
    assert!(fs.tree.is_current());
    fs.shutdown().unwrap();
}

#[test]
fn live_vector_path_reads_share_a_failed_reattachment() {
    let mut reconnects = Vec::new();
    for (metadata, concurrent) in [(true, true), (true, false), (false, true), (false, false)] {
        let Some(mut fs) = sync_test_backend() else {
            return;
        };
        let reachable = disconnect_with_missing_share(&mut fs);
        let before = fs.client.diagnostics().primary.metrics.reconnects_succeeded;
        let mut files = vec![FileOperand::from_path("/not-needed"); 3];
        if !concurrent {
            files.push(FileOperand::from_fd(i32::MAX));
        }
        let causes: Vec<_> = if metadata {
            let mut attrs: Vec<_> = files
                .into_iter()
                .map(|file| VfAttrs {
                    file,
                    masks: AttrMask::SIZE,
                    ..Default::default()
                })
                .collect();
            fs.vgetattrs_impl(&mut attrs)
                .unwrap()
                .into_iter()
                .map(Result::unwrap_err)
                .collect()
        } else {
            let reads: Vec<_> = files
                .into_iter()
                .map(|file| ReadOp::new(file, VfOffset::At(0), 1))
                .collect();
            fs.vread_impl(&reads)
                .unwrap()
                .into_iter()
                .map(Result::unwrap_err)
                .collect()
        };
        for cause in &causes[..3] {
            assert_eq!(
                vfsi_core::native_status(cause.cause()),
                Some(vfsi_core::StatusCode::Smb(NtStatus::BAD_NETWORK_NAME.0))
            );
        }
        if !concurrent {
            assert_eq!(causes[3].state(), vfsi_core::FailureState::NotAttempted);
            assert_eq!(test_native_code(causes[3].cause()), ERR_EBADF);
        }
        let after = fs.client.diagnostics().primary.metrics.reconnects_succeeded;
        reconnects.push(after - before);
        assert!(fs.client.is_disconnected());

        // A later call gets another chance to attach a restored share.
        fs.tree = reachable;
        assert!(fs.client_stat("").unwrap().is_directory);
        fs.shutdown().unwrap();
    }
    assert_eq!(reconnects, [1, 1, 1, 1]);
}

#[test]
fn live_whole_path_reads_share_a_failed_reattachment_across_cohorts() {
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let reachable = disconnect_with_missing_share(&mut fs);
    let before = fs.client.diagnostics().primary.metrics.reconnects_succeeded;
    let mut files = vec![FileOperand::from_path("/not-needed"); 33];
    files.push(FileOperand::from_fd(i32::MAX));
    files.push(FileOperand::from_path("/not-needed"));
    let outcomes = fs.vread_all_impl(&files).unwrap();
    assert_eq!(outcomes.len(), files.len());
    for (file, result) in files.iter().zip(outcomes) {
        let error = result.unwrap_err();
        assert_eq!(error.state(), vfsi_core::FailureState::NotAttempted);
        if file.is_fd() {
            assert_eq!(test_native_code(error.cause()), ERR_EBADF);
        } else {
            assert_eq!(
                vfsi_core::native_status(error.cause()),
                Some(vfsi_core::StatusCode::Smb(NtStatus::BAD_NETWORK_NAME.0))
            );
        }
    }
    let after = fs.client.diagnostics().primary.metrics.reconnects_succeeded;
    assert_eq!(after - before, 1);

    fs.tree = reachable;
    assert!(fs.client_stat("").unwrap().is_directory);
    fs.shutdown().unwrap();
}

#[test]
fn live_stream_and_directory_cohorts_share_failed_reattachment() {
    use vfsi_core::api::{ListDirOptions, StreamOptions, Vfsi};

    let mut reconnects = Vec::new();
    for streaming in [true, false] {
        let Some(mut fs) = sync_test_backend() else {
            return;
        };
        let reachable = disconnect_with_missing_share(&mut fs);
        let before = fs.client.diagnostics().primary.metrics.reconnects_succeeded;
        let client = vfsi_sync::FsClient::new(fs);
        if streaming {
            let paths = ["/not-needed"; 65];
            let outcomes = client
                .vstream(&paths, StreamOptions::new(), |_, _, _| {
                    panic!("cannot deliver a stream from a missing share")
                })
                .unwrap();
            assert_eq!(outcomes.len(), paths.len());
            for outcome in outcomes {
                assert_eq!(
                    test_native_code(outcome.expect_err("share unavailable").cause()),
                    NtStatus::BAD_NETWORK_NAME.0
                );
            }
        } else {
            let paths = ["/not-needed"; 3];
            let outcomes = client
                .vlistdir_pages(
                    &paths,
                    vec![None, None, None],
                    ListDirOptions::new(),
                    std::num::NonZeroUsize::MIN,
                )
                .unwrap();
            assert_eq!(outcomes.len(), paths.len());
            for outcome in outcomes {
                assert_eq!(
                    test_native_code(outcome.expect_err("share unavailable").cause()),
                    NtStatus::BAD_NETWORK_NAME.0
                );
            }
        }
        let mut fs = client.into_inner().unwrap();
        let after = fs.client.diagnostics().primary.metrics.reconnects_succeeded;
        reconnects.push(after - before);
        assert!(fs.client.is_disconnected());

        // Once the configured cooldown has elapsed, the same share can be
        // retried. A zero policy value makes this deterministic without sleep.
        let mut policy = fs.client.connection().reconnect_policy();
        policy.failure_cooldown = Duration::ZERO;
        fs.client.set_reconnect_policy(policy);
        assert_eq!(
            test_native_code(&fs.client_stat("").unwrap_err()),
            NtStatus::BAD_NETWORK_NAME.0
        );
        assert_eq!(
            fs.client.diagnostics().primary.metrics.reconnects_succeeded,
            after + 1
        );
        fs.tree = reachable;
        assert!(fs.client_stat("").unwrap().is_directory);
        fs.shutdown().unwrap();
    }
    assert_eq!(reconnects, [1, 1]);
}

#[test]
fn live_implicit_read_open_reattaches_a_disconnected_share() {
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let path = PathBuf::from(format!("/vfsi-stream-reconnect-{}", std::process::id()));
    let file = fs
        .open_raw_impl(&path, libc::O_CREAT | libc::O_TRUNC | libc::O_RDWR, 0o666)
        .unwrap();
    fs.write_raw_impl(&file, 0, b"original").unwrap();
    fs.close_impl(&file).unwrap();
    fs.client.connection().mark_dead();

    let request = OpenOp::for_positioned_io(&path, OpenFlags::READ);
    let files: Vec<_> = fs
        .vopen_impl(&[request.clone(), request])
        .unwrap()
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert!(fs.tree.is_current());
    let reads = [
        ReadOp::at(files[0].clone(), 0, 4),
        ReadOp::at(FileOperand::from_fd(i32::MAX), 0, 4),
        ReadOp::at(FileOperand::from_fd(i32::MAX), u64::MAX, 4),
        ReadOp::at(files[1].clone(), 4, 4),
    ];
    let results = fs.read_results(&reads).unwrap();
    let first = results[0].as_ref().unwrap();
    assert_eq!(first.data, b"orig");
    assert!(!first.eof);
    let invalid = results[1].as_ref().unwrap_err();
    assert_eq!(invalid.state(), vfsi_core::FailureState::NotAttempted);
    assert_eq!(invalid.cause().raw_os_error(), Some(libc::EBADF));
    let overflow = results[2].as_ref().unwrap_err();
    assert_eq!(overflow.state(), vfsi_core::FailureState::NotAttempted);
    assert_eq!(overflow.cause().raw_os_error(), Some(libc::EOVERFLOW));
    let last = results[3].as_ref().unwrap();
    assert_eq!(last.data, b"inal");
    assert!(last.eof, "an exact final chunk still reports EOF");

    let reads: Vec<_> = (0..65)
        .map(|index| ReadOp::at(files[index % 2].clone(), index as u64, 1))
        .collect();
    let results = fs.read_results(&reads).unwrap();
    assert_eq!(results.len(), reads.len());
    for (index, result) in results.into_iter().enumerate() {
        let read = result.unwrap();
        assert_eq!(read.offset, index as u64);
        assert_eq!(
            read.data.as_slice(),
            b"original".get(index..index + 1).unwrap_or(&[])
        );
    }
    let closed = fs.vclose_owned_impl(files).unwrap();
    assert_eq!(closed.len(), 2);
    assert!(closed.into_iter().all(|result| result.is_ok()));
    assert!(fs.open_files.is_empty());
    let payload = vec![0x5a; 1024 * 1024 + 17];
    let file = fs
        .open_raw_impl(&path, libc::O_WRONLY | libc::O_TRUNC, 0)
        .unwrap();
    assert_eq!(
        fs.write_raw_impl(&file, 0, &payload).unwrap(),
        payload.len()
    );
    fs.close_impl(&file).unwrap();
    let whole = fs
        .vread_all_impl(&[FileOperand::from_os_path(&path)])
        .unwrap();
    assert_eq!(whole[0].as_ref().unwrap(), &payload);
    assert!(fs.open_files.is_empty());

    fs.unlink_impl(&path).unwrap();
    fs.shutdown().unwrap();
}

fn sync_test_files(fs: &mut SmbVecFs, name: &str) -> (PathBuf, Vec<FileOperand>) {
    let path = PathBuf::from(format!("/vfsi-sync-{}-{name}", std::process::id()));
    let first = fs
        .open_raw_impl(&path, libc::O_CREAT | libc::O_TRUNC | libc::O_RDWR, 0o666)
        .unwrap();
    let second = fs.open_raw_impl(&path, libc::O_RDWR, 0).unwrap();
    let third = fs.open_raw_impl(&path, libc::O_RDWR, 0).unwrap();
    (path, vec![first, second, third])
}

#[test]
fn live_seek_overflow_keeps_the_previous_cursor() {
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let (path, files) = sync_test_files(&mut fs, "seek-overflow");
    let file = &files[0];
    fs.seek_raw_impl(file, i64::MAX, SeekFrom::Set).unwrap();
    let error = fs.seek_raw_impl(file, 1, SeekFrom::Cur).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EOVERFLOW));
    assert_eq!(fs.seek_raw_impl(file, 0, SeekFrom::Cur).unwrap(), i64::MAX);
    for outcome in fs.vclose_owned_impl(files).unwrap() {
        outcome.unwrap();
    }
    fs.unlink_impl(&path).unwrap();
}

#[test]
fn live_opening_a_directory_drains_its_session_cleanup_queue() {
    use std::sync::atomic::Ordering;

    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let directory = PathBuf::from(format!("/vfsi-dir-cleanup-{}", std::process::id()));
    fs.ensure_dir_impl(&directory, 0o777).unwrap();
    let file = directory.join("entry");
    let handle = fs
        .open_raw_impl(&file, libc::O_CREAT | libc::O_RDWR, 0o666)
        .unwrap();
    fs.close_impl(&handle).unwrap();

    let wire = fs.path_string(&fs.abs_path(&directory)).unwrap();
    let (file_id, _) = fs
        .raw_open(&wire, libc::O_RDONLY | libc::O_DIRECTORY)
        .unwrap();
    fs.tree.retain_directory_close(CloseState::Ready(file_id));
    let before = fs.tree.close_submissions.load(Ordering::Relaxed);

    let (entries, cursor) = fs
        .read_directory_page(&directory, AttrMask::MODE, None, 1)
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        fs.tree.close_submissions.load(Ordering::Relaxed),
        before + 1
    );
    assert!(fs.deferred_closes.is_empty());
    assert!(fs.tree.take_directory_closes().is_empty());
    let (_, end) = fs
        .read_directory_page(&directory, AttrMask::MODE, cursor, 1)
        .unwrap();
    assert!(end.is_none());
    fs.unlink_impl(&file).unwrap();
    fs.unlink_impl(&directory).unwrap();
}

#[test]
fn live_directory_cursor_drop_after_shutdown_leaves_the_ended_tree_alone() {
    use std::sync::atomic::Ordering;

    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let directory = PathBuf::from(format!("/vfsi-dir-after-shutdown-{}", std::process::id()));
    fs.ensure_dir_impl(&directory, 0o777).unwrap();
    let file = directory.join("entry");
    let handle = fs
        .open_raw_impl(&file, libc::O_CREAT | libc::O_RDWR, 0o666)
        .unwrap();
    fs.close_impl(&handle).unwrap();

    let tree = fs.tree.clone();
    let (_, cursor) = fs
        .read_directory_page(&directory, AttrMask::MODE, None, 1)
        .unwrap();
    let cursor = cursor.expect("the reader still owns a directory handle");
    let before = tree.close_submissions.load(Ordering::Relaxed);
    fs.shutdown().unwrap();
    assert!(!tree.is_current());
    drop(cursor);
    assert_eq!(tree.close_submissions.load(Ordering::Relaxed), before);
    assert!(tree.take_directory_closes().is_empty());

    let Some(mut cleanup) = sync_test_backend() else {
        return;
    };
    cleanup.unlink_impl(&file).unwrap();
    cleanup.unlink_impl(&directory).unwrap();
}

#[test]
fn live_copy_sources_collects_identity_in_the_close_request() {
    use std::sync::atomic::Ordering;
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let (path, files) = sync_test_files(&mut fs, "copy-source-close");
    fs.write_raw_impl(&files[0], 0, b"copy").unwrap();
    assert!(
        fs.vclose_owned_impl(files)
            .unwrap()
            .iter()
            .all(Result::is_ok)
    );
    // Cover two bounded read cohorts using independent opens of one source.
    let inputs = vec![FileOperand::from_os_path(&path); 33];
    let mut identities = (0..inputs.len()).map(|_| None).collect::<Vec<_>>();
    let before = fs.tree.close_submissions.load(Ordering::Relaxed);
    let reads = fs
        .read_copy_sources(&inputs, ReadAllOptions::default(), &mut identities)
        .unwrap();
    let after = fs.tree.close_submissions.load(Ordering::Relaxed);
    assert!(fs.open_files.is_empty());
    assert!(fs.deferred_closes.is_empty());
    fs.unlink_impl(&path).unwrap();

    assert!(reads.into_iter().all(|read| read.unwrap() == b"copy"));
    let expected = identities[0].as_ref().unwrap().as_ref().unwrap();
    assert!(
        identities
            .iter()
            .all(|identity| identity.as_ref().unwrap().as_ref().unwrap() == expected)
    );
    assert_eq!(
        after, before,
        "copy-source reads should not send standalone CLOSE requests"
    );
}

#[cfg(feature = "test-faults")]
#[test]
fn live_copy_source_close_lost_reply_keeps_read_progress_and_sibling() {
    use std::sync::atomic::Ordering;
    use vfsi_core::internal::faults::{FaultScript, OpenFaultPoint};
    use vfsi_core::{FailureState, IoProgress, TransportKind};

    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let (path, files) = sync_test_files(&mut fs, "copy-source-close-lost");
    fs.write_raw_impl(&files[0], 0, b"copy").unwrap();
    assert!(
        fs.vclose_owned_impl(files)
            .unwrap()
            .iter()
            .all(Result::is_ok)
    );

    let fault = Arc::new(FaultScript::one(
        OpenFaultPoint::AfterCloseReply { index: 0 },
        vfsi_core::internal::errors::transport(
            TransportKind::Timeout,
            "copy source CLOSE reply lost",
        ),
    ));
    fs.set_fault_injector(fault.clone());
    let inputs: [_; 2] = std::array::from_fn(|_| FileOperand::from_os_path(&path));
    let mut identities = [None, None];
    let before = fs.tree.close_submissions.load(Ordering::Relaxed);
    let reads = fs
        .read_copy_sources(&inputs, ReadAllOptions::default(), &mut identities)
        .unwrap();
    assert!(fault.is_consumed());
    let error = reads[0].as_ref().unwrap_err();
    assert_eq!(error.state(), FailureState::Unknown);
    assert_eq!(
        vfsi_core::transport_kind(error.cause()),
        Some(TransportKind::Timeout)
    );
    let Some(IoProgress::Read(read)) = error.progress() else {
        panic!("missing confirmed read progress");
    };
    assert_eq!(read.data(), Some(b"copy".as_slice()));
    assert_eq!(reads[1].as_ref().unwrap(), b"copy");
    assert!(identities[1].as_ref().unwrap().is_ok());
    assert!(fs.open_files.is_empty());
    assert_eq!(fs.deferred_closes.len(), 1);
    assert!(!fs.deferred_closes[0].can_attempt());
    fs.drain_deferred_closes().unwrap();
    assert_eq!(fs.tree.close_submissions.load(Ordering::Relaxed), before);
    fs.unlink_impl(&path).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn live_sync_status_failure_preserves_successful_siblings() {
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let (path, files) = sync_test_files(&mut fs, "closed-server-handle");
    let fd = files[1].fd().unwrap();
    let file_id = fs.open_files[&fd].file_id;
    fs.raw_close(file_id).unwrap();
    let outcomes = fs
        .vfsync_impl(&files, vfsi_core::api::SyncMode::All)
        .unwrap();
    assert_eq!(outcomes.len(), 3);
    assert!(outcomes[0].is_ok() && outcomes[2].is_ok());
    let error = outcomes[1].as_ref().unwrap_err();
    assert_eq!(error.state(), vfsi_core::FailureState::Failed);
    assert!(!vfsi_core::transport_kind(error.cause()).is_some());
    assert!(error.progress().is_none());
    // The test itself closed this server handle; retire that known-dead local
    // registration rather than treating it as an unconfirmed close owner.
    fs.open_files.remove(&fd).unwrap();
    assert!(
        fs.vclose_impl(&[files[0].clone(), files[2].clone()])
            .unwrap()
            .into_iter()
            .all(|result| result.is_ok())
    );
    fs.unlink_impl(&path).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn live_sync_distinguishes_unsubmitted_from_lost_reply_without_replay() {
    use vfsi_core::internal::faults::{FaultScript, OpenFaultPoint};
    for after in [false, true] {
        let Some(mut fs) = sync_test_backend() else {
            return;
        };
        let (path, files) = sync_test_files(&mut fs, if after { "lost" } else { "unsent" });
        let point = if after {
            OpenFaultPoint::AfterSyncReply { index: 1 }
        } else {
            OpenFaultPoint::BeforeSyncDispatch { index: 1 }
        };
        let script = std::sync::Arc::new(FaultScript::one(
            point.clone(),
            vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Other,
                "injected synchronization reply loss",
            ),
        ));
        fs.set_fault_injector(script.clone());
        let outcomes = fs
            .vfsync_impl(&files, vfsi_core::api::SyncMode::Data)
            .unwrap();
        assert!(outcomes[0].is_ok() && outcomes[2].is_ok());
        let error = outcomes[1].as_ref().unwrap_err();
        assert_eq!(
            error.state(),
            if after {
                vfsi_core::FailureState::Unknown
            } else {
                vfsi_core::FailureState::NotAttempted
            }
        );

        assert!(error.progress().is_none());
        assert!(script.is_consumed());
        assert_eq!(
            script
                .visited()
                .iter()
                .filter(|visited| **visited == point)
                .count(),
            1
        );
        assert!(
            fs.vclose_impl(&files)
                .unwrap()
                .into_iter()
                .all(|result| result.is_ok())
        );
        fs.unlink_impl(&path).unwrap();
    }
}

#[cfg(feature = "test-faults")]
#[test]
fn live_close_status_failure_preserves_successful_siblings() {
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let (path, files) = sync_test_files(&mut fs, "close-status");
    let fd = files[1].fd().unwrap();
    fs.raw_close(fs.open_files[&fd].file_id).unwrap();
    let outcomes = fs.vclose_impl(&files).unwrap();
    assert_eq!(outcomes.len(), 3);
    assert!(outcomes[0].is_ok() && outcomes[2].is_ok());
    assert_eq!(
        outcomes[1].as_ref().unwrap_err().state(),
        vfsi_core::FailureState::Failed
    );
    assert!(fs.open_files.is_empty());
    assert_eq!(fs.deferred_closes.len(), 1);
    let before = fs
        .tree
        .close_submissions
        .load(std::sync::atomic::Ordering::Relaxed);
    fs.drain_deferred_closes().unwrap();
    assert_eq!(
        fs.tree
            .close_submissions
            .load(std::sync::atomic::Ordering::Relaxed),
        before
    );
    fs.unlink_impl(&path).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn live_close_lost_reply_retains_only_uncertain_owner() {
    use vfsi_core::internal::faults::{FaultScript, OpenFaultPoint};
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let (path, files) = sync_test_files(&mut fs, "close-lost");
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::AfterCloseReply { index: 1 },
        vfsi_core::internal::errors::transport(vfsi_core::TransportKind::Other, "lost CLOSE reply"),
    ));
    fs.set_fault_injector(script.clone());
    let outcomes = fs.vclose_impl(&files).unwrap();
    assert!(script.is_consumed());
    assert!(outcomes[0].is_ok() && outcomes[2].is_ok());
    assert_eq!(
        outcomes[1].as_ref().unwrap_err().state(),
        vfsi_core::FailureState::Unknown
    );
    assert!(fs.open_files.is_empty());
    assert_eq!(fs.deferred_closes.len(), 1);
    assert!(!fs.deferred_closes[0].can_attempt());
    assert!(fs.read_raw_impl(&files[1], 0, 1).is_err());

    let lost_fd = files[1].fd().unwrap();
    fs.next_fd = lost_fd - 1;
    let replacement = fs.open_raw_impl(&path, libc::O_RDWR, 0o666).unwrap();
    assert_ne!(replacement.fd(), Some(lost_fd));
    fs.write_raw_impl(&replacement, 0, b"replacement").unwrap();
    // Model server FileId reuse deterministically: a replay of this quarantined
    // owner would close the healthy replacement handle.
    let replacement_id = fs.open_files[&replacement.fd().unwrap()].file_id;
    fs.deferred_closes[0].state = CloseState::NoReplay(replacement_id);
    let before = fs
        .tree
        .close_submissions
        .load(std::sync::atomic::Ordering::Relaxed);
    fs.drain_deferred_closes().unwrap();
    let retried = fs
        .vclose_impl(&[files[1].clone(), files[1].clone()])
        .unwrap();
    assert!(retried[0].is_ok());
    assert_eq!(
        retried[1].as_ref().unwrap_err().state(),
        vfsi_core::FailureState::NotAttempted
    );
    assert!(fs.close_receipts.is_empty());
    assert_eq!(fs.deferred_closes.len(), 1);
    fs.drain_deferred_closes().unwrap();
    assert_eq!(
        fs.tree
            .close_submissions
            .load(std::sync::atomic::Ordering::Relaxed),
        before
    );
    assert_eq!(
        fs.read_raw_impl(&replacement, 0, 11).unwrap(),
        b"replacement"
    );
    // Shutdown closes the replacement once and disconnects its original tree;
    // it must not replay the numerically identical quarantined CLOSE.
    fs.shutdown_inner().unwrap();
    assert_eq!(
        fs.tree
            .close_submissions
            .load(std::sync::atomic::Ordering::Relaxed),
        before + 1
    );
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    fs.unlink_impl(&path).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn live_serial_read_keeps_unsent_size_query_and_cursor() {
    use vfsi_core::{
        FailureState,
        internal::faults::{FaultScript, OpenFaultPoint},
    };

    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let (path, files) = sync_test_files(&mut fs, "unsent-size-query");
    fs.write_raw_impl(&files[0], 0, b"abc").unwrap();
    fs.seek_impl(&files[0], std::io::SeekFrom::Start(1))
        .unwrap();
    let fault = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeSizeQuery,
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Timeout,
            "size query rejected before submission",
        ),
    ));
    fs.set_fault_injector(fault.clone());
    let sent = fs.client.diagnostics().primary.metrics.requests_sent;
    let request = ReadOp::new(files[0].clone(), VfOffset::Cur, 1);
    let outcomes = fs.vread_impl(std::slice::from_ref(&request)).unwrap();
    assert!(fault.is_consumed());
    let error = outcomes[0].as_ref().unwrap_err();
    assert_eq!(error.state(), FailureState::NotAttempted);
    assert_eq!(error.progress(), None);
    assert_eq!(fs.client.diagnostics().primary.metrics.requests_sent, sent);
    assert_eq!(
        fs.seek_impl(&files[0], std::io::SeekFrom::Current(0))
            .unwrap(),
        1
    );

    let outcomes = fs.vread_impl(&[request]).unwrap();
    assert_eq!(outcomes[0].as_ref().unwrap().data, b"b");
    assert!(
        fs.vclose_owned_impl(files)
            .unwrap()
            .into_iter()
            .all(|outcome| outcome.is_ok())
    );
    fs.unlink_impl(&path).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn live_unsent_append_keeps_the_previous_cursor() {
    use vfsi_core::{
        FailureState,
        internal::faults::{FaultScript, OpenFaultPoint},
    };

    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let (path, files) = sync_test_files(&mut fs, "unsent-append-cursor");
    fs.write_raw_impl(&files[0], 0, b"abc").unwrap();
    let file = fs
        .open_raw_impl(&path, libc::O_RDWR | libc::O_APPEND, 0)
        .unwrap();
    fs.seek_impl(&file, std::io::SeekFrom::Start(1)).unwrap();
    let empty = fs
        .vwrite_impl(&[WriteOp::new(&file, VfOffset::Cur, b"".as_slice())])
        .unwrap();
    assert_eq!(empty[0].as_ref().unwrap().bytes_written, 0);
    assert_eq!(
        fs.seek_impl(&file, std::io::SeekFrom::Current(0)).unwrap(),
        1
    );
    let fault = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeWriteChunk { chunk: 0 },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Timeout,
            "WRITE rejected before submission",
        ),
    ));
    fs.set_fault_injector(fault.clone());
    let request = WriteOp::new(&file, VfOffset::Cur, b"x".as_slice());
    let outcomes = fs.vwrite_impl(&[request]).unwrap();
    assert!(fault.is_consumed());
    let error = outcomes[0].as_ref().unwrap_err();
    assert_eq!(error.state(), FailureState::Failed);
    assert_eq!(error.progress(), None);
    assert_eq!(
        fs.seek_impl(&file, std::io::SeekFrom::Current(0)).unwrap(),
        1
    );
    assert_eq!(fs.read_raw_impl(&files[0], 0, 8).unwrap(), b"abc");

    for (file, offset, expected) in [
        (&file, VfOffset::Cur, FailureState::Failed),
        (&files[0], VfOffset::At(0), FailureState::NotAttempted),
    ] {
        let fault = Arc::new(FaultScript::one(
            OpenFaultPoint::BeforeSyncDispatch { index: 0 },
            vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Timeout,
                "FLUSH rejected before submission",
            ),
        ));
        fs.set_fault_injector(fault.clone());
        let outcomes = fs
            .vwrite_impl(&[WriteOp::new(file, offset, b"".as_slice())])
            .unwrap();
        assert!(fault.is_consumed());
        let error = outcomes[0].as_ref().unwrap_err();
        assert_eq!(error.state(), expected);
        assert_eq!(error.progress(), None);
    }
    assert_eq!(
        fs.seek_impl(&file, std::io::SeekFrom::Current(0)).unwrap(),
        1
    );

    let outcomes = fs.vwrite_impl(&[request]).unwrap();
    let written = outcomes[0].as_ref().unwrap();
    assert_eq!(written.bytes_written, 1);
    assert_eq!(
        fs.seek_impl(&file, std::io::SeekFrom::Current(0)).unwrap(),
        4
    );
    assert_eq!(fs.read_raw_impl(&files[0], 0, 8).unwrap(), b"abcx");
    fs.close_impl(&file).unwrap();
    assert!(
        fs.vclose_owned_impl(files)
            .unwrap()
            .into_iter()
            .all(|outcome| outcome.is_ok())
    );
    fs.unlink_impl(&path).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn live_typed_smb_close_retry_retires_the_handle_without_replay() {
    use std::sync::atomic::Ordering;
    use vfsi_core::internal::faults::{FaultScript, OpenFaultPoint};
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let (path, files) = sync_test_files(&mut fs, "typed-close-retry");
    fs.vclose_owned_impl(files).unwrap();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::AfterCloseReply { index: 0 },
        vfsi_core::internal::errors::transport(vfsi_core::TransportKind::Other, "lost CLOSE reply"),
    ));
    fs.set_fault_injector(script.clone());
    let submissions = fs.tree.close_submissions.clone();
    let before = submissions.load(Ordering::Relaxed);
    let client = vfsi_sync::FsClient::new(fs);
    let mut file = client.open(&path).unwrap();
    assert!(file.try_close().is_err());
    assert!(script.is_consumed());
    assert!(!file.is_closed());
    assert_eq!(submissions.load(Ordering::Relaxed), before + 1);
    file.try_close().unwrap();
    assert!(file.is_closed());
    drop(file);
    let mut fs = client
        .into_inner()
        .expect("typed handle released its client");
    assert!(fs.close_receipts.is_empty());
    assert_eq!(submissions.load(Ordering::Relaxed), before + 1);
    fs.unlink_impl(&path).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn live_malformed_standalone_create_retires_the_original_session() {
    use vfsi_core::internal::faults::{FaultScript, OpenFaultPoint};
    use vfsi_core::{FailureState, TransportKind, transport_kind};
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let (path, files) = sync_test_files(&mut fs, "malformed-create");
    fs.vclose_owned_impl(files).unwrap();
    let missing = path.with_extension("missing");

    let missing_error = fs.open_raw_impl(&missing, libc::O_RDONLY, 0).unwrap_err();
    assert_eq!(missing_error.kind(), std::io::ErrorKind::NotFound);
    assert!(!fs.client.is_disconnected());
    let retained = fs.open_raw_impl(&path, libc::O_RDONLY, 0).unwrap();
    let old_tree = fs.tree.clone();
    let generation = fs.client.connection().generation();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::MalformedSmbCreateReply { index: 0 },
        std::io::Error::from_raw_os_error(libc::EIO),
    ));
    fs.set_fault_injector(script.clone());
    let error = fs.open_raw_impl(&path, libc::O_RDONLY, 0).unwrap_err();
    assert!(script.is_consumed());
    assert_eq!(transport_kind(&error), Some(TransportKind::InvalidReply));
    assert!(fs.client.is_disconnected());
    assert!(fs.read_raw_impl(&retained, 0, 1).is_err());
    let before = old_tree
        .close_submissions
        .load(std::sync::atomic::Ordering::Relaxed);
    fs.close_impl(&retained).unwrap();
    assert_eq!(
        old_tree
            .close_submissions
            .load(std::sync::atomic::Ordering::Relaxed),
        before
    );
    assert!(fs.open_files.is_empty());
    let request = OpenOp::for_positioned_io(&path, OpenFlags::READ);
    let opened = fs.vopen_impl(&[request]).unwrap().remove(0).unwrap();
    assert!(fs.client.connection().generation() > generation);
    fs.close_impl(&opened).unwrap();

    let mut fs = sync_test_backend().unwrap();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::MalformedSmbCreateReply { index: 2 },
        std::io::Error::from_raw_os_error(libc::EIO),
    ));
    fs.set_fault_injector(script.clone());
    let paths = [
        missing.as_path(),
        path.as_path(),
        path.as_path(),
        path.as_path(),
    ];
    let outcomes = fs
        .vopen_raw_impl(&paths, &[libc::O_RDONLY; 4], &[0; 4])
        .unwrap();
    assert!(script.is_consumed());
    let errors: Vec<_> = outcomes.into_iter().map(Result::unwrap_err).collect();
    assert_eq!(errors[0].cause().kind(), std::io::ErrorKind::NotFound);
    assert_eq!(errors[1].state(), FailureState::Failed);
    assert_eq!(
        transport_kind(errors[1].cause()),
        Some(TransportKind::Connection)
    );
    assert_eq!(errors[2].state(), FailureState::Unknown);
    assert_eq!(
        transport_kind(errors[2].cause()),
        Some(TransportKind::InvalidReply)
    );
    assert_eq!(errors[3].state(), FailureState::NotAttempted);
    assert!(fs.client.is_disconnected());
    assert!(fs.open_files.is_empty());
    sync_test_backend().unwrap().unlink_impl(&path).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn live_native_open_lost_reply_preserves_other_acquired_owners() {
    use vfsi_core::internal::faults::{FaultScript, OpenFaultPoint};
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let paths: Vec<_> = (0..3)
        .map(|index| PathBuf::from(format!("/vfsi-open-reply-{}-{index}", std::process::id())))
        .collect();
    let refs: Vec<_> = paths.iter().map(PathBuf::as_path).collect();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::AfterOpenReply { index: 1 },
        vfsi_core::internal::errors::transport(vfsi_core::TransportKind::Other, "lost OPEN reply"),
    ));
    fs.set_fault_injector(script.clone());
    let outcomes = fs
        .vopen_raw_impl(&refs, &[libc::O_CREAT | libc::O_RDWR; 3], &[0o666; 3])
        .unwrap();
    assert!(script.is_consumed());
    assert!(outcomes[0].is_ok() && outcomes[2].is_ok());
    assert_eq!(
        outcomes[1].as_ref().unwrap_err().state(),
        vfsi_core::FailureState::Unknown
    );
    assert_eq!(fs.open_files.len(), 2);
    assert!(
        fs.deferred_closes.is_empty(),
        "the known test-only resource was cleaned"
    );
    let files: Vec<_> = outcomes.into_iter().filter_map(Result::ok).collect();
    for file in &files {
        fs.write_raw_impl(file, 0, b"live").unwrap();
        assert_eq!(fs.read_raw_impl(file, 0, 4).unwrap(), b"live");
    }
    assert!(
        fs.vclose_impl(&files)
            .unwrap()
            .into_iter()
            .all(|result| result.is_ok())
    );
    for path in paths {
        fs.unlink_impl(&path).unwrap();
    }
}

#[cfg(feature = "test-faults")]
#[test]
fn live_native_open_aliases_continue_after_a_known_wire_failure() {
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let path = PathBuf::from(format!("/vfsi-open-aliases-{}", std::process::id()));
    let seed = fs
        .open_raw_impl(&path, libc::O_CREAT | libc::O_TRUNC | libc::O_RDWR, 0o666)
        .unwrap();
    fs.write_raw_impl(&seed, 0, b"seed").unwrap();
    fs.close_impl(&seed).unwrap();
    let outcomes = fs
        .vopen_raw_impl(
            &[&path, &path],
            &[libc::O_CREAT | libc::O_EXCL | libc::O_RDWR, libc::O_RDONLY],
            &[0o666; 2],
        )
        .unwrap();
    assert_eq!(outcomes.len(), 2);
    let mut outcomes = outcomes.into_iter();
    let error = outcomes.next().unwrap().unwrap_err();
    assert_eq!(error.state(), vfsi_core::FailureState::Failed);

    let file = outcomes.next().unwrap().unwrap();
    assert_eq!(fs.open_files.len(), 1);
    assert_eq!(fs.read_raw_impl(&file, 0, 4).unwrap(), b"seed");
    assert!(fs.vclose_impl(&[file]).unwrap()[0].is_ok());
    fs.unlink_impl(&path).unwrap();
}

fn write_test_frame(command: Command, status: NtStatus, count: Option<u32>) -> smb2::client::Frame {
    use smb2::pack::{Pack, WriteCursor};
    let mut header = smb2::msg::header::Header::new_request(command);
    header.status = status;
    let mut body = WriteCursor::new();
    if let Some(count) = count {
        WriteResponse {
            count,
            remaining: 0,
            write_channel_info_offset: 0,
            write_channel_info_length: 0,
        }
        .pack(&mut body);
    }
    smb2::client::Frame {
        header,
        body: body.into_inner(),
        raw: Vec::new(),
    }
}

#[test]
fn set_info_errors_retain_server_status_across_uncertain_close() {
    use vfsi_core::{FailureState, StatusCode};

    let rejected = || write_test_frame(Command::SetInfo, NtStatus::ACCESS_DENIED, None);
    let uncertain = OpError::unknown(
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Timeout,
            "lost CLOSE reply",
        ),
        None,
    );
    for (close, state) in [
        (Ok(()), FailureState::Failed),
        (Err(uncertain), FailureState::Unknown),
    ] {
        let error = finish_set_info(Ok(rejected()), close).unwrap_err();
        assert_eq!(error.state(), state);
        assert_eq!(
            vfsi_core::native_status(error.cause()),
            Some(StatusCode::Smb(NtStatus::ACCESS_DENIED.0))
        );
    }
}

#[test]
fn write_flush_decoder_retains_acknowledged_count_after_later_failures() {
    use vfsi_core::{FailureState, IoProgress};
    for mode in 0..3 {
        let mut responses = vec![Ok(write_test_frame(
            Command::Write,
            NtStatus::SUCCESS,
            Some(3),
        ))];
        match mode {
            0 => {}
            1 => responses.push(Err(SmbError::invalid_data("lost FLUSH reply"))),
            _ => responses.push(Ok(write_test_frame(
                Command::Flush,
                NtStatus::ACCESS_DENIED,
                None,
            ))),
        }
        let error = decode_write_flush(responses, 5).unwrap_err();
        assert_eq!(
            error.state(),
            if mode == 2 {
                FailureState::Failed
            } else {
                FailureState::Unknown
            }
        );
        assert_eq!(
            error.progress(),
            Some(&IoProgress::Write { bytes_written: 3 })
        );
    }
    for count in [0, 2, 5] {
        assert_eq!(
            decode_write_flush(
                vec![
                    Ok(write_test_frame(
                        Command::Write,
                        NtStatus::SUCCESS,
                        Some(count)
                    )),
                    Ok(write_test_frame(Command::Flush, NtStatus::SUCCESS, None)),
                ],
                5
            )
            .unwrap(),
            count as usize,
            "short writes remain short"
        );
    }
    for (status, count, state) in [
        (NtStatus::SUCCESS, Some(6), FailureState::Unknown),
        (NtStatus::SUCCESS, None, FailureState::Unknown),
        (NtStatus::ACCESS_DENIED, None, FailureState::Failed),
    ] {
        let error = decode_write_flush(
            vec![
                Ok(write_test_frame(Command::Write, status, count)),
                Ok(write_test_frame(Command::Flush, NtStatus::SUCCESS, None)),
            ],
            5,
        )
        .unwrap_err();
        assert_eq!(error.state(), state);
        assert!(
            error.progress().is_none(),
            "unvalidated WRITE counts must not become progress"
        );
    }
}

#[test]
fn truncated_write_compound_keeps_validated_count_and_cleanup_ownership() {
    use vfsi_core::{FailureState, IoProgress};
    for include_flush in [false, true] {
        let mut responses = vec![
            Ok(write_test_frame(Command::Create, NtStatus::SUCCESS, None)),
            Ok(write_test_frame(Command::Write, NtStatus::SUCCESS, Some(3))),
        ];
        if include_flush {
            responses.push(Ok(write_test_frame(
                Command::Flush,
                NtStatus::SUCCESS,
                None,
            )));
        }
        let decoded = decode_open_compound_responses::<_, SmbError>(
            responses,
            4,
            |_| Ok(COMPOUND_TEST_FILE_ID),
            |_| test_close_result(true),
            |error| smb_error(error, 0),
            || panic!("known FileId retains cleanup ownership"),
        )
        .unwrap();
        assert!(
            decoded.close_result.is_err(),
            "a short vector cannot prove CLOSE succeeded"
        );
        let result = decode_write_flush(decoded.operation_responses, 5);
        let mut deferred_close = None;
        let close =
            finish_compound_close(&mut deferred_close, decoded.file_id, decoded.close_result);
        let error = finish_write_result(result, close, decoded.cardinality_error).unwrap_err();
        assert_eq!(error.state(), FailureState::Unknown);
        assert_eq!(
            error.progress(),
            Some(&IoProgress::Write { bytes_written: 3 })
        );
        assert_eq!(
            deferred_close,
            Some(CloseState::NoReplay(COMPOUND_TEST_FILE_ID))
        );
    }
}

#[test]
fn write_cleanup_retains_prefix_and_primary_error_without_claiming_an_untouched_open() {
    use vfsi_core::{FailureState, IoProgress, OpError};
    for transport in [false, true] {
        let close = || {
            if transport {
                vfsi_core::internal::errors::transport(
                    vfsi_core::TransportKind::Other,
                    "close lost",
                )
            } else {
                std::io::Error::from_raw_os_error(libc::EIO)
            }
        };
        let error = finish_write_result(Ok(7), Err(wire_failure(close(), None)), None).unwrap_err();
        assert_eq!(
            error.state(),
            if transport {
                FailureState::Unknown
            } else {
                FailureState::Failed
            }
        );
        assert_eq!(
            error.progress(),
            Some(&IoProgress::Write { bytes_written: 7 })
        );
        let original = OpError::failed(
            std::io::Error::from_raw_os_error(libc::ENOSPC),
            Some(IoProgress::Write { bytes_written: 2 }),
        );
        let error =
            finish_write_result(Err(original), Err(wire_failure(close(), None)), None).unwrap_err();
        assert_eq!(test_native_code(error.cause()), libc::ENOSPC as u32);
        assert_eq!(
            error.state(),
            if transport {
                FailureState::Unknown
            } else {
                FailureState::Failed
            }
        );
        assert_eq!(
            error.progress(),
            Some(&IoProgress::Write { bytes_written: 2 })
        );
    }
    let error = finish_write_result(
        Err(OpError::not_attempted(std::io::Error::from_raw_os_error(
            libc::EOVERFLOW,
        ))),
        Ok(()),
        None,
    )
    .unwrap_err();
    assert_eq!(
        error.state(),
        FailureState::Failed,
        "CREATE already executed"
    );
    assert!(error.progress().is_none());
    assert_eq!(finish_write_result(Ok(5), Ok(()), None).unwrap(), 5);
}

#[cfg(feature = "test-faults")]
#[test]
fn live_serial_writes_stop_after_an_uncertain_reply_on_a_live_connection() {
    use vfsi_core::internal::faults::{FaultScript, OpenFaultPoint};
    use vfsi_core::{FailureState, IoProgress, TransportKind};
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let chunk_size = fs.client.params().unwrap().max_write_size as usize;
    let path = PathBuf::from(format!("/vfsi-serial-write-reply-{}", std::process::id()));
    let data = vec![b'a'; chunk_size + 5];
    for chunk in 0..2 {
        let file = fs
            .open_raw_impl(&path, libc::O_CREAT | libc::O_TRUNC | libc::O_RDWR, 0o666)
            .unwrap();
        let fault = Arc::new(FaultScript::one(
            OpenFaultPoint::AfterWriteReply { chunk },
            vfsi_core::internal::errors::transport(
                TransportKind::Timeout,
                "timed out waiting for WRITE reply",
            ),
        ));
        fs.set_fault_injector(fault.clone());
        let results = fs
            .write_results(&[
                WriteOp::new(&file, VfOffset::Cur, data.as_slice()),
                WriteOp::new(&file, VfOffset::Cur, b"late".as_slice()),
                WriteOp::at(&FileOperand::from_fd(i32::MAX), 0, b"bad".as_slice()),
                WriteOp::at(&FileOperand::Saved, 0, b"bad".as_slice()),
                WriteOp::at(&file, u64::MAX, b"overflow".as_slice()),
                WriteOp::at(
                    &FileOperand::from_os_path(&path),
                    u64::MAX,
                    b"overflow".as_slice(),
                ),
            ])
            .unwrap();
        assert_eq!(results.len(), 6);
        for error in results[2..]
            .iter()
            .map(|result| result.as_ref().unwrap_err())
        {
            assert_eq!(error.state(), FailureState::NotAttempted);
        }
        assert_eq!(
            results[2].as_ref().unwrap_err().cause().raw_os_error(),
            Some(libc::EBADF)
        );
        assert_eq!(
            results[3].as_ref().unwrap_err().cause().kind(),
            std::io::ErrorKind::Unsupported
        );
        for error in results[4..]
            .iter()
            .map(|result| result.as_ref().unwrap_err())
        {
            assert_eq!(error.cause().raw_os_error(), Some(libc::EOVERFLOW));
        }
        assert!(fault.is_consumed());
        assert!(!fs.client.is_disconnected());
        let first = results[0].as_ref().unwrap_err();
        let second = results[1].as_ref().unwrap_err();
        assert_eq!(first.state(), FailureState::Unknown);
        assert_eq!(second.state(), FailureState::NotAttempted);
        for error in [first, second] {
            assert_eq!(
                vfsi_core::transport_kind(error.cause()),
                Some(TransportKind::Timeout)
            );
        }
        let confirmed = chunk * chunk_size;
        assert_eq!(
            first.progress(),
            (chunk != 0).then_some(&IoProgress::Write {
                bytes_written: confirmed
            })
        );
        assert!(second.progress().is_none());
        assert_eq!(
            fs.seek_raw_impl(&file, 0, SeekFrom::Cur).unwrap(),
            confirmed as i64
        );
        let on_disk = fs.read_raw_impl(&file, 0, data.len()).unwrap();
        let expected = if chunk == 0 { chunk_size } else { data.len() };
        assert_eq!(on_disk, data[..expected]);
        fs.close_impl(&file).unwrap();
    }
    fs.unlink_impl(&path).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn live_raw_descriptor_and_path_writes_retain_prefixes_and_cursors_without_replay() {
    use vfsi_core::internal::faults::{FaultScript, OpenFaultPoint};
    use vfsi_core::{FailureState, IoProgress};
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let max_write = fs.client.params().unwrap().max_write_size as usize;
    assert!(max_write > 0 && max_write <= 16 * 1024 * 1024);
    let data: Vec<_> = (0..max_write + 17)
        .map(|index| (index % 251) as u8)
        .collect();
    for mode in 0..3 {
        for boundary in 0..3 {
            for transport in [false, true] {
                let path = format!(
                    "/vfsi-rich-write-{}-{mode}-{boundary}-{transport}",
                    std::process::id()
                );
                let file = fs
                    .open_raw_impl(
                        Path::new(&path),
                        libc::O_CREAT | libc::O_TRUNC | libc::O_RDWR,
                        0o666,
                    )
                    .unwrap();
                let point = match boundary {
                    0 => OpenFaultPoint::BeforeWriteChunk { chunk: 0 },
                    1 => OpenFaultPoint::BeforeWriteChunk { chunk: 1 },
                    _ => OpenFaultPoint::AfterWriteChunk { chunk: 0 },
                };
                let fault = Arc::new(FaultScript::one(
                    point,
                    if transport {
                        vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Other,
                            "injected WRITE boundary failure",
                        )
                    } else {
                        std::io::Error::from_raw_os_error(libc::ENOSPC)
                    },
                ));
                fs.set_fault_injector(fault.clone());
                let error = match mode {
                    0 => {
                        let id = fs.open_files[&file.fd().unwrap()].file_id;
                        fs.raw_write(id, 0, &data).unwrap_err()
                    }
                    1 => fs
                        .write_one(WriteOp::new(&file, VfOffset::Cur, data.as_slice()))
                        .unwrap_err(),
                    _ => fs
                        .compound_write_path(&path, 0, &data, false, false)
                        .unwrap_err(),
                };
                assert!(fault.is_consumed());
                assert_eq!(
                    error.state(),
                    if boundary == 0 && mode != 2 {
                        FailureState::NotAttempted
                    } else {
                        FailureState::Failed
                    }
                );
                assert_eq!(
                    vfsi_core::transport_kind(error.cause()).is_some(),
                    transport
                );

                let confirmed = if boundary == 0 { 0 } else { max_write };
                assert_eq!(
                    error.progress(),
                    (confirmed != 0).then_some(&IoProgress::Write {
                        bytes_written: confirmed
                    })
                );
                assert_eq!(
                    fs.seek_raw_impl(&file, 0, SeekFrom::Cur).unwrap(),
                    if mode == 1 { confirmed as i64 } else { 0 }
                );
                assert_eq!(
                    fs.read_raw_impl(&file, 0, data.len()).unwrap(),
                    data[..confirmed]
                );
                assert!(fs.deferred_closes.is_empty());
                assert_eq!(
                    fault
                        .visited()
                        .iter()
                        .filter(|point| matches!(point, OpenFaultPoint::AfterWriteChunk { .. }))
                        .count(),
                    usize::from(boundary != 0),
                    "no replay and no second write"
                );
                fs.close_impl(&file).unwrap();
                fs.unlink_impl(Path::new(&path)).unwrap();
            }
        }
    }
}

#[cfg(feature = "test-faults")]
#[test]
fn live_vector_write_results_keep_successes_after_invalid_and_missing_inputs() {
    use vfsi_core::FailureState;
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let paths: Vec<_> = (0..2)
        .map(|index| PathBuf::from(format!("/vfsi-write-vector-{}-{index}", std::process::id())))
        .collect();
    let files: Vec<_> = paths
        .iter()
        .map(|path| {
            fs.open_raw_impl(path, libc::O_CREAT | libc::O_TRUNC | libc::O_RDWR, 0o666)
                .unwrap()
        })
        .collect();
    let invalid = FileOperand::from_fd(i32::MAX);
    let missing_path = format!("/vfsi-write-missing-{}", std::process::id());
    let missing = FileOperand::from_path(&missing_path);
    let writes = [
        WriteOp::at(&files[0], 0, b"abc".as_slice()),
        WriteOp::at(&invalid, 0, b"bad".as_slice()),
        WriteOp::at(&missing, 0, b"bad".as_slice()),
        WriteOp::at(&files[1], 0, b"xyz".as_slice()),
    ];
    assert!(fs.write_results(&[]).unwrap().is_empty());
    let results = fs.write_results(&writes).unwrap();
    assert_eq!(results.len(), writes.len());
    for index in [0, 3] {
        assert_eq!(results[index].as_ref().unwrap().bytes_written, 3);
    }
    for (index, state) in [(1, FailureState::NotAttempted), (2, FailureState::Failed)] {
        let error = results[index].as_ref().unwrap_err();
        assert_eq!(error.state(), state);

        assert!(error.progress().is_none());
    }
    assert_eq!(fs.read_raw_impl(&files[0], 0, 3).unwrap(), b"abc");
    assert_eq!(fs.read_raw_impl(&files[1], 0, 3).unwrap(), b"xyz");
    let existing_path = FileOperand::from_os_path(&paths[0]);
    let invalid_mutations = [
        WriteOp::at(&existing_path, u64::MAX, b"bad".as_slice())
            .with_creation()
            .with_truncate(),
        WriteOp::at(&missing, u64::MAX, b"bad".as_slice())
            .with_creation()
            .with_truncate(),
        WriteOp::at(&files[1], 0, b"END".as_slice()),
    ];
    let results = fs.write_results(&invalid_mutations).unwrap();
    for result in &results[..2] {
        let error = result.as_ref().unwrap_err();
        assert_eq!(error.state(), FailureState::NotAttempted);
        assert_eq!(test_native_code(error.cause()), libc::EOVERFLOW as u32);
        assert!(error.progress().is_none());
    }
    assert!(results[2].is_ok());
    assert_eq!(
        fs.read_raw_impl(&files[0], 0, 16).unwrap(),
        b"abc",
        "invalid write must not truncate"
    );
    assert_eq!(fs.read_raw_impl(&files[1], 0, 3).unwrap(), b"END");
    assert!(
        !fs.exists_impl(Path::new(&missing_path)).unwrap(),
        "invalid write must not create"
    );
    assert!(fs.deferred_closes.is_empty());
    assert!(fs.vclose_impl(&files).unwrap().iter().all(Result::is_ok));
    for path in &paths {
        fs.unlink_impl(path).unwrap();
    }
}

#[cfg(all(feature = "test-faults", unix))]
#[test]
fn live_concurrent_write_results_isolate_rejections_and_preserve_wire_failures() {
    use std::os::unix::fs::PermissionsExt;
    use vfsi_core::FailureState;
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let paths: Vec<_> = (0..3)
        .map(|index| {
            PathBuf::from(format!(
                "/vfsi-concurrent-write-{}-{index}",
                std::process::id()
            ))
        })
        .collect();
    let files: Vec<_> = paths
        .iter()
        .map(|path| {
            let file = fs
                .open_raw_impl(path, libc::O_CREAT | libc::O_TRUNC | libc::O_RDWR, 0o666)
                .unwrap();
            fs.write_raw_impl(&file, 0, b"old").unwrap();
            file
        })
        .collect();
    let operands: Vec<_> = paths
        .iter()
        .map(|path| FileOperand::from_os_path(path))
        .collect();
    let invalid = FileOperand::from_path_bytes(&[0xff]);
    let writes = [
        WriteOp::at(&operands[0], 0, b"abc".as_slice()),
        WriteOp::at(&invalid, 0, b"bad".as_slice()),
        WriteOp::at(&operands[1], u64::MAX, b"bad".as_slice()),
        WriteOp::at(&operands[2], 0, b"xyz".as_slice()),
    ];
    let results = fs.write_results(&writes).unwrap();
    assert!(
        fs.last_writev_was_concurrent,
        "healthy paths retain concurrent dispatch"
    );
    assert_eq!(results.len(), writes.len());
    for index in [0, 3] {
        assert_eq!(results[index].as_ref().unwrap().bytes_written, 3);
        assert_eq!(results[index].as_ref().unwrap().file, *writes[index].file());
    }
    for (index, code) in [(1, libc::EILSEQ), (2, libc::EOVERFLOW)] {
        let error = results[index].as_ref().unwrap_err();
        assert_eq!(error.state(), FailureState::NotAttempted);
        assert_eq!(test_native_code(error.cause()), code as u32);

        assert!(error.progress().is_none());
    }
    assert_eq!(fs.read_raw_impl(&files[0], 0, 3).unwrap(), b"abc");
    assert_eq!(fs.read_raw_impl(&files[1], 0, 3).unwrap(), b"old");
    assert_eq!(fs.read_raw_impl(&files[2], 0, 3).unwrap(), b"xyz");
    assert!(fs.vclose_impl(&files).unwrap().iter().all(Result::is_ok));
    // The managed fixture exposes its backing tree for deterministic ACL failure.
    // External fixtures still exercise the rejection/concurrent-success cases above.
    if let Ok(root) = std::env::var("VFSI_SMB_LOCAL_ROOT") {
        let denied = Path::new(&root).join(paths[1].strip_prefix("/").unwrap());
        // Own the ACL fixture locally: CI's SMB account need not be the runner.
        std::fs::remove_file(&denied).unwrap();
        std::fs::write(&denied, b"old").unwrap();
        std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o444)).unwrap();
        let writes: Vec<_> = operands
            .iter()
            .map(|file| WriteOp::at(file, 0, b"NEW".as_slice()))
            .collect();
        let results = fs.write_results(&writes).unwrap();
        std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(fs.last_writev_was_concurrent);
        assert_eq!(results.len(), 3);
        assert!(results[0].is_ok() && results[2].is_ok());
        let error = results[1].as_ref().unwrap_err();
        assert_eq!(error.state(), FailureState::Failed);
        assert!(matches!(
            vfsi_core::native_status(error.cause()),
            Some(vfsi_core::StatusCode::Smb(_))
        ));

        assert!(error.progress().is_none());
        for (index, path) in paths.iter().enumerate() {
            let file = fs.open_raw_impl(path, libc::O_RDONLY, 0).unwrap();
            assert_eq!(
                fs.read_raw_impl(&file, 0, 3).unwrap(),
                if index == 1 { b"old" } else { b"NEW" }
            );
            fs.close_impl(&file).unwrap();
        }
    }
    assert!(fs.deferred_closes.is_empty());
    for path in &paths {
        fs.unlink_impl(path).unwrap();
    }
}

#[cfg(feature = "test-faults")]
#[test]
fn live_setattrs_size_and_times_use_one_retained_object() {
    use vfsi_core::internal::faults::{FaultInjector, OpenFaultPoint};

    struct ReplacePath {
        source: PathBuf,
        saved: PathBuf,
    }
    impl FaultInjector for ReplacePath {
        fn check(&self, point: &OpenFaultPoint) -> VfResult<()> {
            if *point == OpenFaultPoint::AfterSmbSetSize {
                std::fs::rename(&self.source, &self.saved).unwrap();
                std::fs::write(&self.source, b"replacement").unwrap();
            }
            Ok(())
        }
    }

    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let Ok(backing) = std::env::var("VFSI_SMB_LOCAL_ROOT") else {
        assert_ne!(std::env::var("VFSI_SMB_REQUIRED").as_deref(), Ok("1"));
        eprintln!("skipping SMB integration test: VFSI_SMB_LOCAL_ROOT not set");
        return;
    };
    let path = PathBuf::from(format!("/setattrs-retained-{}", std::process::id()));
    let source = Path::new(&backing).join(path.strip_prefix("/").unwrap());
    let saved = source.with_extension("saved");
    // Let Samba set the initial ownership for guest and authenticated shares.
    let file = fs
        .open_raw_impl(&path, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o666)
        .unwrap();
    fs.write_raw_impl(&file, 0, b"original").unwrap();
    fs.close_impl(&file).unwrap();
    let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
    fs.set_fault_injector(Arc::new(ReplacePath {
        source: source.clone(),
        saved: saved.clone(),
    }));

    let updates = [SetAttrsOp::new(vfsi_core::Target::Path(&path))
        .len(2)
        .modified(modified)];
    let result = fs.vsetattrs_impl(&updates).unwrap();
    assert!(result[0].is_ok(), "{:?}", result[0]);
    let source_data = std::fs::read(&source).unwrap();
    let saved_data = std::fs::read(&saved).unwrap();
    let source_modified = std::fs::metadata(&source).unwrap().modified().unwrap();
    let saved_modified = std::fs::metadata(&saved).unwrap().modified().unwrap();
    std::fs::remove_file(source).unwrap();
    std::fs::remove_file(saved).unwrap();
    assert_eq!(source_data, b"replacement");
    assert_eq!(saved_data, b"or");
    assert_eq!(saved_modified, modified);
    assert_ne!(source_modified, modified);
}

#[test]
fn live_setattrs_preserves_unrequested_timestamps() {
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let path = PathBuf::from(format!("/setattrs-timestamps-{}", std::process::id()));
    let file = fs
        .open_raw_impl(&path, libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, 0o666)
        .unwrap();
    fs.write_raw_impl(&file, 0, b"keep").unwrap();
    fs.close_impl(&file).unwrap();

    let update = |masks, atime_sec, mtime_sec| VfAttrs {
        file: FileOperand::from_os_path(&path),
        masks,
        atime_sec,
        mtime_sec,
        ..Default::default()
    };
    for (attrs, expected) in [
        (
            update(
                AttrMask::ATIME | AttrMask::MTIME,
                1_600_000_001,
                1_600_000_002,
            ),
            (1_600_000_001, 1_600_000_002),
        ),
        (
            update(AttrMask::ATIME, 1_600_000_003, 0),
            (1_600_000_003, 1_600_000_002),
        ),
        (
            update(AttrMask::MTIME, 0, 1_600_000_004),
            (1_600_000_003, 1_600_000_004),
        ),
    ] {
        assert!(fs.vsetattrs_raw_impl(&[attrs]).unwrap()[0].is_ok());
        let queried = AttrMask::ATIME | AttrMask::MTIME | AttrMask::SIZE;
        let mut observed = [update(queried, 0, 0)];
        assert!(fs.vgetattrs_impl(&mut observed).unwrap()[0].is_ok());
        let [observed] = observed;
        assert!(observed.returned.contains(queried));
        assert_eq!((observed.atime_sec, observed.mtime_sec), expected);
        assert_eq!(observed.size, 4);
    }
    fs.unlink_impl(&path).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn live_setattrs_leaves_siblings_eligible_after_unsent_set_info() {
    use vfsi_core::{
        FailureState,
        internal::faults::{FaultScript, OpenFaultPoint},
    };

    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let root = PathBuf::from(format!("/vfsi-setattrs-admission-{}", std::process::id()));
    fs.ensure_dir_impl(&root, 0o777).unwrap();
    let paths = [root.join("first"), root.join("second")];
    let files: Vec<_> = paths
        .iter()
        .map(|path| {
            let file = fs
                .open_raw_impl(path, libc::O_CREAT | libc::O_RDWR, 0o666)
                .unwrap();
            fs.write_raw_impl(&file, 0, b"original").unwrap();
            file
        })
        .collect();
    let updates: Vec<_> = files
        .iter()
        .cloned()
        .map(|file| VfAttrs {
            file,
            masks: AttrMask::SIZE,
            size: 2,
            ..VfAttrs::default()
        })
        .collect();
    let unsent = || {
        Arc::new(FaultScript::one(
            OpenFaultPoint::BeforeSmbSetInfo { index: 0 },
            vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Timeout,
                "SET_INFO rejected before submission",
            ),
        ))
    };
    let fault = unsent();
    fs.set_fault_injector(fault.clone());
    let outcomes = fs.vsetattrs_raw_impl(&updates).unwrap();
    assert!(fault.is_consumed());
    assert_eq!(
        outcomes[0].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    assert!(outcomes[1].is_ok());
    assert_eq!(fs.read_raw_impl(&files[0], 0, 8).unwrap(), b"original");
    assert_eq!(fs.read_raw_impl(&files[1], 0, 8).unwrap(), b"or");

    // Path timestamps open a temporary handle first. An unsent SET_INFO is
    // still a definite failure, but that logical input has started.
    let fault = unsent();
    fs.set_fault_injector(fault.clone());
    let updates = [&paths[0], &root].map(|path| VfAttrs {
        file: FileOperand::from_os_path(path),
        masks: AttrMask::MTIME,
        mtime_sec: 1_700_000_000,
        ..VfAttrs::default()
    });
    let outcomes = fs.vsetattrs_raw_impl(&updates).unwrap();
    assert!(fault.is_consumed());
    assert_eq!(
        outcomes[0].as_ref().unwrap_err().state(),
        FailureState::Failed
    );
    assert!(outcomes[1].is_ok());

    assert!(
        fs.vclose_owned_impl(files)
            .unwrap()
            .into_iter()
            .all(|outcome| outcome.is_ok())
    );
    for path in paths {
        fs.unlink_impl(&path).unwrap();
    }
    fs.unlink_impl(&root).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn live_setattrs_isolates_unsupported_missing_and_closed_inputs() {
    use vfsi_core::FailureState;
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let prefix = format!("/vfsi-setattrs-{}", std::process::id());
    let paths: Vec<_> = (0..3)
        .map(|index| PathBuf::from(format!("{prefix}-{index}")))
        .collect();
    let mut files = Vec::new();
    for path in &paths {
        let file = fs
            .open_raw_impl(path, libc::O_CREAT | libc::O_TRUNC | libc::O_RDWR, 0o666)
            .unwrap();
        fs.write_raw_impl(&file, 0, b"original").unwrap();
        files.push(file);
    }
    let missing = PathBuf::from(format!("{prefix}-missing"));
    let updates = [
        VfAttrs {
            file: files[0].clone(),
            masks: AttrMask::SIZE,
            size: 1,
            ..Default::default()
        },
        VfAttrs {
            file: files[1].clone(),
            masks: AttrMask::MODE,
            mode: 0o600,
            ..Default::default()
        },
        VfAttrs {
            file: FileOperand::from_os_path(&missing),
            masks: AttrMask::SIZE,
            size: 1,
            ..Default::default()
        },
        VfAttrs {
            file: files[2].clone(),
            masks: AttrMask::SIZE,
            size: 3,
            ..Default::default()
        },
    ];
    let results = fs.vsetattrs_raw_impl(&updates).unwrap();
    assert_eq!(results.len(), 4);
    assert!(results[0].is_ok() && results[3].is_ok());
    assert_eq!(
        results[1].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    assert_eq!(
        results[2].as_ref().unwrap_err().state(),
        FailureState::Failed
    );
    assert_eq!(
        results[2].as_ref().unwrap_err().cause().kind(),
        std::io::ErrorKind::NotFound
    );
    for result in [&results[1], &results[2]] {
        let error = result.as_ref().unwrap_err();

        assert!(error.progress().is_none());
    }
    assert_eq!(fs.read_raw_impl(&files[0], 0, 8).unwrap(), b"o");
    assert_eq!(fs.read_raw_impl(&files[1], 0, 8).unwrap(), b"original");
    assert_eq!(fs.read_raw_impl(&files[2], 0, 8).unwrap(), b"ori");
    let nofollow = fs
        .vsetattrs_raw_nofollow_impl(&[
            VfAttrs {
                file: files[0].clone(),
                ..Default::default()
            },
            updates[0].clone(),
            VfAttrs {
                file: files[2].clone(),
                ..Default::default()
            },
        ])
        .unwrap();
    assert!(nofollow[0].is_ok() && nofollow[2].is_ok());
    assert_eq!(
        nofollow[1].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    let typed = fs
        .vsetattrs_impl(&[
            SetAttrsOp::new(vfsi_core::Target::Path(paths[1].as_path()))
                .len(1)
                .with_follow_final_symlink(false),
            SetAttrsOp::file(&files[0])
                .len(0)
                .with_follow_final_symlink(false),
            SetAttrsOp::file(&files[2])
                .len(2)
                .with_follow_final_symlink(false),
            SetAttrsOp::new(vfsi_core::Target::Path(paths[1].as_path())).len(4),
        ])
        .unwrap();
    assert_eq!(typed.len(), 4);
    assert_eq!(
        typed[0].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    assert!(typed[0].as_ref().unwrap_err().cause().kind() == std::io::ErrorKind::Unsupported);
    assert!(typed[1..].iter().all(Result::is_ok));
    assert_eq!(fs.read_raw_impl(&files[0], 0, 8).unwrap(), b"");
    assert_eq!(fs.read_raw_impl(&files[1], 0, 8).unwrap(), b"orig");
    assert_eq!(fs.read_raw_impl(&files[2], 0, 8).unwrap(), b"or");
    assert!(fs.vclose_impl(&files).unwrap().iter().all(Result::is_ok));
    let closed = fs.vsetattrs_raw_impl(&updates[..1]).unwrap();
    assert_eq!(
        test_native_code(closed[0].as_ref().unwrap_err().cause()),
        libc::EBADF as u32
    );
    for path in &paths {
        fs.unlink_impl(path).unwrap();
    }
}

#[cfg(feature = "test-faults")]
#[test]
fn live_rename_preserves_independent_results_replacement_and_cleanup() {
    use vfsi_core::{
        FailureState,
        internal::faults::{FaultScript, OpenFaultPoint},
    };
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let prefix = format!("/vfsi-rename-outcomes-{}", std::process::id());
    let source: Vec<_> = (0..3)
        .map(|i| PathBuf::from(format!("{prefix}-src-{i}")))
        .collect();
    let target: Vec<_> = (0..5)
        .map(|i| PathBuf::from(format!("{prefix}-dst-{i}")))
        .collect();
    for (index, path) in source.iter().enumerate() {
        let file = fs
            .open_raw_impl(path, libc::O_CREAT | libc::O_TRUNC | libc::O_RDWR, 0o666)
            .unwrap();
        fs.write_raw_impl(&file, 0, format!("source-{index}").as_bytes())
            .unwrap();
        fs.close_impl(&file).unwrap();
    }
    let old = fs
        .open_raw_impl(
            &target[0],
            libc::O_CREAT | libc::O_TRUNC | libc::O_RDWR,
            0o666,
        )
        .unwrap();
    fs.write_raw_impl(&old, 0, b"replace-me").unwrap();
    fs.close_impl(&old).unwrap();
    fs.mkdir_raw_impl(&target[4], 0o777).unwrap();
    let fault = Arc::new(FaultScript::new([]));
    fs.set_fault_injector(fault.clone());
    assert!(fs.vrename_impl(&[]).unwrap().is_empty());
    let path = FileOperand::from_os_path;
    let results = fs
        .vrename_impl(&[
            (path(&source[0]), path(&target[0])),
            (
                FileOperand::from_path(&format!("{prefix}-missing")),
                path(&target[1]),
            ),
            (path(&source[2]), path(&target[2])),
            (FileOperand::from_fd(i32::MAX), path(&target[3])),
            (path(&source[1]), path(&target[4])),
        ])
        .unwrap();
    assert_eq!(results.len(), 5);
    assert!(results[0].is_ok() && results[2].is_ok());
    assert_eq!(
        results[1].as_ref().unwrap_err().state(),
        FailureState::Failed
    );
    assert_eq!(
        results[1].as_ref().unwrap_err().cause().kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(
        results[3].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    assert_eq!(
        test_native_code(results[3].as_ref().unwrap_err().cause()),
        libc::EBADF as u32
    );
    assert_eq!(
        results[4].as_ref().unwrap_err().state(),
        FailureState::Failed
    );
    for index in [1, 3, 4] {
        assert!(results[index].as_ref().unwrap_err().progress().is_none());
    }
    assert_eq!(
        fault
            .visited()
            .iter()
            .filter(|point| matches!(point, OpenFaultPoint::BeforeRenameCompound { .. }))
            .count(),
        4
    );
    assert!(
        fs.deferred_closes.is_empty(),
        "failed SET_INFO must close its acquired temporary owner"
    );
    for index in [0, 2] {
        let file = fs.open_raw_impl(&target[index], libc::O_RDONLY, 0).unwrap();
        assert_eq!(
            fs.read_raw_impl(&file, 0, 32).unwrap(),
            format!("source-{index}").as_bytes()
        );
        fs.close_impl(&file).unwrap();
        assert!(!fs.exists_impl(&source[index]).unwrap());
        fs.unlink_impl(&target[index]).unwrap();
    }
    assert!(fs.exists_impl(&source[1]).unwrap());
    fs.unlink_impl(&source[1]).unwrap();
    fs.remove_impl(&target[4], false).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn live_rename_faults_distinguish_unsubmitted_from_unknown_without_replay() {
    use vfsi_core::{
        FailureState, TransportKind,
        internal::faults::{FaultScript, OpenFaultPoint},
    };
    for after in [false, true] {
        let Some(mut fs) = sync_test_backend() else {
            return;
        };
        let prefix = format!("/vfsi-rename-fault-{}-{after}", std::process::id());
        let sources: Vec<_> = (0..3)
            .map(|i| PathBuf::from(format!("{prefix}-src-{i}")))
            .collect();
        let targets: Vec<_> = (0..3)
            .map(|i| PathBuf::from(format!("{prefix}-dst-{i}")))
            .collect();
        for path in &sources {
            let file = fs
                .open_raw_impl(path, libc::O_CREAT | libc::O_TRUNC | libc::O_RDWR, 0o666)
                .unwrap();
            fs.close_impl(&file).unwrap();
        }
        let point = if after {
            OpenFaultPoint::AfterRenameCompoundReply { first: 1 }
        } else {
            OpenFaultPoint::BeforeRenameCompound { first: 1 }
        };
        let fault = Arc::new(FaultScript::one(
            point.clone(),
            vfsi_core::internal::errors::transport(
                TransportKind::Timeout,
                "selected rename reply unavailable",
            ),
        ));
        fs.set_fault_injector(fault.clone());
        let pairs: Vec<_> = sources
            .iter()
            .zip(&targets)
            .map(|(a, b)| (FileOperand::from_os_path(a), FileOperand::from_os_path(b)))
            .collect();
        let results = fs.vrename_impl(&pairs).unwrap();
        assert!(results[0].is_ok() && results[2].is_ok());
        let error = results[1].as_ref().unwrap_err();
        assert_eq!(
            error.state(),
            if after {
                FailureState::Unknown
            } else {
                FailureState::NotAttempted
            }
        );
        assert_eq!(
            vfsi_core::transport_kind(error.cause()),
            Some(TransportKind::Timeout)
        );

        assert!(error.progress().is_none());
        assert!(fault.is_consumed());
        assert_eq!(
            fault
                .visited()
                .iter()
                .filter(|visited| **visited == point)
                .count(),
            1
        );
        assert!(fs.deferred_closes.is_empty());
        for index in 0..3 {
            let changed = after || index != 1;
            assert_eq!(fs.exists_impl(&sources[index]).unwrap(), !changed);
            assert_eq!(fs.exists_impl(&targets[index]).unwrap(), changed);
            fs.unlink_impl(if changed {
                &targets[index]
            } else {
                &sources[index]
            })
            .unwrap();
        }
    }
}

#[cfg(all(feature = "test-faults", feature = "server-copy"))]
#[test]
fn live_server_copy_keeps_acknowledged_waves_without_fallback_or_replay() {
    use vfsi_core::{
        FailureState,
        internal::faults::{FaultScript, OpenFaultPoint},
    };
    for lost in [false, true] {
        let Some(mut fs) = sync_test_backend() else {
            return;
        };
        assert!(fs.server_copy_enabled);
        let root = PathBuf::from(format!("/copy-wave-{}-{lost}", std::process::id()));
        fs.ensure_dir_impl(&root, 0o777).unwrap();
        let sources: Vec<_> = (0..3).map(|i| root.join(format!("source-{i}"))).collect();
        let targets: Vec<_> = (0..3).map(|i| root.join(format!("target-{i}"))).collect();
        let data = vec![b'S'; 17 << 20];
        for (index, source) in sources.iter().enumerate() {
            let file = fs
                .open_raw_impl(source, libc::O_CREAT | libc::O_TRUNC | libc::O_RDWR, 0o666)
                .unwrap();
            fs.write_raw_impl(&file, 0, if index == 1 { &data } else { b"small" })
                .unwrap();
            fs.close_impl(&file).unwrap();
        }
        let target = fs
            .open_raw_impl(
                &targets[1],
                libc::O_CREAT | libc::O_TRUNC | libc::O_RDWR,
                0o666,
            )
            .unwrap();
        fs.write_raw_impl(&target, 0, &vec![b'T'; 18 << 20])
            .unwrap();
        fs.close_impl(&target).unwrap();
        let point = if lost {
            OpenFaultPoint::AfterSmbCopyReply { copied: 16 << 20 }
        } else {
            OpenFaultPoint::BeforeSmbCopyRequest { copied: 16 << 20 }
        };
        let cause = if lost {
            vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Other,
                "lost later COPYCHUNK reply",
            )
        } else {
            vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Timeout,
                "later COPYCHUNK rejected before submission",
            )
        };
        let fault = Arc::new(FaultScript::one(point.clone(), cause));
        fs.set_fault_injector(fault.clone());
        let pairs: Vec<_> = sources
            .iter()
            .zip(&targets)
            .map(|(source, target)| ExtentPair::from_os_paths(source, 0, target, 0, None))
            .collect();
        let outcomes = fs.vcopy_impl(&pairs, CopyOptions::new()).unwrap();
        assert!(fault.is_consumed());
        assert!(outcomes[0].is_ok());
        assert_eq!(
            outcomes[1].as_ref().unwrap_err().state(),
            if lost {
                FailureState::Unknown
            } else {
                FailureState::Failed
            }
        );
        assert_eq!(
            outcomes[1].as_ref().unwrap_err().progress(),
            Some(&vfsi_core::IoProgress::Write {
                bytes_written: 16 << 20
            })
        );
        if lost {
            assert_eq!(
                outcomes[2].as_ref().unwrap_err().state(),
                FailureState::NotAttempted
            );
        } else {
            assert!(outcomes[2].is_ok());
        }
        assert!(
            fs.server_copy_enabled,
            "failures after acknowledged bytes do not select fallback"
        );
        assert_eq!(
            fault
                .visited()
                .iter()
                .filter(|visited| **visited == point)
                .count(),
            1
        );
        assert!(fs.open_files.is_empty() && fs.deferred_closes.is_empty());
        let file = fs.open_raw_impl(&targets[1], libc::O_RDONLY, 0).unwrap();
        assert_eq!(fs.read_raw_impl(&file, 0, 4).unwrap(), b"SSSS");
        assert_eq!(
            fs.read_raw_impl(&file, 16 << 20, 4).unwrap(),
            if lost { b"SSSS" } else { b"TTTT" }
        );
        assert_eq!(
            fs.read_raw_impl(&file, 17 << 20, 4).unwrap(),
            b"TTTT",
            "no final truncation after failure"
        );
        fs.close_impl(&file).unwrap();
        for path in sources.iter().chain(&targets) {
            if fs.exists_impl(path).unwrap() {
                fs.unlink_impl(path).unwrap();
            }
        }
        fs.remove_impl(&root, false).unwrap();
    }
}

#[cfg(feature = "test-faults")]
#[test]
fn live_copy_reports_known_failures_before_the_first_write() {
    use vfsi_core::{
        FailureState,
        internal::faults::{FaultScript, OpenFaultPoint},
    };

    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let (source, files) = sync_test_files(&mut fs, "copy-first-write-unsent");
    fs.write_raw_impl(&files[0], 0, b"source").unwrap();
    assert!(
        fs.vclose_owned_impl(files)
            .unwrap()
            .into_iter()
            .all(|outcome| outcome.is_ok())
    );
    let destination = source.with_extension("target");
    let pair = ExtentPair::from_os_paths(&source, 0, &destination, 0, None);
    for point in [
        OpenFaultPoint::BeforeReadChunk { chunk: 0 },
        OpenFaultPoint::BeforeWriteChunk { chunk: 0 },
    ] {
        let fault = Arc::new(FaultScript::one(
            point,
            vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Timeout,
                "copy I/O rejected before submission",
            ),
        ));
        fs.set_fault_injector(fault.clone());
        let error = fs.copy_extent_with_strategy(&pair, false).unwrap_err();
        assert!(fault.is_consumed());
        assert_eq!(error.state(), FailureState::Failed);
        assert_eq!(error.progress(), None);
        let file = fs.open_raw_impl(&destination, libc::O_RDONLY, 0).unwrap();
        assert!(fs.read_raw_impl(&file, 0, 8).unwrap().is_empty());
        fs.close_impl(&file).unwrap();
        fs.unlink_impl(&destination).unwrap();
    }

    fs.copy_extent_with_strategy(&pair, false).unwrap();
    let file = fs.open_raw_impl(&destination, libc::O_RDONLY, 0).unwrap();
    assert_eq!(fs.read_raw_impl(&file, 0, 8).unwrap(), b"source");
    fs.close_impl(&file).unwrap();
    fs.unlink_impl(&destination).unwrap();
    fs.unlink_impl(&source).unwrap();
}

#[cfg(all(feature = "test-faults", feature = "server-copy"))]
#[test]
fn live_server_copy_surfaces_cleanup_failure_and_retains_exact_owner() {
    use vfsi_core::{
        FailureState,
        internal::faults::{FaultScript, OpenFaultPoint},
    };
    for destination in [false, true] {
        let Some(mut fs) = sync_test_backend() else {
            return;
        };
        let source = PathBuf::from(format!("/copy-close-{}-{destination}", std::process::id()));
        let target = PathBuf::from(format!(
            "/copy-close-{}-{destination}-target",
            std::process::id()
        ));
        let file = fs
            .open_raw_impl(&source, libc::O_CREAT | libc::O_TRUNC | libc::O_RDWR, 0o666)
            .unwrap();
        fs.write_raw_impl(&file, 0, b"copied").unwrap();
        fs.close_impl(&file).unwrap();
        let fault = Arc::new(FaultScript::one(
            OpenFaultPoint::BeforeCopyCleanup { destination },
            vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Timeout,
                "COPY cleanup rejected before submission",
            ),
        ));
        fs.set_fault_injector(fault.clone());
        let results = fs
            .vcopy_impl(
                &[ExtentPair::from_os_paths(&source, 0, &target, 0, None)],
                CopyOptions::new(),
            )
            .unwrap();
        assert_eq!(
            results[0].as_ref().unwrap_err().state(),
            FailureState::Failed
        );
        assert_eq!(
            results[0].as_ref().unwrap_err().progress(),
            Some(&vfsi_core::IoProgress::Write { bytes_written: 6 })
        );
        assert!(fault.is_consumed());
        assert!(fs.open_files.is_empty());
        assert_eq!(
            fs.deferred_closes.len(),
            1,
            "only the unconfirmed CLOSE remains owned"
        );
        fs.drain_deferred_closes().unwrap();
        assert!(fs.deferred_closes.is_empty());
        let file = fs.open_raw_impl(&target, libc::O_RDONLY, 0).unwrap();
        assert_eq!(fs.read_raw_impl(&file, 0, 32).unwrap(), b"copied");
        fs.close_impl(&file).unwrap();
        fs.unlink_impl(&source).unwrap();
        fs.unlink_impl(&target).unwrap();
    }
}

#[cfg(all(feature = "test-faults", feature = "server-copy"))]
#[test]
fn live_server_copy_finalizes_retained_destination_after_path_replacement() {
    use vfsi_core::internal::faults::{FaultInjector, OpenFaultPoint};
    struct ReplaceDestination {
        original: PathBuf,
        saved: PathBuf,
        done: std::sync::Mutex<bool>,
    }
    impl FaultInjector for ReplaceDestination {
        fn check(&self, point: &OpenFaultPoint) -> VfResult<()> {
            if *point == (OpenFaultPoint::AfterSmbCopyReply { copied: 0 }) {
                let mut done = self.done.lock().unwrap();
                assert!(!*done, "one admitted COPY request, never replay");
                std::fs::rename(&self.original, &self.saved).unwrap();
                std::fs::write(&self.original, b"replacement").unwrap();
                *done = true;
            }
            Ok(())
        }
    }
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let Ok(backing) = std::env::var("VFSI_SMB_LOCAL_ROOT") else {
        assert_ne!(std::env::var("VFSI_SMB_REQUIRED").as_deref(), Ok("1"));
        eprintln!("skipping SMB integration test: VFSI_SMB_LOCAL_ROOT not set");
        return;
    };
    let root = PathBuf::from(format!("/copy-identity-{}", std::process::id()));
    fs.ensure_dir_impl(&root, 0o777).unwrap();
    let source = root.join("source");
    let target = root.join("target");
    let saved = root.join("saved");
    for (path, data) in [
        (&source, b"source".as_slice()),
        (&target, b"old destination tail".as_slice()),
    ] {
        let file = fs
            .open_raw_impl(path, libc::O_CREAT | libc::O_TRUNC | libc::O_RDWR, 0o666)
            .unwrap();
        fs.write_raw_impl(&file, 0, data).unwrap();
        fs.close_impl(&file).unwrap();
    }
    let fault = Arc::new(ReplaceDestination {
        original: PathBuf::from(&backing).join(target.strip_prefix("/").unwrap()),
        saved: PathBuf::from(&backing).join(saved.strip_prefix("/").unwrap()),
        done: std::sync::Mutex::new(false),
    });
    fs.set_fault_injector(fault.clone());
    let results = fs
        .vcopy_impl(
            &[ExtentPair::from_os_paths(&source, 0, &target, 0, None)],
            CopyOptions::new(),
        )
        .unwrap();
    assert!(results[0].is_ok(), "{:?}", results[0]);
    assert!(*fault.done.lock().unwrap());
    assert_eq!(
        std::fs::read(&fault.original).unwrap(),
        b"replacement",
        "SETATTR must never re-resolve the replaced path"
    );
    assert_eq!(
        std::fs::read(&fault.saved).unwrap(),
        b"source",
        "truncate the retained destination after COPY"
    );
    assert!(fs.open_files.is_empty() && fs.deferred_closes.is_empty());
    for path in [&source, &target, &saved] {
        fs.unlink_impl(path).unwrap();
    }
    fs.remove_impl(&root, false).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn live_remove_faults_keep_independent_siblings_and_cleanup_owners() {
    use vfsi_core::{
        FailureState,
        internal::faults::{FaultScript, OpenFaultPoint},
    };
    for after in [false, true] {
        let Some(mut fs) = sync_test_backend() else {
            return;
        };
        let paths: Vec<_> = (0..3)
            .map(|index| {
                PathBuf::from(format!(
                    "/remove-fault-{}-{after}-{index}",
                    std::process::id()
                ))
            })
            .collect();
        for path in &paths {
            let file = fs
                .open_raw_impl(path, libc::O_CREAT | libc::O_TRUNC | libc::O_RDWR, 0o666)
                .unwrap();
            fs.close_impl(&file).unwrap();
        }
        let point = if after {
            OpenFaultPoint::AfterRemoveCompoundReply { first: 1 }
        } else {
            OpenFaultPoint::BeforeRemoveCompound { first: 1 }
        };
        let fault = Arc::new(FaultScript::one(
            point.clone(),
            vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Other,
                "selected remove reply unavailable",
            ),
        ));
        fs.set_fault_injector(fault.clone());
        let files: Vec<_> = paths
            .iter()
            .map(|path| FileOperand::from_os_path(path))
            .collect();
        let results = fs.vremove_impl(&files).unwrap();
        assert_eq!(results.len(), 3);
        assert!(results[0].is_ok() && results[2].is_ok());
        let error = results[1].as_ref().unwrap_err();
        assert_eq!(
            error.state(),
            if after {
                FailureState::Unknown
            } else {
                FailureState::NotAttempted
            }
        );

        assert!(error.progress().is_none());
        assert!(fault.is_consumed());
        assert_eq!(
            fault
                .visited()
                .iter()
                .filter(|visited| **visited == point)
                .count(),
            1
        );
        assert!(fs.open_files.is_empty() && fs.deferred_closes.is_empty());
        for (index, path) in paths.iter().enumerate() {
            let present = !after && index == 1;
            assert_eq!(fs.exists_impl(path).unwrap(), present);
            if present {
                fs.unlink_impl(path).unwrap();
            }
        }
    }
}

#[test]
fn compound_close_fallback_requires_definite_related_handle_rejection() {
    use vfsi_core::{FailureState, OpError};
    for status in [0xc0000008, 0xc000000d, 0xc0000128, 0xc0000022] {
        for state in [
            FailureState::NotAttempted,
            FailureState::Failed,
            FailureState::Unknown,
        ] {
            let cause =
                vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Smb(status));
            let error = match state {
                FailureState::NotAttempted => OpError::not_attempted(cause),
                FailureState::Failed => OpError::failed(cause, None),
                FailureState::Unknown => OpError::unknown(cause, None),
            };
            assert_eq!(
                close_can_fallback(&Err(error)),
                state == FailureState::Failed && matches!(status, 0xc0000008 | 0xc000000d)
            );
        }
    }
    assert!(!close_can_fallback(&Ok(())));
}

#[cfg(feature = "test-faults")]
#[test]
fn live_unsubmitted_close_keeps_owner_until_one_cleanup_attempt() {
    use vfsi_core::internal::faults::{FaultScript, OpenFaultPoint};
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let (path, files) = sync_test_files(&mut fs, "close-unsent-owner");
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeCloseItem { index: 1 },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "CLOSE was not submitted",
        ),
    ));
    fs.set_fault_injector(script.clone());
    let outcomes = fs.vclose_impl(&files).unwrap();
    assert!(script.is_consumed());
    assert!(outcomes[0].is_ok() && outcomes[2].is_ok());
    assert_eq!(
        outcomes[1].as_ref().unwrap_err().state(),
        vfsi_core::FailureState::NotAttempted
    );
    assert_eq!(fs.open_files.len(), 1);
    assert!(fs.deferred_closes.is_empty());
    assert!(fs.read_raw_impl(&files[1], 0, 1).is_ok());
    fs.close_deferred(&files[1]).unwrap();
    assert!(fs.open_files.is_empty());
    let before = fs
        .tree
        .close_submissions
        .load(std::sync::atomic::Ordering::Relaxed);
    fs.drain_deferred_closes().unwrap();
    assert_eq!(
        fs.tree
            .close_submissions
            .load(std::sync::atomic::Ordering::Relaxed),
        before
    );
    fs.unlink_impl(&path).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn live_close_owners_never_cross_a_replacement_session() {
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let (path, files) = sync_test_files(&mut fs, "close-old-session");
    let old_tree = fs.tree.clone();
    for (index, ready) in [(1, true), (2, false)] {
        let open = fs.open_files.remove(&files[index].fd().unwrap()).unwrap();
        let state = if ready {
            CloseState::Ready(open.file_id)
        } else {
            CloseState::NoReplay(open.file_id)
        };
        fs.deferred_closes
            .push(DeferredClose::new(open.tree, state));
    }
    let before = old_tree
        .close_submissions
        .load(std::sync::atomic::Ordering::Relaxed);
    fs.client.connection().mark_dead();
    // Fresh directory opens use the existing SDK reconnect path.
    let (_, cursor) = fs
        .read_directory_page(Path::new("/"), AttrMask::MODE, None, 32)
        .unwrap();
    drop(cursor);
    assert!(!old_tree.is_current());
    let replacement = fs.open_raw_impl(&path, libc::O_RDWR, 0o666).unwrap();
    fs.write_raw_impl(&replacement, 0, b"replacement").unwrap();
    fs.drain_deferred_closes().unwrap();
    assert!(fs.deferred_closes.is_empty());
    assert!(fs.vclose_impl(&[files[0].clone()]).unwrap()[0].is_ok());
    assert_eq!(
        old_tree
            .close_submissions
            .load(std::sync::atomic::Ordering::Relaxed),
        before
    );
    assert_eq!(
        fs.read_raw_impl(&replacement, 0, 11).unwrap(),
        b"replacement"
    );
    fs.close_impl(&replacement).unwrap();
    fs.unlink_impl(&path).unwrap();
}

#[test]
fn smb_credit_starvation_preserves_close_ownership_and_write_progress() {
    use vfsi_core::{FailureState, IoProgress};

    let starved = || SmbError::CreditStarvation {
        needed: 2,
        available: 1,
        waited: Duration::from_millis(1),
    };
    let file_id = FileId::SENTINEL;
    let error = request_wire_error(starved(), None);
    assert_eq!(error.state(), FailureState::NotAttempted);
    assert_eq!(
        CloseState::after_failure(file_id, &error),
        CloseState::Ready(file_id)
    );
    let mut owner = None;
    let close_error = finish_compound_close(&mut owner, file_id, Err(error)).unwrap_err();
    assert_eq!(owner, Some(CloseState::Ready(file_id)));
    let rename_error = after_prior_dispatch(close_error);
    assert_eq!(rename_error.state(), FailureState::Failed);

    let close_error = request_wire_error(starved(), None);
    let flushed = finish_write_result(Ok(7), Err(close_error), None).unwrap_err();
    assert_eq!(flushed.state(), FailureState::Failed);
    assert_eq!(
        flushed.progress(),
        Some(&IoProgress::Write { bytes_written: 7 })
    );

    let structural = finish_write_result(
        Ok(7),
        Err(request_wire_error(starved(), None)),
        Some(compound_cardinality_error(3, 4)),
    )
    .unwrap_err();
    assert_eq!(structural.state(), FailureState::Unknown);
    assert_eq!(
        structural.progress(),
        Some(&IoProgress::Write { bytes_written: 7 })
    );

    let first_write = write_dispatch_error(starved(), 0);
    assert_eq!(first_write.state(), FailureState::NotAttempted);
    assert_eq!(first_write.progress(), None);
    // The split path-write had already opened the file with potentially
    // mutating flags before attempting the first chunk.
    let path_write = finish_write_result(Err(first_write), Ok(()), None).unwrap_err();
    assert_eq!(path_write.state(), FailureState::Failed);
    let next_write = write_dispatch_error(starved(), 32);
    assert_eq!(next_write.state(), FailureState::Failed);
    assert_eq!(
        next_write.progress(),
        Some(&IoProgress::Write { bytes_written: 32 })
    );
}

#[test]
fn smb_credit_starvation_after_read_keeps_confirmed_bytes() {
    use vfsi_core::{FailureState, IoProgress};

    let starved = || {
        request_wire_error(
            SmbError::CreditStarvation {
                needed: 2,
                available: 1,
                waited: Duration::from_millis(1),
            },
            Some(0),
        )
    };
    let before_read = read_error_with_prefix(starved(), 10, Vec::new());
    assert_eq!(before_read.state(), FailureState::NotAttempted);
    assert_eq!(before_read.progress(), None);

    let partial_read = read_error_with_prefix(starved(), 10, b"confirmed".to_vec());
    assert_eq!(partial_read.state(), FailureState::Failed);
    let Some(IoProgress::Read(progress)) = partial_read.progress() else {
        panic!("missing READ progress");
    };
    assert_eq!(progress.offset(), 10);
    assert_eq!(progress.data(), Some(b"confirmed".as_slice()));
    assert!(!progress.eof());
}

#[test]
fn wrong_command_close_replies_are_unknown_and_cannot_trigger_fallback() {
    for status in [NtStatus::SUCCESS, NtStatus::INVALID_PARAMETER] {
        let frame = write_test_frame(Command::Write, status, None);
        let cause = require_status(&frame, Command::Close, 0).unwrap_err();
        let result = Err(wire_failure(cause, None));
        assert_eq!(
            result.as_ref().unwrap_err().state(),
            vfsi_core::FailureState::Unknown
        );
        assert!(!close_can_fallback(&result));
        let mut owner = None;
        finish_compound_close(&mut owner, FileId::SENTINEL, result).unwrap_err();
        assert_eq!(owner, Some(CloseState::NoReplay(FileId::SENTINEL)));
    }
}

#[cfg(feature = "test-faults")]
#[test]
fn live_unsupported_open_mode_does_not_suppress_valid_siblings() {
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let paths: Vec<_> = (0..3)
        .map(|index| PathBuf::from(format!("/vfsi-open-mode-{}-{index}", std::process::id())))
        .collect();
    let refs: Vec<_> = paths.iter().map(PathBuf::as_path).collect();
    let outcomes = fs
        .vopen_raw_impl(
            &refs,
            &[libc::O_CREAT | libc::O_RDWR; 3],
            &[0o666, 0o600, 0o666],
        )
        .unwrap();
    assert_eq!(outcomes.len(), 3);
    assert!(outcomes[0].is_ok() && outcomes[2].is_ok());
    let error = outcomes[1].as_ref().unwrap_err();
    assert_eq!(error.state(), vfsi_core::FailureState::NotAttempted);
    assert_eq!(error.cause().kind(), std::io::ErrorKind::Unsupported);

    assert_eq!(fs.open_files.len(), 2);
    assert_eq!(
        fs.client_stat(paths[1].to_str().unwrap().trim_start_matches('/'))
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::NotFound
    );
    let files: Vec<_> = outcomes.into_iter().filter_map(Result::ok).collect();
    for file in &files {
        fs.write_raw_impl(file, 0, b"healthy").unwrap();
        assert_eq!(fs.read_raw_impl(file, 0, 7).unwrap(), b"healthy");
    }
    assert!(
        fs.vclose_impl(&files)
            .unwrap()
            .into_iter()
            .all(|result| result.is_ok())
    );
    for index in [0, 2] {
        fs.unlink_impl(&paths[index]).unwrap();
    }
}

#[cfg(feature = "test-faults")]
#[test]
fn live_stale_descriptors_reject_reused_ids_and_keep_current_siblings() {
    use vfsi_core::FailureState;
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let old_path = PathBuf::from(format!("/vfsi-stale-owner-{}", std::process::id()));
    let new_path = PathBuf::from(format!("/vfsi-live-owner-{}", std::process::id()));
    let stale = fs
        .open_raw_impl(
            &old_path,
            libc::O_CREAT | libc::O_TRUNC | libc::O_RDWR,
            0o666,
        )
        .unwrap();
    fs.write_raw_impl(&stale, 0, b"old data").unwrap();
    fs.client.connection().mark_dead();
    let (_, mut cursor) = fs
        .read_directory_page(Path::new("/"), AttrMask::MODE, None, 32)
        .unwrap();
    // Complete the reader synchronously: a Drop-enqueued CLOSE must not race
    // the zero-RPC assertions below.
    while let Some(next) = cursor {
        (_, cursor) = fs
            .read_directory_page(Path::new("/"), AttrMask::MODE, Some(next), 32)
            .unwrap();
    }
    let live = fs
        .open_raw_impl(
            &new_path,
            libc::O_CREAT | libc::O_TRUNC | libc::O_RDWR,
            0o666,
        )
        .unwrap();
    fs.write_raw_impl(&live, 0, b"replacement").unwrap();
    // Deterministically model reuse across sessions. The numeric ID alone is
    // insufficient: the old owner must never address this replacement open.
    let id = fs.open_files[&live.fd().unwrap()].file_id;
    fs.open_files.get_mut(&stale.fd().unwrap()).unwrap().file_id = id;
    let before = fs.client.diagnostics().primary.metrics.requests_sent;
    assert!(fs.read_raw_impl(&stale, 0, 4).is_err());
    assert!(fs.write_raw_impl(&stale, 0, b"EVIL").is_err());
    assert!(fs.seek_raw_impl(&stale, 0, SeekFrom::End).is_err());
    let mut stale_attrs = [VfAttrs {
        file: stale.clone(),
        masks: AttrMask::SIZE,
        ..Default::default()
    }];
    let attrs = fs.vgetattrs_impl(&mut stale_attrs).unwrap();
    let updates = fs
        .vsetattrs_raw_impl(&[VfAttrs {
            file: stale.clone(),
            masks: AttrMask::SIZE,
            size: 1,
            ..Default::default()
        }])
        .unwrap();
    let sync = fs
        .vfsync_impl(std::slice::from_ref(&stale), vfsi_core::api::SyncMode::Data)
        .unwrap();
    for result in [&attrs[0], &updates[0], &sync[0]] {
        let error = result.as_ref().unwrap_err();
        assert_eq!(error.state(), FailureState::NotAttempted);
        assert!(vfsi_core::transport_kind(error.cause()).is_some());
        assert!(error.progress().is_none());
    }
    assert_eq!(
        fs.client.diagnostics().primary.metrics.requests_sent,
        before,
        "stale descriptor operations must not reach the replacement session"
    );
    assert_eq!(fs.read_raw_impl(&live, 0, 11).unwrap(), b"replacement");

    let reads = fs
        .vread_impl(&[
            ReadOp {
                file: stale.clone(),
                offset: VfOffset::At(0),
                length: 4,
            },
            ReadOp {
                file: live.clone(),
                offset: VfOffset::At(0),
                length: 11,
            },
        ])
        .unwrap();
    assert_eq!(
        reads[0].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    assert_eq!(reads[1].as_ref().unwrap().data, b"replacement");
    let writes = fs
        .vwrite_impl(&[
            WriteOp::new(&stale, VfOffset::At(0), b"EVIL".as_slice()),
            WriteOp::new(&live, VfOffset::At(0), b"replacement".as_slice()),
        ])
        .unwrap();
    assert_eq!(
        writes[0].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    assert!(writes[1].is_ok());
    let mut attrs = [
        VfAttrs {
            file: stale.clone(),
            masks: AttrMask::SIZE,
            ..Default::default()
        },
        VfAttrs {
            file: live.clone(),
            masks: AttrMask::SIZE,
            ..Default::default()
        },
    ];
    let results = fs.vgetattrs_impl(&mut attrs).unwrap();
    assert_eq!(
        results[0].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    assert!(results[1].is_ok());
    assert_eq!(attrs[1].size, 11);
    let results = fs
        .vsetattrs_raw_impl(&[
            VfAttrs {
                file: stale.clone(),
                masks: AttrMask::SIZE,
                size: 1,
                ..Default::default()
            },
            VfAttrs {
                file: live.clone(),
                masks: AttrMask::SIZE,
                size: 5,
                ..Default::default()
            },
        ])
        .unwrap();
    assert_eq!(
        results[0].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    assert!(
        results[1].is_ok(),
        "a local stale owner must not stop a live sibling"
    );
    assert_eq!(fs.read_raw_impl(&live, 0, 11).unwrap(), b"repla");
    let results = fs
        .vfsync_impl(
            &[stale.clone(), live.clone()],
            vfsi_core::api::SyncMode::Data,
        )
        .unwrap();
    assert_eq!(
        results[0].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    assert!(results[1].is_ok());
    assert!(
        fs.vclose_impl(&[stale, live])
            .unwrap()
            .into_iter()
            .all(|result| result.is_ok())
    );
    fs.unlink_impl(&old_path).unwrap();
    fs.unlink_impl(&new_path).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn live_path_read_does_not_splice_a_replacement_after_losing_its_session() {
    use vfsi_core::internal::faults::{FaultInjector, OpenFaultPoint};
    struct ReplaceAfterPrefix {
        path: PathBuf,
        connection: Connection,
        fired: std::sync::atomic::AtomicBool,
    }
    impl FaultInjector for ReplaceAfterPrefix {
        fn check(&self, point: &OpenFaultPoint) -> VfResult<()> {
            if *point == (OpenFaultPoint::BeforeReadChunk { chunk: 1 })
                && !self.fired.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let replacement = self.path.with_extension("replacement");
                std::fs::write(&replacement, vec![b'B'; 17 + 16 * 1024 * 1024]).unwrap();
                std::fs::rename(replacement, &self.path).unwrap();
                self.connection.mark_dead();
                return Err(vfsi_core::internal::errors::transport(
                    vfsi_core::TransportKind::Other,
                    "session lost after confirmed read prefix",
                ));
            }
            Ok(())
        }
    }
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let backing =
        std::env::var("VFSI_SMB_LOCAL_ROOT").expect("live test needs fixture backing root");
    let path = format!("/vfsi-replaced-read-{}", std::process::id());
    let local = PathBuf::from(backing).join(path.trim_start_matches('/'));
    let chunk = fs.client.params().unwrap().max_read_size as usize;
    assert!(chunk > 0 && chunk <= 16 * 1024 * 1024);
    std::fs::write(&local, vec![b'A'; chunk + 17]).unwrap();
    let fault = Arc::new(ReplaceAfterPrefix {
        path: local.clone(),
        connection: fs.client.connection().clone(),
        fired: std::sync::atomic::AtomicBool::new(false),
    });
    fs.set_fault_injector(fault.clone());
    let error = fs
        .read_one(&ReadOp::from_path(&path, VfOffset::At(0), chunk + 17))
        .expect_err("a replacement pathname cannot supply the original file's suffix");
    assert!(fault.fired.load(std::sync::atomic::Ordering::SeqCst));
    assert!(vfsi_core::transport_kind(error.cause()).is_some());
    let Some(vfsi_core::IoProgress::Read(prefix)) = error.progress() else {
        panic!("original confirmed read prefix must remain available")
    };
    assert_eq!(prefix.offset(), 0);
    assert_eq!(prefix.data().unwrap(), &vec![b'A'; chunk]);
    assert!(!prefix.eof());
    assert_eq!(std::fs::read(&local).unwrap()[0], b'B');
    std::fs::remove_file(local).unwrap();
}

#[test]
fn live_local_metadata_rejections_are_unattempted_without_wire_io() {
    use std::os::unix::ffi::OsStrExt;
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let (path, files) = sync_test_files(&mut fs, "metadata-preflight");
    fs.write_raw_impl(&files[0], 0, b"protected").unwrap();
    for operand in [
        FileOperand::from_os_path(Path::new(std::ffi::OsStr::from_bytes(b"/bad-\xff"))),
        FileOperand::Saved,
    ] {
        let before = fs.client.diagnostics().primary.metrics.requests_sent;
        let mut attrs = [VfAttrs {
            file: operand.clone(),
            masks: AttrMask::SIZE,
            ..Default::default()
        }];
        let queried = fs.vgetattrs_impl(&mut attrs).unwrap();
        assert_eq!(
            queried[0].as_ref().unwrap_err().state(),
            vfsi_core::FailureState::NotAttempted
        );
        let changed = fs.vsetattrs_raw_impl(&attrs).unwrap();
        assert_eq!(
            changed[0].as_ref().unwrap_err().state(),
            vfsi_core::FailureState::NotAttempted
        );
        assert_eq!(
            fs.client.diagnostics().primary.metrics.requests_sent,
            before
        );
        let mut mixed = [
            attrs[0].clone(),
            VfAttrs {
                file: files[0].clone(),
                masks: AttrMask::SIZE,
                ..Default::default()
            },
        ];
        let outcomes = fs.vgetattrs_impl(&mut mixed).unwrap();
        assert_eq!(
            outcomes[0].as_ref().unwrap_err().state(),
            vfsi_core::FailureState::NotAttempted
        );
        assert!(outcomes[1].is_ok());
    }
    let before = fs.client.diagnostics().primary.metrics.requests_sent;
    let invalid = VfAttrs {
        file: files[0].clone(),
        masks: AttrMask::SIZE | AttrMask::MTIME,
        size: 0,
        mtime_nsec: 1_000_000_000,
        ..Default::default()
    };
    let outcomes = fs.vsetattrs_raw_impl(&[invalid]).unwrap();
    assert_eq!(
        outcomes[0].as_ref().unwrap_err().state(),
        vfsi_core::FailureState::NotAttempted
    );
    assert_eq!(
        fs.client.diagnostics().primary.metrics.requests_sent,
        before
    );
    assert!(
        !fs.read_raw_impl(&files[0], 0, 32).unwrap().is_empty(),
        "invalid timestamp must not truncate"
    );
    for file in files {
        fs.close_impl(&file).unwrap();
    }
    fs.unlink_impl(&path).unwrap();
}

#[test]
fn live_prr_setattrs_resolves_paths_once_after_chdir() {
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let local_root = std::env::var("VFSI_SMB_LOCAL_ROOT").unwrap();
    let name = format!("vfsi-setattrs-cwd-{}", std::process::id());
    let root = PathBuf::from(format!("/{name}"));
    let local = Path::new(&local_root).join(&name);
    // Both formerly misresolved paths exist, so verify isolation as well as success.
    // Create through SMB so the fixture belongs to the server's account,
    // which differs from the runner for both guest and authenticated CI shares.
    fs.ensure_dir_impl(&root.join("cwd").join(&name).join("cwd"), 0o777)
        .unwrap();
    let paths = [
        root.join("absolute"),
        root.join("cwd/relative"),
        root.join("cwd").join(&name).join("absolute"),
        root.join("cwd").join(&name).join("cwd/relative"),
    ];
    for path in &paths {
        let file = fs
            .open_raw_impl(path, libc::O_CREAT | libc::O_EXCL | libc::O_RDWR, 0o666)
            .unwrap();
        fs.write_raw_impl(&file, 0, b"keep-this").unwrap();
        fs.close_impl(&file).unwrap();
    }
    fs.chdir(&root.join("cwd")).unwrap();
    let updates = [
        VfAttrs {
            file: FileOperand::from_os_path(&root.join("absolute")),
            masks: AttrMask::SIZE | AttrMask::MTIME,
            size: 2,
            mtime_sec: 1_700_000_001,
            ..Default::default()
        },
        VfAttrs {
            file: FileOperand::from_os_path(Path::new("relative")),
            masks: AttrMask::SIZE | AttrMask::MTIME,
            size: 3,
            mtime_sec: 1_700_000_002,
            ..Default::default()
        },
    ];
    let outcomes = fs.vsetattrs_raw_impl(&updates).unwrap();
    assert!(outcomes.iter().all(Result::is_ok), "{outcomes:?}");
    assert_eq!(std::fs::read(local.join("absolute")).unwrap(), b"ke");
    assert_eq!(std::fs::read(local.join("cwd/relative")).unwrap(), b"kee");
    assert_eq!(
        std::fs::read(local.join("cwd").join(&name).join("absolute")).unwrap(),
        b"keep-this"
    );
    assert_eq!(
        std::fs::read(local.join("cwd").join(&name).join("cwd/relative")).unwrap(),
        b"keep-this"
    );
    use std::os::unix::fs::MetadataExt;
    assert_eq!(
        std::fs::metadata(local.join("absolute")).unwrap().mtime(),
        1_700_000_001
    );
    assert_eq!(
        std::fs::metadata(local.join("cwd/relative"))
            .unwrap()
            .mtime(),
        1_700_000_002
    );
    fs.chdir(Path::new("/")).unwrap();
    for path in &paths {
        fs.unlink_impl(path).unwrap();
    }
    for directory in [
        root.join("cwd").join(&name).join("cwd"),
        root.join("cwd").join(&name),
        root.join("cwd"),
        root,
    ] {
        fs.remove_impl(&directory, false).unwrap();
    }
    fs.shutdown().unwrap();
}

#[test]
fn live_prr_concurrent_path_reads_recover_every_disconnected_sibling() {
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let path = PathBuf::from(format!("/vfsi-read-reconnect-{}", std::process::id()));
    let file = fs
        .open_raw_impl(&path, libc::O_CREAT | libc::O_TRUNC | libc::O_RDWR, 0o666)
        .unwrap();
    fs.write_raw_impl(&file, 0, b"0123456789").unwrap();
    fs.close_impl(&file).unwrap();
    fs.client.connection().mark_dead();
    assert!(fs.client.is_disconnected());
    let reads = [
        ReadOp::from_os_path(&path, VfOffset::At(1), 3),
        ReadOp::from_os_path(&path, VfOffset::At(6), 3),
    ];
    let outcomes = fs.vread_impl(&reads).unwrap();
    assert_eq!(outcomes[0].as_ref().unwrap().data, b"123");
    assert_eq!(outcomes[1].as_ref().unwrap().data, b"678");
    fs.unlink_impl(&path).unwrap();
    fs.shutdown().unwrap();
}

#[test]
fn live_budgeted_listing_stops_before_fetching_the_whole_directory() {
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let local_root = std::env::var("VFSI_SMB_LOCAL_ROOT").unwrap();
    let name = format!("vfsi-list-budget-{}", std::process::id());
    let directory = Path::new("/").join(&name);
    let local = Path::new(&local_root).join(&name);
    std::fs::create_dir(&local).unwrap();
    let suffix = "x".repeat(180);
    let count = 768;
    for index in 0..count {
        std::fs::write(local.join(format!("{index:04}-{suffix}")), []).unwrap();
    }

    let masks = AttrMask::MODE;
    let sent = |fs: &SmbVecFs| fs.client.diagnostics().primary.metrics.requests_sent;
    let start = sent(&fs);
    assert_eq!(
        fs.listdir_impl(&directory, masks, 0, false).unwrap().len(),
        count
    );
    let full_requests = sent(&fs) - start;

    let mut budget = vfsi_core::internal::TraversalBudget::new(count, 1);
    let start = sent(&fs);
    let error = fs
        .listdir_budgeted_impl(&directory, masks, &mut budget, None)
        .unwrap_err();
    let bounded_requests = sent(&fs) - start;
    fs.shutdown().unwrap();
    std::fs::remove_dir_all(local).unwrap();

    assert_eq!(error.raw_os_error(), Some(libc::EFBIG));
    assert!(
        bounded_requests < full_requests,
        "over-budget listing sent {bounded_requests} requests; full listing sent {full_requests}"
    );
}

#[test]
fn live_collected_directory_paths_resolve_once_after_chdir() {
    let Some(mut fs) = sync_test_backend() else {
        return;
    };
    let local_root = std::env::var("VFSI_SMB_LOCAL_ROOT").unwrap();
    let name = format!("vfsi-list-cwd-{}", std::process::id());
    let root = PathBuf::from(format!("/{name}"));
    let local = Path::new(&local_root).join(&name);
    for (directory, entry) in [
        ("target".to_owned(), "absolute"),
        ("work/target".to_owned(), "relative"),
        (format!("work/{name}/target"), "wrong-absolute"),
        (format!("work/{name}/work/target"), "wrong-relative"),
    ] {
        let path = local.join(directory);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join(entry), b"data").unwrap();
    }
    fs.chdir(&root.join("work")).unwrap();
    for (request, expected) in [
        (root.join("target"), root.join("target/absolute")),
        (PathBuf::from("target"), root.join("work/target/relative")),
    ] {
        let entries = fs.listdir_impl(&request, AttrMask::MODE, 0, false).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].file.path().unwrap(), expected);
        let mut visited = Vec::new();
        fs.visit_dir_impl(&request, AttrMask::MODE, 0, &mut |entry| {
            visited.push(entry.file.path().unwrap().to_path_buf());
            true
        })
        .unwrap();
        assert_eq!(visited, [expected]);
    }
    fs.shutdown().unwrap();
    std::fs::remove_dir_all(local).unwrap();
}

#[test]
fn compound_create_without_identity_retires_only_unaccounted_handles() {
    use std::cell::Cell;
    use std::io;

    for (create_confirmed_rejection, close, retire) in [
        (false, None, true),
        (false, Some(false), true),
        (false, Some(true), false),
        (true, None, false),
    ] {
        let retired = Cell::new(false);
        let mut replies: Vec<Result<bool, &'static str>> = vec![Ok(false)];
        if let Some(closed) = close {
            replies.push(Ok(closed));
        }
        let failure = decode_open_compound_responses(
            replies,
            2,
            |_| {
                if create_confirmed_rejection {
                    Err(io::Error::from(io::ErrorKind::PermissionDenied))
                } else {
                    Ok(FileId::SENTINEL)
                }
            },
            |confirmed| test_close_result(*confirmed),
            |error| vfsi_core::internal::errors::transport(vfsi_core::TransportKind::Other, error),
            || retired.set(true),
        );
        assert!(failure.is_err());
        assert_eq!(retired.get(), retire);
    }
}
