use super::prr_test_support::{FaultBackend, TestRoot, client};
use super::*;

#[test]
fn small_copy_identity_failures_prevent_mutation_and_keep_original_indices() {
    Python::initialize();
    for (position, code) in [
        (0, ERR_ACCES),
        (1, ERR_ACCES),
        (0, ERR_NOENT),
        (1, libc::EIO as u32),
    ] {
        let root = TestRoot::new();
        let source = root.0.join("source");
        std::fs::write(&source, b"protected").unwrap();
        std::fs::hard_link(&source, root.0.join("alias")).unwrap();
        std::fs::write(root.0.join("other"), b"healthy").unwrap();
        let mut backend = FaultBackend::new(&root.0, None);
        backend.attrs_errors.push_back(Some(IndexedError::at(
            position,
            std::io::Error::from_raw_os_error((code) as i32),
        )));
        let writes = backend.write_calls.clone();
        Python::attach(|py| {
            let (copied, errors) = client(backend)
                .copy_many(
                    py,
                    vec![
                        ("/missing".into(), "/unused".into()),
                        ("/source".into(), "/alias".into()),
                        ("/other".into(), "/new".into()),
                    ],
                )
                .unwrap();
            assert_eq!(copied, vec![None, None, Some(7)]);
            assert_eq!(
                error_codes(&errors),
                HashMap::from([(0, ERR_NOENT), (1, code)])
            );
        });
        assert_eq!(*writes.lock().unwrap(), vec![vec![PathBuf::from("/new")]]);
        assert_eq!(std::fs::read(&source).unwrap(), b"protected");
        assert_eq!(std::fs::read(root.0.join("new")).unwrap(), b"healthy");
    }
}

#[test]
fn small_copy_allows_missing_destinations_but_still_rejects_aliases() {
    Python::initialize();
    let root = TestRoot::new();
    let source = root.0.join("source");
    std::fs::write(&source, b"protected").unwrap();
    std::fs::hard_link(&source, root.0.join("alias")).unwrap();
    let backend = FaultBackend::new(&root.0, None);
    let writes = backend.write_calls.clone();
    Python::attach(|py| {
        let (copied, errors) = client(backend)
            .copy_many(
                py,
                vec![
                    ("/source".into(), "/alias".into()),
                    ("/source".into(), "/new".into()),
                ],
            )
            .unwrap();
        assert_eq!(copied, vec![None, Some(9)]);
        assert_eq!(error_codes(&errors), HashMap::from([(0, ERR_SAME_FILE)]));
    });
    assert_eq!(*writes.lock().unwrap(), vec![vec![PathBuf::from("/new")]]);
    assert_eq!(std::fs::read(root.0.join("new")).unwrap(), b"protected");
}

#[test]
fn small_copy_checks_lookup_aliases_omitted_by_directory_listing() {
    Python::initialize();
    let root = TestRoot::new();
    let source = root.0.join("report");
    std::fs::write(&source, b"protected").unwrap();
    // Model a case-preserving directory whose lookup accepts another spelling.
    std::fs::hard_link(&source, root.0.join("REPORT")).unwrap();
    let mut backend = FaultBackend::new(&root.0, None);
    backend.listing_omission = Some("/REPORT".into());
    let writes = backend.write_calls.clone();
    Python::attach(|py| {
        let (copied, errors) = client(backend)
            .copy_many(
                py,
                vec![
                    ("/report".into(), "/REPORT".into()),
                    ("/report".into(), "/new".into()),
                ],
            )
            .unwrap();
        assert_eq!(copied, vec![None, Some(9)]);
        assert_eq!(error_codes(&errors), HashMap::from([(0, ERR_SAME_FILE)]));
    });
    assert_eq!(*writes.lock().unwrap(), vec![vec![PathBuf::from("/new")]]);
    assert_eq!(std::fs::read(source).unwrap(), b"protected");
    assert_eq!(std::fs::read(root.0.join("new")).unwrap(), b"protected");
}

#[test]
fn copy_skips_lookup_only_for_fully_enumerated_empty_parents() {
    let root = TestRoot::new();
    std::fs::create_dir(root.0.join("one")).unwrap();
    std::fs::create_dir(root.0.join("two")).unwrap();
    let mut backend = FaultBackend::new(&root.0, None);
    let paths = [Path::new("/one/first"), Path::new("/two/second")];
    assert!(copy_destination_parents_are_empty(
        &mut backend,
        paths.into_iter()
    ));
    assert!(!copy_destination_parents_are_empty(
        &mut backend,
        [paths[0], Path::new("/missing/second")].into_iter()
    ));
    for path in ["/two/..", "/two/.", "/two/"] {
        assert!(!copy_destination_parents_are_empty(
            &mut backend,
            [paths[0], Path::new(path)].into_iter()
        ));
    }
    std::fs::write(root.0.join("two/SECOND"), b"lookup candidate").unwrap();
    assert!(!copy_destination_parents_are_empty(
        &mut backend,
        paths.into_iter()
    ));
}

#[test]
fn copy_waves_order_missing_paths_without_splitting_proven_distinct_objects() {
    let root = TestRoot::new();
    std::fs::write(root.0.join("one"), b"one").unwrap();
    std::fs::write(root.0.join("two"), b"two").unwrap();
    let mut backend = FaultBackend::new(&root.0, None);
    let dests = ["/new", "/failed", "/one", "/NEW", "/two"].map(PathBuf::from);
    let ends = copy_destination_boundaries(&mut backend, &dests, &[0, 2, 3, 4]).unwrap();
    assert_eq!(ends, vec![3, 5]);
}

#[test]
fn copy_waves_keep_order_when_destination_identity_lookup_fails() {
    let root = TestRoot::new();
    let source = root.0.join("one");
    std::fs::write(&source, b"one").unwrap();
    std::fs::write(root.0.join("two"), b"two").unwrap();
    std::fs::hard_link(source, root.0.join("one-alias")).unwrap();
    let mut backend = FaultBackend::new(&root.0, None);
    backend
        .attrs_item_errors
        .push((2, std::io::Error::from_raw_os_error(libc::EACCES)));
    let dests = ["/one", "/two", "/one-alias"].map(PathBuf::from);
    let ends = copy_destination_boundaries(&mut backend, &dests, &[0, 1, 2]).unwrap();
    assert_eq!(ends, vec![1, 2, 3]);
}

#[test]
fn copy_rejects_existing_destination_when_file_identity_is_incomplete() {
    Python::initialize();
    for source_size in [9, 2048] {
        for omit in ["/source", "/alias"] {
            for symlink in [false, true] {
                let root = TestRoot::new();
                let source = root.0.join("source");
                let alias = root.0.join("alias");
                let contents = vec![b's'; source_size];
                std::fs::write(&source, &contents).unwrap();
                if symlink {
                    std::os::unix::fs::symlink("source", &alias).unwrap();
                } else {
                    std::fs::hard_link(&source, &alias).unwrap();
                }
                std::fs::write(root.0.join("other"), b"healthy").unwrap();
                std::fs::write(root.0.join("existing"), b"destination").unwrap();
                let mut backend = FaultBackend::new(&root.0, None);
                backend.attrs_omit_fileid = Some(omit.into());
                let writes = backend.write_calls.clone();
                let extents = backend.extent_calls.clone();
                Python::attach(|py| {
                    let (copied, errors) = client(backend)
                        .copy_many(
                            py,
                            vec![
                                ("/missing".into(), "/unused".into()),
                                ("/source".into(), "/alias".into()),
                                ("/source".into(), "/new".into()),
                                ("/other".into(), "/existing".into()),
                            ],
                        )
                        .unwrap();
                    assert_eq!(copied, vec![None, None, Some(source_size as u64), Some(7)]);
                    assert_eq!(errors.len(), 2);
                    assert_eq!(errors[&0].kind(), std::io::ErrorKind::NotFound);
                    assert_eq!(errors[&1].kind(), std::io::ErrorKind::Unsupported);
                });
                assert_eq!(std::fs::read(&source).unwrap(), contents);
                assert_eq!(std::fs::read(&alias).unwrap(), contents);
                assert_eq!(std::fs::read(root.0.join("new")).unwrap(), contents);
                assert_eq!(std::fs::read(root.0.join("existing")).unwrap(), b"healthy");
                assert!(
                    !writes
                        .lock()
                        .unwrap()
                        .iter()
                        .flatten()
                        .any(|path| path == Path::new("/alias"))
                );
                assert_eq!(
                    extents
                        .lock()
                        .unwrap()
                        .iter()
                        .flatten()
                        .filter(|path| path.as_path() == Path::new("/source"))
                        .count(),
                    usize::from(source_size > 1024)
                );
            }
        }
    }
}

#[test]
fn single_small_copy_allows_absent_destination() {
    Python::initialize();
    let root = TestRoot::new();
    std::fs::write(root.0.join("source"), b"contents").unwrap();
    let backend = FaultBackend::new(&root.0, None);
    let attrs = backend.attrs_calls.clone();
    let writes = backend.write_calls.clone();
    Python::attach(|py| {
        let (copied, errors) = client(backend)
            .copy_many(py, vec![("/source".into(), "/new".into())])
            .unwrap();
        assert_eq!(copied, vec![Some(8)]);
        assert!(errors.is_empty());
    });
    assert_eq!(
        *attrs.lock().unwrap(),
        vec![vec![PathBuf::from("/source"), "/new".into()]]
    );
    assert_eq!(*writes.lock().unwrap(), vec![vec![PathBuf::from("/new")]]);
    assert_eq!(std::fs::read(root.0.join("new")).unwrap(), b"contents");
}

#[test]
fn large_copy_keeps_nonprefix_successes_without_replaying_or_claiming_failed_inputs() {
    Python::initialize();
    for uncertain in [false, true] {
        let root = TestRoot::new();
        for name in ["first", "bad", "last"] {
            std::fs::write(root.0.join(name), vec![name.as_bytes()[0]; 2048]).unwrap();
        }
        for dest in ["one", "two", "three"] {
            std::fs::write(root.0.join(dest), b"retained").unwrap();
        }
        let mut backend = FaultBackend::new(&root.0, None);
        let cause = std::io::Error::from_raw_os_error(ERR_ACCES as i32);
        let error = if uncertain {
            vfsi_core::OpError::unknown(cause, None)
        } else {
            vfsi_core::OpError::failed(cause, None)
        };
        backend.extent_item_errors.push((1, error));
        let calls = backend.extent_calls.clone();
        Python::attach(|py| {
            let result = client(backend).copy_many(
                py,
                vec![
                    ("/missing".into(), "/unused".into()),
                    ("/first".into(), "/one".into()),
                    ("/bad".into(), "/two".into()),
                    ("/last".into(), "/three".into()),
                ],
            );
            if uncertain {
                let error = result.unwrap_err();
                let value = error.value(py);
                assert!(error.is_instance_of::<PyPermissionError>(py));
                assert_eq!(
                    value.getattr("index").unwrap().extract::<usize>().unwrap(),
                    2
                );
                assert_eq!(
                    value
                        .getattr("_completed_copies")
                        .unwrap()
                        .extract::<Vec<(usize, u64)>>()
                        .unwrap(),
                    vec![(1, 2048), (3, 2048)],
                );
            } else {
                let (copied, errors) = result.unwrap();
                assert_eq!(copied, vec![None, Some(2048), None, Some(2048)]);
                assert_eq!(
                    error_codes(&errors),
                    HashMap::from([(0, ERR_NOENT), (2, ERR_ACCES)])
                );
            }
        });
        assert_eq!(
            *calls.lock().unwrap(),
            vec![vec![PathBuf::from("/first"), "/bad".into(), "/last".into()]]
        );
        assert_eq!(std::fs::read(root.0.join("two")).unwrap(), b"retained");
        assert_eq!(std::fs::read(root.0.join("one")).unwrap(), vec![b'f'; 2048]);
        assert_eq!(
            std::fs::read(root.0.join("three")).unwrap(),
            vec![b'l'; 2048]
        );
    }
}

#[test]
fn small_copy_keeps_nonprefix_successes_without_replaying_truncating_writes() {
    Python::initialize();
    for uncertain in [false, true] {
        let root = TestRoot::new();
        for name in ["first", "bad", "last"] {
            std::fs::write(root.0.join(name), name.as_bytes()).unwrap();
        }
        let mut backend = FaultBackend::new(&root.0, None);
        let cause = std::io::Error::from_raw_os_error((ERR_ACCES) as i32);
        let error = if uncertain {
            vfsi_core::OpError::unknown(cause, None)
        } else {
            vfsi_core::OpError::failed(cause, None)
        };
        backend.write_item_errors.push((1, error));
        backend.replace_after_write_error =
            Some((root.0.join("three"), b"intervening writer".to_vec()));
        let calls = backend.write_calls.clone();
        Python::attach(|py| {
            let result = client(backend).copy_many(
                py,
                vec![
                    ("/missing".into(), "/unused".into()),
                    ("/first".into(), "/one".into()),
                    ("/bad".into(), "/two".into()),
                    ("/last".into(), "/three".into()),
                ],
            );
            if uncertain {
                let error = result.unwrap_err();
                let value = error.value(py);
                assert!(error.is_instance_of::<PyPermissionError>(py));
                assert_eq!(
                    value.getattr("index").unwrap().extract::<usize>().unwrap(),
                    2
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
                        .getattr("_completed_copies")
                        .unwrap()
                        .extract::<Vec<(usize, u64)>>()
                        .unwrap(),
                    vec![(1, 5), (3, 4)]
                );
            } else {
                let (copied, errors) = result.unwrap();
                assert_eq!(copied, vec![None, Some(5), None, Some(4)]);
                assert_eq!(
                    error_codes(&errors),
                    HashMap::from([(0, ERR_NOENT), (2, ERR_ACCES)])
                );
            }
        });
        assert_eq!(
            *calls.lock().unwrap(),
            vec![vec![PathBuf::from("/one"), "/two".into(), "/three".into()]]
        );
        assert_eq!(std::fs::read(root.0.join("one")).unwrap(), b"first");
        assert!(!root.0.join("two").exists());
        assert_eq!(
            std::fs::read(root.0.join("three")).unwrap(),
            b"intervening writer"
        );
    }
}

#[test]
fn oversized_copy_stops_at_actual_eof_after_source_shrinks() {
    Python::initialize();
    let root = TestRoot::new();
    let source = root.0.join("source");
    std::fs::write(&source, b"payload").unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&source)
        .unwrap()
        .set_len((COPY_CHUNK_SIZE + 4096) as u64)
        .unwrap();
    std::fs::write(root.0.join("target"), b"old destination with a longer tail").unwrap();
    std::fs::write(root.0.join("sibling"), vec![b's'; 2048]).unwrap();
    let mut backend = FaultBackend::new(&root.0, None);
    backend.truncate_before_extent = Some((source, 3));
    let calls = backend.extent_calls.clone();
    Python::attach(|py| {
        let (copied, errors) = client(backend)
            .copy_many(
                py,
                vec![
                    ("/source".into(), "/target".into()),
                    ("/sibling".into(), "/healthy".into()),
                ],
            )
            .unwrap();
        assert_eq!(copied, vec![Some(3), Some(2048)]);
        assert!(errors.is_empty());
    });
    assert_eq!(
        *calls.lock().unwrap(),
        vec![vec![PathBuf::from("/source"), PathBuf::from("/sibling")]]
    );
    assert_eq!(std::fs::read(root.0.join("target")).unwrap(), b"pay");
    assert_eq!(
        std::fs::read(root.0.join("healthy")).unwrap(),
        vec![b's'; 2048]
    );
}

#[test]
fn oversized_copy_rejects_missing_size_without_truncating_destination() {
    Python::initialize();
    let root = TestRoot::new();
    for name in ["large", "healthy"] {
        std::fs::write(root.0.join(name), vec![name.as_bytes()[0]; 2048]).unwrap();
    }
    std::fs::write(root.0.join("destination"), b"retained destination").unwrap();
    let mut backend = FaultBackend::new(&root.0, None);
    backend.attrs_omit_size = Some(0);
    let calls = backend.extent_calls.clone();
    let attrs = backend.attrs_calls.clone();
    Python::attach(|py| {
        let (copied, errors) = client(backend)
            .copy_many(
                py,
                vec![
                    ("/missing".into(), "/unused".into()),
                    ("/large".into(), "/destination".into()),
                    ("/healthy".into(), "/new".into()),
                ],
            )
            .unwrap();
        assert_eq!(copied, vec![None, None, Some(2048)]);
        assert_eq!(errors.len(), 2);
        assert_eq!(errors[&0].raw_os_error(), Some(libc::ENOENT));
        assert_eq!(
            vfsi_core::transport_kind(&errors[&1]),
            Some(vfsi_core::TransportKind::InvalidReply)
        );
    });
    assert_eq!(
        *calls.lock().unwrap(),
        vec![vec![PathBuf::from("/healthy")]]
    );
    assert_eq!(
        std::fs::read(root.0.join("destination")).unwrap(),
        b"retained destination"
    );
    assert_eq!(std::fs::read(root.0.join("new")).unwrap(), vec![b'h'; 2048]);
    assert!(
        attrs
            .lock()
            .unwrap()
            .iter()
            .flatten()
            .all(|path| path != Path::new("/unused"))
    );
}

#[test]
fn zero_listing_quotas_never_authorize_copying_to_source_aliases() {
    Python::initialize();
    for symlink in [false, true] {
        for (entries, path_bytes) in [(0, usize::MAX), (100, 0)] {
            let root = TestRoot::new();
            let source = root.0.join("source");
            std::fs::write(&source, b"protected").unwrap();
            let mut pairs = Vec::new();
            for i in 0..12 {
                let alias = format!("alias-{i}");
                if symlink {
                    std::os::unix::fs::symlink("source", root.0.join(&alias)).unwrap();
                } else {
                    std::fs::hard_link(&source, root.0.join(&alias)).unwrap();
                }
                pairs.push((PathBuf::from("/source"), PathBuf::from(format!("/{alias}"))));
            }
            pairs.push(("/source".into(), "/healthy".into()));
            let backend = vfsi_posix::backend(&root.0).unwrap();
            Python::attach(|py| {
                let mut client = client(backend);
                client.directory_max_entries = entries;
                client.directory_max_path_bytes = path_bytes;
                let (copied, errors) = client.copy_many(py, pairs).unwrap();
                assert_eq!(&copied[..12], &[None; 12]);
                assert_eq!(copied[12], Some(9));
                assert_eq!(errors.len(), 12);
                assert!((0..12).all(|i| error_codes(&errors)[&i] == ERR_SAME_FILE));
            });
            assert_eq!(std::fs::read(&source).unwrap(), b"protected");
            assert_eq!(std::fs::read(root.0.join("healthy")).unwrap(), b"protected");
        }
    }
}

#[test]
fn oversized_extent_reply_retains_only_the_confirmed_prefix() {
    Python::initialize();
    let root = TestRoot::new();
    let chunk = COPY_CHUNK_SIZE as u64;
    std::fs::File::create(root.0.join("source"))
        .unwrap()
        .set_len(chunk + 1)
        .unwrap();
    std::fs::write(root.0.join("target"), b"old").unwrap();
    let mut backend = FaultBackend::new(&root.0, None);
    backend.extent_counts.extend([chunk, 2]);
    Python::attach(|py| {
        let error = client(backend)
            .copy_many(
                py,
                vec![
                    ("/missing".into(), "/unused".into()),
                    ("/source".into(), "/target".into()),
                ],
            )
            .unwrap_err();
        let value = error.value(py);
        assert_eq!(
            value.getattr("index").unwrap().extract::<usize>().unwrap(),
            1
        );
        assert_eq!(
            value
                .getattr("bytes_written")
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            chunk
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
