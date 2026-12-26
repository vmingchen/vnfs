use super::prr_test_support::{FaultBackend, TestRoot, client};
use super::*;
use vfsi_sync::backend::HandleBackend;

#[test]
fn ranged_reads_keep_successes_around_multiple_missing_inputs_in_one_call() {
    Python::initialize();
    let root = TestRoot::new();
    for (name, data) in [("a", b"abcd"), ("b", b"efgh"), ("c", b"ijkl")] {
        std::fs::write(root.0.join(name), data).unwrap();
    }
    let backend = FaultBackend::new(&root.0, None);
    let calls = backend.read_calls.clone();
    Python::attach(|py| {
        let (data, errors) = client(backend)
            .read_many(
                py,
                vec![
                    "/a".into(),
                    "/missing-a".into(),
                    "/b".into(),
                    "/missing-b".into(),
                    "/c".into(),
                ],
                vec![0; 5],
                Some(vec![Some(4); 5]),
            )
            .unwrap();
        assert_eq!(
            data,
            [
                Some(b"abcd".to_vec()),
                None,
                Some(b"efgh".to_vec()),
                None,
                Some(b"ijkl".to_vec())
            ]
        );
        assert_eq!(
            error_codes(&errors),
            HashMap::from([(1, ERR_NOENT), (3, ERR_NOENT)])
        );
    });
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[test]
fn descriptor_reads_keep_valid_siblings_around_an_invalid_handle_in_one_call() {
    Python::initialize();
    let root = TestRoot::new();
    std::fs::write(root.0.join("file"), b"abcdef").unwrap();
    let mut backend = FaultBackend::new(&root.0, None);
    let file = backend
        .inner
        .open_raw_impl(Path::new("/file"), libc::O_RDONLY, 0)
        .unwrap();
    let fd = i64::from(file.fd().unwrap());
    let calls = backend.read_calls.clone();
    Python::attach(|py| {
        let (data, errors) = client(backend)
            .pread_many(
                py,
                vec![fd, i64::from(i32::MAX), fd],
                vec![0, 0, 4],
                vec![2; 3],
            )
            .unwrap();
        assert_eq!(data, [Some(b"ab".to_vec()), None, Some(b"ef".to_vec())]);
        assert_eq!(
            error_codes(&errors),
            HashMap::from([(1, libc::EBADF as u32)])
        );
    });
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[test]
fn whole_file_reads_keep_successes_around_missing_inputs_in_one_batch() {
    let root = TestRoot::new();
    for (name, data) in [("a", b"aaa"), ("b", b"bbb"), ("c", b"ccc")] {
        std::fs::write(root.0.join(name), data).unwrap();
    }
    let mut backend = FaultBackend::new(&root.0, None);
    let calls = backend.read_all_calls.clone();
    let paths: Vec<_> = ["/a", "/missing-1", "/b", "/missing-2", "/c"]
        .into_iter()
        .map(PathBuf::from)
        .collect();
    let (data, errors) = read_allv_impl(&mut backend, &paths, 1024).unwrap();
    assert_eq!(
        data,
        [
            Some(b"aaa".to_vec()),
            None,
            Some(b"bbb".to_vec()),
            None,
            Some(b"ccc".to_vec())
        ]
    );
    assert_eq!(
        error_codes(&errors),
        HashMap::from([(1, ERR_NOENT), (3, ERR_NOENT)])
    );
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0], paths);
}

#[test]
fn positioned_outcomes_preserve_transport_failures_and_successful_siblings() {
    Python::initialize();
    let root = TestRoot::new();
    std::fs::write(root.0.join("file"), b"abcdef").unwrap();
    let mut backend = FaultBackend::new(&root.0, None);
    let file = backend
        .inner
        .open_raw_impl(Path::new("/file"), libc::O_RDONLY, 0)
        .unwrap();
    let fd = file.fd().unwrap() as i64;
    backend.read_item_errors = vec![(
        1,
        vfsi_core::internal::errors::transport(vfsi_core::TransportKind::Other, "lost middle read"),
    )];
    let calls = backend.read_calls.clone();
    Python::attach(|py| {
        let results = client(backend)
            .preadv(py, vec![fd; 3], vec![0, 2, 4], vec![2; 3])
            .unwrap();
        assert_eq!(results[0].bind(py).extract::<Vec<u8>>().unwrap(), b"ab");
        assert_eq!(results[2].bind(py).extract::<Vec<u8>>().unwrap(), b"ef");
        assert!(results[1].bind(py).is_instance_of::<PyConnectionError>());
        assert_eq!(
            results[1]
                .bind(py)
                .getattr("failure_state")
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "unknown"
        );
    });
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[test]
fn positioned_write_outcomes_keep_progress_and_later_success_without_replay() {
    Python::initialize();
    let root = TestRoot::new();
    std::fs::write(root.0.join("file"), b"------").unwrap();
    let mut backend = FaultBackend::new(&root.0, None);
    let file = backend
        .inner
        .open_raw_impl(Path::new("/file"), libc::O_WRONLY, 0)
        .unwrap();
    let fd = file.fd().unwrap() as i64;
    backend.write_item_errors = vec![(
        1,
        vfsi_core::OpError::unknown(
            vfsi_core::internal::errors::transport(vfsi_core::TransportKind::Other, "lost write"),
            Some(vfsi_core::IoProgress::Write { bytes_written: 1 }),
        ),
    )];
    let calls = backend.write_calls.clone();
    Python::attach(|py| {
        let results = client(backend)
            .pwritev(
                py,
                vec![fd; 3],
                vec![0, 2, 4],
                vec![b"ab".to_vec(), b"cd".to_vec(), b"ef".to_vec()],
            )
            .unwrap();
        assert_eq!(results[0].bind(py).extract::<usize>().unwrap(), 2);
        assert_eq!(results[2].bind(py).extract::<usize>().unwrap(), 2);
        let error = results[1].bind(py);
        assert_eq!(
            error
                .getattr("failure_state")
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "unknown"
        );
        assert_eq!(
            error
                .getattr("bytes_written")
                .unwrap()
                .extract::<usize>()
                .unwrap(),
            1
        );
    });
    assert_eq!(calls.lock().unwrap().len(), 1);
    assert_eq!(std::fs::read(root.0.join("file")).unwrap(), b"ab--ef");
}

#[test]
fn operation_exceptions_preserve_each_failure_state_and_owned_read_prefix() {
    Python::initialize();
    Python::attach(|py| {
        for (state, error) in [
            (
                "not_attempted",
                vfsi_core::OpError::not_attempted(std::io::Error::from_raw_os_error(libc::EBADF)),
            ),
            (
                "failed",
                vfsi_core::OpError::failed(std::io::Error::from_raw_os_error(libc::EIO), None),
            ),
            (
                "unknown",
                vfsi_core::OpError::unknown(
                    vfsi_core::internal::errors::transport(vfsi_core::TransportKind::Other, "lost"),
                    Some(vfsi_core::IoProgress::Read(
                        vfsi_core::api::ReadOutput::owned(9, b"prefix".to_vec(), false),
                    )),
                ),
            ),
        ] {
            let result = operation_exception(py, 2, error).unwrap();
            assert_eq!(
                result
                    .bind(py)
                    .getattr("failure_state")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                state
            );
            assert_eq!(
                result
                    .bind(py)
                    .getattr("index")
                    .unwrap()
                    .extract::<usize>()
                    .unwrap(),
                2
            );
            if state == "unknown" {
                assert_eq!(
                    result
                        .bind(py)
                        .getattr("read_prefix")
                        .unwrap()
                        .extract::<Vec<u8>>()
                        .unwrap(),
                    b"prefix"
                );
                assert_eq!(
                    result
                        .bind(py)
                        .getattr("read_offset")
                        .unwrap()
                        .extract::<u64>()
                        .unwrap(),
                    9
                );
            } else {
                assert!(!result.bind(py).hasattr("read_prefix").unwrap());
            }
        }
    });
}

#[test]
fn unsupported_outcomes_preserve_the_existing_python_exception_class() {
    Python::initialize();
    Python::attach(|py| {
        let error = operation_exception(
            py,
            0,
            vfsi_core::OpError::not_attempted(std::io::Error::from(
                std::io::ErrorKind::Unsupported,
            )),
        )
        .unwrap();
        assert!(error.bind(py).is_instance_of::<PyNotImplementedError>());
        assert_eq!(
            error
                .bind(py)
                .getattr("failure_state")
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "not_attempted"
        );
    });
}

#[test]
fn independent_whole_file_reads_keep_values_around_missing_paths() {
    Python::initialize();
    let root = TestRoot::new();
    std::fs::write(root.0.join("a"), b"aaa").unwrap();
    std::fs::write(root.0.join("b"), b"bbb").unwrap();
    let backend = FaultBackend::new(&root.0, None);
    let calls = backend.read_all_calls.clone();
    Python::attach(|py| {
        let results = client(backend)
            .read_allv(py, vec!["/a".into(), "/missing".into(), "/b".into()], None)
            .unwrap();
        assert_eq!(results[0].bind(py).extract::<Vec<u8>>().unwrap(), b"aaa");
        assert_eq!(results[2].bind(py).extract::<Vec<u8>>().unwrap(), b"bbb");
        assert!(results[1].bind(py).is_instance_of::<PyFileNotFoundError>());
        assert_eq!(
            results[1]
                .bind(py)
                .getattr("failure_state")
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "failed"
        );
    });
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[test]
fn whole_file_validation_charges_only_valid_returned_prefixes() {
    use vfsi_core::{FailureState, IoProgress, OpError, TransportKind};
    let root = TestRoot::new();
    std::fs::write(root.0.join("first"), b"").unwrap();
    std::fs::write(root.0.join("healthy"), b"ab").unwrap();
    let paths = vec!["/first".into(), "/healthy".into()];
    for prefix in [
        vfsi_core::api::ReadOutput::owned(1, b"xx".to_vec(), false),
        vfsi_core::api::ReadOutput::owned(0, b"xxx".to_vec(), false),
        vfsi_core::api::ReadOutput::buffered(0, 2, false),
    ] {
        let mut backend = FaultBackend::new(&root.0, None);
        backend.read_all_item_errors = vec![(
            0,
            OpError::failed(
                std::io::Error::from_raw_os_error(libc::EIO),
                Some(IoProgress::Read(prefix)),
            ),
        )];
        let mut outcomes = read_all_outcomes_impl(&mut backend, &paths, 2)
            .unwrap()
            .into_iter();
        let error = outcomes.next().unwrap().unwrap_err();
        assert_eq!(error.state(), FailureState::Unknown);
        assert_eq!(
            vfsi_core::transport_kind(error.cause()),
            Some(TransportKind::InvalidReply)
        );
        assert!(error.progress().is_none());
        assert_eq!(outcomes.next().unwrap().unwrap(), b"ab");
    }
    // A valid exported failure prefix still consumes the shared budget.
    let mut backend = FaultBackend::new(&root.0, None);
    backend.read_all_item_errors = vec![(
        0,
        OpError::failed(
            std::io::Error::from_raw_os_error(libc::EIO),
            Some(IoProgress::Read(vfsi_core::api::ReadOutput::owned(
                0,
                b"xx".to_vec(),
                false,
            ))),
        ),
    )];
    let outcomes = read_all_outcomes_impl(&mut backend, &paths, 2).unwrap();
    assert_eq!(
        vfsi_core::internal::errors::to_errno(outcomes[0].as_ref().unwrap_err().cause()) as u32,
        libc::EIO as u32
    );
    assert!(outcomes[0].as_ref().unwrap_err().progress().is_some());
    assert_eq!(
        vfsi_core::transport_kind(outcomes[1].as_ref().unwrap_err().cause()),
        Some(TransportKind::InvalidReply)
    );
}

#[test]
fn open_ended_range_with_missing_size_keeps_bounded_sibling() {
    Python::initialize();
    let root = TestRoot::new();
    std::fs::write(root.0.join("data"), b"abcdef").unwrap();
    std::fs::create_dir(root.0.join("dir")).unwrap();
    for (path, errno) in [("/data", libc::EIO), ("/dir", libc::EISDIR)] {
        let mut backend = FaultBackend::new(&root.0, None);
        backend.attrs_omit_size = Some(0);
        Python::attach(|py| {
            let (data, errors) = client(backend)
                .read_many(
                    py,
                    vec!["/data".into(), path.into()],
                    vec![1, 2],
                    Some(vec![Some(4), None]),
                )
                .unwrap();
            assert_eq!(data, [Some(b"bcd".to_vec()), None]);
            assert_eq!(error_codes(&errors), HashMap::from([(1, errno as u32)]));
        });
    }
}

#[test]
fn mixed_ranges_only_fetch_metadata_for_open_ends() {
    Python::initialize();
    let root = TestRoot::new();
    for name in ["bounded", "open", "tail"] {
        std::fs::write(root.0.join(name), b"abcdef").unwrap();
    }
    let backend = FaultBackend::new(&root.0, None);
    let attrs = backend.attrs_calls.clone();
    Python::attach(|py| {
        let (data, errors) = client(backend)
            .read_many(
                py,
                vec!["/bounded".into(), "/open".into(), "/tail".into()],
                vec![1, 2, 3],
                Some(vec![Some(3), None, Some(5)]),
            )
            .unwrap();
        assert_eq!(
            data,
            [
                Some(b"bc".to_vec()),
                Some(b"cdef".to_vec()),
                Some(b"de".to_vec())
            ]
        );
        assert!(errors.is_empty());
    });
    assert_eq!(*attrs.lock().unwrap(), vec![vec![PathBuf::from("/open")]]);
}

#[test]
fn mixed_range_metadata_errors_keep_original_slots() {
    Python::initialize();
    for transport in [false, true] {
        let root = TestRoot::new();
        for name in ["bounded", "first", "tail", "last"] {
            std::fs::write(root.0.join(name), b"abcdef").unwrap();
        }
        let mut backend = FaultBackend::new(&root.0, None);
        let cause = if transport {
            vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Timeout,
                "metadata timeout",
            )
        } else {
            std::io::Error::from_raw_os_error(libc::EACCES)
        };
        backend.attrs_item_errors.push((1, cause));
        let attrs = backend.attrs_calls.clone();
        let reads = backend.read_calls.clone();
        Python::attach(|py| {
            let result = client(backend).read_many(
                py,
                vec![
                    "/bounded".into(),
                    "/first".into(),
                    "/tail".into(),
                    "/last".into(),
                ],
                vec![0; 4],
                Some(vec![Some(2), None, Some(2), None]),
            );
            if transport {
                let error = result.unwrap_err();
                assert_eq!(
                    error
                        .value(py)
                        .getattr("index")
                        .unwrap()
                        .extract::<usize>()
                        .unwrap(),
                    3
                );
                assert_eq!(
                    error
                        .value(py)
                        .getattr("transport_kind")
                        .unwrap()
                        .extract::<String>()
                        .unwrap(),
                    "timeout"
                );
                assert!(reads.lock().unwrap().is_empty());
            } else {
                let (data, errors) = result.unwrap();
                assert_eq!(error_codes(&errors), HashMap::from([(3, ERR_ACCES)]));
                assert_eq!(
                    data,
                    [
                        Some(b"ab".to_vec()),
                        Some(b"abcdef".to_vec()),
                        Some(b"ab".to_vec()),
                        None
                    ]
                );
            }
        });
        assert_eq!(
            *attrs.lock().unwrap(),
            vec![vec![PathBuf::from("/first"), "/last".into()]]
        );
    }
}

#[test]
fn first_ranged_read_reuses_exact_payload_without_retaining_spare_capacity() {
    Python::initialize();
    let root = TestRoot::new();
    let expected = vec![b'x'; 4096];
    std::fs::write(root.0.join("payload"), &expected).unwrap();
    for capacity in [4096, 1024 * 1024] {
        let mut backend = FaultBackend::new(&root.0, None);
        backend.read_buffer_capacity = Some(capacity);
        let buffers = backend.read_buffers.clone();
        Python::attach(|py| {
            let (mut data, errors) = client(backend)
                .read_many(py, vec!["/payload".into()], vec![0], Some(vec![Some(4096)]))
                .unwrap();
            assert!(errors.is_empty());
            let data = data.remove(0).unwrap();
            assert_eq!(data, expected);
            let buffers = buffers.lock().unwrap();
            assert_eq!(buffers.len(), 1);
            let (pointer, length, supplied_capacity) = buffers[0];
            assert_eq!(length, data.len());
            if supplied_capacity == length {
                assert_eq!(
                    data.as_ptr() as usize,
                    pointer,
                    "first exact payload must move"
                );
                assert_eq!(data.capacity(), supplied_capacity);
            } else {
                assert_ne!(data.as_ptr() as usize, pointer);
                assert!(
                    data.capacity() < supplied_capacity,
                    "do not retain oversized backend allocations"
                );
            }
        });
    }
}

#[test]
fn legacy_append_preserves_later_uncertain_outcome() {
    Python::initialize();
    let root = TestRoot::new();
    std::fs::write(root.0.join("file"), b"original").unwrap();
    let mut backend = FaultBackend::new(&root.0, None);
    backend.write_item_errors.push((
        0,
        vfsi_core::OpError::unknown(std::io::Error::from_raw_os_error(libc::EIO), None),
    ));
    let flags = libc::O_WRONLY | libc::O_APPEND;
    let file = backend
        .inner
        .open_raw_impl(Path::new("/file"), flags, 0)
        .unwrap();
    let fd = i64::from(file.fd().unwrap());
    Python::attach(|py| {
        let client = client(backend);
        client.remember_open_flags([(fd, flags)]).unwrap();
        let error = client
            .append_many(py, vec![i64::from(i32::MAX), fd], vec![vec![1], vec![2]])
            .unwrap_err();
        assert_eq!(
            error
                .value(py)
                .getattr("index")
                .unwrap()
                .extract::<usize>()
                .unwrap(),
            1
        );
        assert_eq!(
            error
                .value(py)
                .getattr("failure_state")
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "unknown"
        );
    });
}

#[test]
fn compatibility_writes_retain_uncertain_and_sibling_progress() {
    Python::initialize();
    for append in [false, true] {
        let root = TestRoot::new();
        std::fs::write(root.0.join("file"), b"------").unwrap();
        let mut backend = FaultBackend::new(&root.0, None);
        let flags = libc::O_WRONLY | if append { libc::O_APPEND } else { 0 };
        let fd = backend
            .inner
            .open_raw_impl(Path::new("/file"), flags, 0)
            .unwrap()
            .fd()
            .unwrap() as i64;
        let progress = |bytes_written| Some(vfsi_core::IoProgress::Write { bytes_written });
        backend.write_item_errors = vec![
            (
                0,
                vfsi_core::OpError::failed(
                    std::io::Error::from_raw_os_error(libc::ENOSPC),
                    progress(1),
                ),
            ),
            (
                1,
                vfsi_core::OpError::unknown(std::io::ErrorKind::TimedOut.into(), progress(2)),
            ),
        ];
        let calls = backend.write_calls.clone();
        let client = client(backend);
        Python::attach(|py| {
            let data = vec![b"abc".to_vec(); 3];
            let error = if append {
                client.append_fds.lock().unwrap().insert(fd);
                client.append_many(py, vec![fd; 3], data).unwrap_err()
            } else {
                client
                    .pwrite_many(py, vec![fd; 3], vec![0, 1, 2], data)
                    .unwrap_err()
            };
            let value = error.value(py);
            assert_eq!(
                value
                    .getattr("failure_state")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "unknown"
            );
            assert_eq!(
                value.getattr("index").unwrap().extract::<usize>().unwrap(),
                1
            );
            assert_eq!(
                value
                    .getattr("bytes_written")
                    .unwrap()
                    .extract::<usize>()
                    .unwrap(),
                2
            );
            assert_eq!(
                value
                    .getattr("_completed_writes")
                    .unwrap()
                    .extract::<Vec<usize>>()
                    .unwrap(),
                vec![2]
            );
            assert_eq!(
                value
                    .getattr("_partial_writes")
                    .unwrap()
                    .extract::<Vec<(usize, usize)>>()
                    .unwrap(),
                vec![(0, 1)]
            );
        });
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert_eq!(
            std::fs::read(root.0.join("file")).unwrap(),
            if append {
                &b"------abc"[..]
            } else {
                &b"--abc-"[..]
            }
        );
    }
}
