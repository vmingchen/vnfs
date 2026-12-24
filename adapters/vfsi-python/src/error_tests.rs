use super::*;
use vfsi_sync::backend::HandleBackend;

#[test]
fn explicit_shutdown_reports_cleanup_failure_once() {
    Python::initialize();
    Python::attach(|py| {
        let root = prr_test_support::TestRoot::new();
        let mut backend = prr_test_support::FaultBackend::new(&root.0, None);
        backend.shutdown_error = Some(std::io::Error::from_raw_os_error(libc::EIO));
        let client = prr_test_support::client(backend);
        let error = client.shutdown(py).unwrap_err();
        assert!(error.is_instance_of::<PyOSError>(py));
        assert_eq!(
            error
                .value(py)
                .getattr("errno")
                .unwrap()
                .extract::<i32>()
                .unwrap(),
            libc::EIO
        );
        client.shutdown(py).unwrap();
        assert!(client.take_backend().unwrap().is_none());
    });
}

#[test]
fn bulk_failures_preserve_native_status_and_original_request_positions() {
    Python::initialize();
    Python::attach(|py| {
        let root = prr_test_support::TestRoot::new();
        let mut backend = prr_test_support::FaultBackend::new(&root.0, None);
        backend.attrs_item_errors.extend([
            (
                0,
                vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Nfs(2)),
            ),
            (
                1,
                vfsi_core::internal::errors::with_context(
                    vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Smb(
                        0xc000_0257,
                    )),
                    "vgetattrs",
                    "/second",
                ),
            ),
        ]);
        let calls = backend.attrs_calls.clone();
        let (_, errors) = attrs_many_impl(
            &mut backend,
            &[Path::new("/first"), Path::new("/second")],
            AttrMask::stat(),
            true,
        )
        .unwrap();
        assert_eq!(
            vfsi_core::native_status(&(errors[&1])),
            Some(vfsi_core::StatusCode::Smb(0xc000_0257))
        );
        assert!(errors.contains_key(&1));
        let dictionary = errors.into_pyobject(py).unwrap();
        let first = dictionary.get_item(0).unwrap().unwrap();
        assert!(first.is_instance_of::<PyFileNotFoundError>());
        let second = dictionary.get_item(1).unwrap().unwrap();
        assert!(second.is_instance_of::<PyNotImplementedError>());
        assert_eq!(
            second.getattr("index").unwrap().extract::<usize>().unwrap(),
            1
        );
        assert_eq!(
            second
                .getattr("status_domain")
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "smb"
        );
        assert_eq!(
            second
                .getattr("status_code")
                .unwrap()
                .extract::<u32>()
                .unwrap(),
            0xc000_0257
        );
        assert!(second.str().unwrap().to_string().contains("/second"));
        assert_eq!(calls.lock().unwrap().len(), 1);
    });
}

#[test]
fn scalar_errors_use_portable_categories_and_linux_errno() {
    Python::initialize();
    Python::attach(|py| {
        let source =
            vfsi_core::internal::errors::transport(vfsi_core::TransportKind::Timeout, "deadline");
        let error = to_py_err(source, Some(Path::new("/file")), None);
        assert!(error.is_instance_of::<pyo3::exceptions::PyTimeoutError>(py));
        assert_eq!(
            error
                .value(py)
                .getattr("transport_kind")
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "timeout"
        );
        let source = vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Auth,
            "bad credentials",
        );
        assert!(to_py_err(source, None, None).is_instance_of::<PyPermissionError>(py));
        let source = vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::InvalidReply,
            "bad frame",
        );
        assert!(!to_py_err(source, None, None).is_instance_of::<PyConnectionError>(py));
        let source = vfsi_core::internal::errors::with_context(
            vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Nfs(63)),
            "vopen",
            "/file",
        );
        let error = to_py_err(source, None, None);
        assert_eq!(
            error
                .value(py)
                .getattr("errno")
                .unwrap()
                .extract::<i32>()
                .unwrap(),
            libc::ENAMETOOLONG
        );
        assert_eq!(
            error
                .value(py)
                .getattr("filename")
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "/file"
        );
    });
}

#[test]
fn vector_close_errors_preserve_exact_successful_indices() {
    Python::initialize();
    Python::attach(|py| {
        for (transport, earlier_uncertain, invalid_reply) in [
            (false, false, false),
            (true, false, false),
            (true, true, false),
            (true, true, true),
        ] {
            let root = prr_test_support::TestRoot::new();
            let mut backend = prr_test_support::FaultBackend::new(&root.0, None);
            let files: Vec<_> = (0..3)
                .map(|i| {
                    backend
                        .inner
                        .open_raw_impl(
                            Path::new(&format!("/close-{i}")),
                            libc::O_CREAT | libc::O_RDWR,
                            0o600,
                        )
                        .unwrap()
                        .fd()
                        .unwrap() as i64
                })
                .collect();
            let cause = if invalid_reply {
                vfsi_core::internal::errors::invalid_reply("malformed CLOSE reply")
            } else {
                std::io::Error::from_raw_os_error(libc::EACCES)
            };
            let earlier = if earlier_uncertain {
                vfsi_core::OpError::unknown(cause, None)
            } else {
                vfsi_core::OpError::not_attempted(cause)
            };
            backend.close_item_errors.push((0, earlier));
            if transport {
                backend.close_item_errors.push((
                    1,
                    vfsi_core::OpError::unknown(
                        vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Other,
                            "lost close",
                        ),
                        None,
                    ),
                ));
            }
            let client = prr_test_support::client(backend);
            let error = client.close_many(py, files, false).unwrap_err();
            assert_eq!(
                error
                    .value(py)
                    .getattr("failure_state")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                if transport {
                    "unknown"
                } else {
                    "not_attempted"
                }
            );
            assert_eq!(
                error
                    .value(py)
                    .getattr("index")
                    .unwrap()
                    .extract::<usize>()
                    .unwrap(),
                usize::from(transport)
            );
            assert_eq!(
                error
                    .value(py)
                    .getattr("_closed_indices")
                    .unwrap()
                    .extract::<Vec<usize>>()
                    .unwrap(),
                if transport { vec![2] } else { vec![1, 2] }
            );
        }
    });
}

#[test]
fn deferred_close_reconciles_a_consumed_owner_without_accepting_normal_invalid_fds() {
    Python::initialize();
    Python::attach(|py| {
        let root = prr_test_support::TestRoot::new();
        let mut backend = prr_test_support::FaultBackend::new(&root.0, None);
        let fd = backend
            .inner
            .open_raw_impl(Path::new("/consumed"), libc::O_CREAT | libc::O_RDWR, 0o600)
            .unwrap()
            .fd()
            .unwrap() as i64;
        backend.consumed_close_error = Some(std::io::Error::from_raw_os_error(libc::EIO));
        let client = prr_test_support::client(backend);
        assert!(client.close(py, fd).is_err());
        client.close_many(py, vec![fd], true).unwrap();
        let error = client.close(py, fd).unwrap_err();
        assert_eq!(
            error
                .value(py)
                .getattr("errno")
                .unwrap()
                .extract::<i32>()
                .unwrap(),
            libc::EBADF
        );
        assert!(client.close_many(py, vec![fd], false).is_err());
    });
}

#[test]
fn positioned_python_writes_honor_append_handles_without_false_errors() {
    Python::initialize();
    Python::attach(|py| {
        let root = prr_test_support::TestRoot::new();
        std::fs::write(root.0.join("append"), b"abc").unwrap();
        std::fs::write(root.0.join("position"), b"uvw").unwrap();
        let client = prr_test_support::client(vfsi_posix::backend(&root.0).unwrap());
        let fd = client
            .open(py, "/append".into(), "ab", None, false, false)
            .unwrap();
        client.fseek(py, fd, 1, 0).unwrap();
        assert_eq!(client.pwrite(py, fd, b"x".to_vec(), 0).unwrap(), 1);
        assert_eq!(client.fseek(py, fd, 0, 1).unwrap(), 1);
        assert_eq!(std::fs::read(root.0.join("append")).unwrap(), b"abcx");
        client.close(py, fd).unwrap();
        let fds = client
            .open_many(
                py,
                vec!["/append".into(), "/position".into()],
                vec!["ab".into(), "r+b".into()],
                false,
            )
            .unwrap();
        client.fseek(py, fds[0], 1, 0).unwrap();
        client.fseek(py, fds[1], 2, 0).unwrap();
        assert_eq!(
            client
                .pwrite_many(
                    py,
                    fds.clone(),
                    vec![u64::MAX, 1],
                    vec![b"yz".to_vec(), b"Q".to_vec()]
                )
                .unwrap(),
            [2, 1]
        );
        assert_eq!(std::fs::read(root.0.join("append")).unwrap(), b"abcxyz");
        assert_eq!(std::fs::read(root.0.join("position")).unwrap(), b"uQw");
        assert_eq!(client.fseek(py, fds[0], 0, 1).unwrap(), 1);
        assert_eq!(client.fseek(py, fds[1], 0, 1).unwrap(), 2);
        client.close_many(py, fds, false).unwrap();
    });
}

#[test]
fn subset_error_mapping_rejects_indices_outside_the_submitted_subset() {
    let positions = [2, 5];
    for index in [None, Some(0), Some(1), Some(2), Some(5), Some(99)] {
        let cause = vfsi_core::internal::errors::with_context(
            vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Nfs(13)),
            "metadata",
            "/stale",
        );
        let source = match index {
            Some(index) => IndexedError::at(index, cause),
            None => IndexedError::unattributed(cause),
        };
        let error = remap_subset_error(source, &positions);
        match index {
            Some(index) if index >= positions.len() => {
                assert_eq!(error.index(), None);
                assert_eq!(vfsi_core::internal::errors::path(error.cause()), None);
                assert_eq!(
                    vfsi_core::transport_kind(error.cause()),
                    Some(vfsi_core::TransportKind::InvalidReply)
                );
            }
            _ => {
                assert_eq!(error.index(), index.map(|index| positions[index]));
                assert_eq!(
                    vfsi_core::native_status(error.cause()),
                    Some(vfsi_core::StatusCode::Nfs(13))
                );
                assert_eq!(
                    vfsi_core::internal::errors::path(error.cause()),
                    Some(Path::new("/stale"))
                );
                assert_eq!(
                    vfsi_core::internal::errors::operation(error.cause()),
                    Some("metadata")
                );
            }
        }
    }
}

#[test]
fn scalar_backed_bulk_listings_keep_the_failing_input_and_filename() {
    Python::initialize();
    Python::attach(|py| {
        for recursive in [false, true] {
            let root = prr_test_support::TestRoot::new();
            std::fs::create_dir(root.0.join("first")).unwrap();
            let client = prr_test_support::client(vfsi_posix::backend(&root.0).unwrap());
            let error = client
                .listdir_many(
                    py,
                    vec!["/first".into(), "/missing".into()],
                    recursive,
                    None,
                    None,
                )
                .unwrap_err();
            let value = error.value(py);
            assert!(error.is_instance_of::<PyFileNotFoundError>(py));
            assert_eq!(
                value.getattr("index").unwrap().extract::<usize>().unwrap(),
                1
            );
            assert_eq!(
                value
                    .getattr("filename")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "/missing"
            );
            assert!(root.0.join("first").is_dir());
        }
    });
}

#[test]
fn scalar_backed_bulk_listing_budget_failure_keeps_its_input() {
    Python::initialize();
    Python::attach(|py| {
        let root = prr_test_support::TestRoot::new();
        std::fs::create_dir(root.0.join("first")).unwrap();
        std::fs::create_dir(root.0.join("second")).unwrap();
        std::fs::write(root.0.join("second/a"), b"a").unwrap();
        std::fs::write(root.0.join("second/b"), b"b").unwrap();
        let mut client = prr_test_support::client(vfsi_posix::backend(&root.0).unwrap());
        client.directory_max_entries = 1;
        let error = client
            .listdir_many(
                py,
                vec!["/first".into(), "/second".into()],
                false,
                None,
                None,
            )
            .unwrap_err();
        let value = error.value(py);
        assert_eq!(
            value.getattr("errno").unwrap().extract::<i32>().unwrap(),
            libc::EFBIG
        );
        assert_eq!(
            value.getattr("index").unwrap().extract::<usize>().unwrap(),
            1
        );
        assert_eq!(
            value
                .getattr("filename")
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "/second"
        );
    });
}

#[test]
fn same_file_sentinel_is_adapter_local_without_fake_native_status() {
    Python::initialize();
    Python::attach(|py| {
        let cause = same_file_error();
        assert_eq!(cause.raw_os_error(), None);
        assert_eq!(vfsi_core::native_status(&cause), None);
        let error = to_py_err(cause, Some(Path::new("/alias")), Some(2));
        let value = error.value(py);
        assert_eq!(
            value.getattr("errno").unwrap().extract::<u32>().unwrap(),
            ERR_SAME_FILE
        );
        assert_eq!(
            value.getattr("index").unwrap().extract::<usize>().unwrap(),
            2
        );
        assert!(!value.hasattr("status_code").unwrap());
        assert!(!value.hasattr("status_domain").unwrap());
    });
}

#[test]
fn malformed_scalar_write_completions_are_nonretryable_invalid_replies() {
    Python::initialize();
    for (method, overflow) in [
        ("write", false),
        ("write", true),
        ("pwrite", false),
        ("write_positioned", false),
        ("write_positioned", true),
    ] {
        let root = prr_test_support::TestRoot::new();
        let mut backend = prr_test_support::FaultBackend::new(&root.0, None);
        backend.write_overreports = !overflow;
        backend.write_result_offset = overflow.then_some(u64::MAX);
        let file = vfsi_sync::backend::HandleBackend::open_raw_impl(
            &mut backend.inner,
            Path::new("/data"),
            libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC,
            0o600,
        )
        .unwrap();
        let fd = i64::from(file.fd().unwrap());
        let calls = backend.write_calls.clone();
        let client = prr_test_support::client(backend);
        Python::attach(|py| {
            let error = match method {
                "write" => client.write(py, fd, b"abc".to_vec()).unwrap_err(),
                "pwrite" => client.pwrite(py, fd, b"abc".to_vec(), 0).unwrap_err(),
                _ => client
                    .write_positioned(py, fd, b"abc".to_vec())
                    .unwrap_err(),
            };
            assert!(error.is_instance_of::<PyOSError>(py));
            assert_eq!(
                error
                    .value(py)
                    .getattr("transport_kind")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "invalid_reply"
            );
            assert!(!error.value(py).hasattr("index").unwrap());
            assert!(error.to_string().contains("backend contract violation"));
            client.close_many(py, vec![fd], false).unwrap();
        });
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert_eq!(std::fs::read(root.0.join("data")).unwrap(), b"abc");
    }
}

#[test]
fn scalar_write_errors_preserve_mutation_certainty_and_prefix() {
    use vfsi_core::{IoProgress, OpError};
    Python::initialize();
    for operation in ["write", "pwrite", "write_positioned"] {
        for has_prefix in [false, true] {
            let root = prr_test_support::TestRoot::new();
            let mut backend = prr_test_support::FaultBackend::new(&root.0, None);
            let cause = std::io::Error::from_raw_os_error(libc::ENOSPC);
            let error = if has_prefix {
                OpError::failed(cause, Some(IoProgress::Write { bytes_written: 2 }))
            } else {
                OpError::unknown(cause, None)
            };
            backend.write_item_errors.push((0, error));
            let file = vfsi_sync::backend::HandleBackend::open_raw_impl(
                &mut backend.inner,
                Path::new("/data"),
                libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
                0o600,
            )
            .unwrap();
            let fd = i64::from(file.fd().unwrap());
            let client = prr_test_support::client(backend);
            Python::attach(|py| {
                let data = b"abc".to_vec();
                let error = match operation {
                    "write" => client.write(py, fd, data).unwrap_err(),
                    "pwrite" => client.pwrite(py, fd, data, 0).unwrap_err(),
                    _ => client.write_positioned(py, fd, data).unwrap_err(),
                };
                let value = error.value(py);
                assert_eq!(
                    value.getattr("errno").unwrap().extract::<i32>().unwrap(),
                    libc::ENOSPC
                );
                assert_eq!(
                    value
                        .getattr("failure_state")
                        .unwrap()
                        .extract::<String>()
                        .unwrap(),
                    if has_prefix { "failed" } else { "unknown" }
                );
                if has_prefix {
                    assert_eq!(
                        value
                            .getattr("bytes_written")
                            .unwrap()
                            .extract::<usize>()
                            .unwrap(),
                        2
                    );
                }
                assert!(!value.hasattr("index").unwrap());
                client.close(py, fd).unwrap();
            });
        }
    }
}

#[test]
fn malformed_copy_progress_preserves_the_previous_extent_prefix() {
    use vfsi_core::{IoProgress, OpError};

    Python::initialize();
    let mut failures = ErrorMap::new();
    let invalid = OpError::failed(
        std::io::Error::from_raw_os_error(libc::EIO),
        Some(IoProgress::Write { bytes_written: 5 }),
    );
    let error = record_copy_failure(&mut failures, 2, invalid, 17, Some(4)).unwrap_err();
    assert!(failures.is_empty());
    Python::attach(|py| {
        let value = error.value(py);
        assert_eq!(
            value.getattr("index").unwrap().extract::<usize>().unwrap(),
            2
        );
        assert_eq!(
            value
                .getattr("bytes_written")
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            17
        );
        assert_eq!(
            value
                .getattr("failure_state")
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "unknown"
        );
        assert_eq!(
            value
                .getattr("transport_kind")
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "invalid_reply"
        );
    });
}
