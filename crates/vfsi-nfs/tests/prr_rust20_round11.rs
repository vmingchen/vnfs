#![cfg(feature = "ffi")]

use std::path::Path;
use vfsi_nfs::NfsVecFs;
use vfsi_sync::backend::{HandleBackend, VectorBackend};
use vfsi_sync::{FileOperand, VfOffset};

fn server() -> Option<String> {
    match std::env::var("VFSI_NFS_SERVER") {
        Ok(server) => Some(server),
        Err(_) => {
            assert_ne!(std::env::var("VFSI_NFS_REQUIRED").as_deref(), Ok("1"));
            None
        }
    }
}
fn minor() -> u32 {
    std::env::var("VFSI_NFS_MINOR")
        .unwrap_or_else(|_| "2".into())
        .parse()
        .unwrap()
}
fn mixed_append(mode: &str) {
    let Some(server) = server() else { return };
    for offset in [VfOffset::Cur, VfOffset::At(0), VfOffset::At(u64::MAX)] {
        for reverse in [false, true] {
            let mut fs = NfsVecFs::connect_minor(&server, minor()).unwrap();
            fs.set_merged_mode(mode);
            let root = format!(
                "/prr-rust11-append-{}-{mode}-{offset:?}-{reverse}",
                std::process::id()
            );
            fs.ensure_dir_impl(Path::new(&root), 0o755).unwrap();
            let first = format!("{root}/first");
            let second = format!("{root}/second");
            for (path, data) in [(&first, b"abc".as_slice()), (&second, b"XYZ")] {
                let file = fs
                    .open_raw_impl(
                        Path::new(path),
                        libc::O_CREAT | libc::O_RDWR | libc::O_TRUNC,
                        0o600,
                    )
                    .unwrap();
                fs.write_raw_impl(&file, 0, data).unwrap();
                fs.close_impl(&file).unwrap();
            }
            let file = fs
                .open_raw_impl(Path::new(&first), libc::O_RDWR | libc::O_APPEND, 0)
                .unwrap();
            let mut requests = vec![
                vfsi_sync::WriteOp::new(file.clone(), offset, b"d".to_vec()),
                vfsi_sync::WriteOp::from_os_path(
                    Path::new(&second),
                    VfOffset::At(0),
                    b"!".to_vec(),
                ),
            ];
            if reverse {
                requests.reverse();
            }
            let results = fs
                .vwrite_impl(&vfsi_sync::test_support::borrow_writes(&requests))
                .and_then(|outcomes| {
                    let count = outcomes.len();
                    vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                        .map_err(vfsi_core::IndexedError::into_cause)
                })
                .unwrap();
            let actual = fs.read_raw_impl(&file, 0, 8).unwrap();
            let other = fs
                .read_raw_impl(&FileOperand::from_path(&second), 0, 8)
                .unwrap();
            fs.close_impl(&file).unwrap();
            {
                let remove_roots: &[&std::path::Path] = &[Path::new(&root)];
                vfsi_core::internal::collect_vec_result(
                    fs.remove_paths_impl(remove_roots, true),
                    remove_roots.len(),
                )
                .map(|_| ())
            }
            .unwrap();
            assert_eq!(
                actual, b"abcd",
                "mode={mode}, offset={offset:?}, reverse={reverse}"
            );
            assert_eq!(other, b"!YZ");
            assert_eq!(results[usize::from(reverse)].offset, 3);
        }
    }
}
#[cfg(feature = "test-faults")]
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

#[test]
fn mixed_append_full() {
    mixed_append("full");
}
#[test]
fn mixed_append_openwrite() {
    mixed_append("openwrite");
}
#[test]
fn mixed_append_off_control() {
    mixed_append("off");
}

#[cfg(feature = "test-faults")]
mod short_merged {
    use super::*;
    use nfsv41_sys::OPEN4_SHARE_ACCESS_BOTH;
    use vfsi_nfs::client::{CloseOp, FileRef, NfsClient, OpenCreate, PathReadOp, PathWriteOp};

    #[test]
    fn path_read_stops_continuations_at_eof_and_keeps_later_siblings() {
        for close in [false, true] {
            for size in [0, 3] {
                let Some((mut client, dir, path, _)) = fixture(&format!("eof-{size}"), close)
                else {
                    return;
                };
                client.max_response_bytes = 4096;
                let (file, state) = client
                    .open(&dir, b"file", OPEN4_SHARE_ACCESS_BOTH, OpenCreate::NoCreate)
                    .unwrap();
                client.setattr(&file, None, Some(size)).unwrap();
                client.close(&file, &state).unwrap();
                let (sibling, state) = client
                    .open(
                        &dir,
                        b"sibling",
                        OPEN4_SHARE_ACCESS_BOTH,
                        OpenCreate::Unchecked,
                    )
                    .unwrap();
                client.write(&sibling, &state, 0, b"sibling").unwrap();
                client.close(&sibling, &state).unwrap();
                let mut sibling_path = path[..path.len() - 4].to_vec();
                sibling_path.extend_from_slice(b"sibling");
                let ops = [
                    PathReadOp {
                        stateid: None,
                        file: FileRef::Path(path.clone()),
                        offset: 0,
                        count: client.read_compound_bytes() * 8,
                    },
                    PathReadOp {
                        stateid: None,
                        file: FileRef::Path(sibling_path),
                        offset: 1,
                        count: 3,
                    },
                ];
                let _ = vfsi_nfs::compound::thread_compound_stats();
                let outcome = client.readv_path_compound(&ops, close).unwrap();
                let compounds = vfsi_nfs::compound::thread_compound_stats().0;
                let (data, eof) = outcome.results[0].as_ref().unwrap();
                assert_eq!(data.len(), size as usize);
                assert!(*eof);
                assert_eq!(outcome.results[1].as_ref().unwrap().0, b"ibl");
                assert!(
                    compounds <= 3,
                    "EOF must stop continuation: {compounds} compounds, close={close}, size={size}"
                );
                client.remove(&dir, "sibling").unwrap();
                cleanup(&mut client, &dir, &path, outcome.opened);
            }
        }
    }

    fn fixture(
        kind: &str,
        close: bool,
    ) -> Option<(NfsClient, vfsi_nfs::client::NfsFh, Vec<u8>, Vec<u8>)> {
        let server = server()?;
        let mut client = NfsClient::connect_minor(&server, minor()).unwrap();
        let root = client.root().clone();
        let name = format!("prr-rust11-{kind}-{}-{close}", std::process::id());
        let dir = client.mkdir(&root, &name).unwrap();
        let (fh, stateid) = client
            .open(
                &dir,
                b"file",
                OPEN4_SHARE_ACCESS_BOTH,
                OpenCreate::Unchecked,
            )
            .unwrap();
        client.set_max_compound_bytes(4096);
        let per = client.per_op_bytes();
        let data: Vec<u8> = (0..per * 2 + 17)
            .map(|index| (index % 251 + 1) as u8)
            .collect();
        for (index, chunk) in data.chunks(per).enumerate() {
            assert_eq!(
                client
                    .write(&fh, &stateid, (index * per) as u64, chunk)
                    .unwrap()
                    .0 as usize,
                chunk.len()
            );
        }
        client.close(&fh, &stateid).unwrap();
        Some((client, dir, format!("{name}/file").into_bytes(), data))
    }
    fn close_opens(
        client: &mut NfsClient,
        opened: Vec<(vfsi_nfs::client::NfsFh, nfsv41_sys::stateid4)>,
    ) {
        // Reopening an alias advances the shared path owner's stateid.
        // Close that owner once with its newest state, including after errors.
        let closes: Vec<_> = opened
            .iter()
            .enumerate()
            .filter(|(index, (fh, _))| !opened[index + 1..].iter().any(|(later, _)| later == fh))
            .map(|(_, (fh, stateid))| CloseOp {
                fh: fh.clone(),
                stateid: *stateid,
            })
            .collect();
        client.close_many_path(&closes).unwrap();
    }
    fn cleanup(
        client: &mut NfsClient,
        dir: &vfsi_nfs::client::NfsFh,
        path: &[u8],
        opened: Vec<(vfsi_nfs::client::NfsFh, nfsv41_sys::stateid4)>,
    ) {
        close_opens(client, opened);
        client.remove(dir, "file").unwrap();
        let root = client.root().clone();
        client
            .remove(
                &root,
                std::str::from_utf8(path.split(|&b| b == b'/').next().unwrap()).unwrap(),
            )
            .unwrap();
    }
    #[test]
    fn short_read_keeps_contiguous_data_across_wire_chunks() {
        for close in [false, true] {
            let Some((mut client, dir, path, data)) = fixture("read", close) else {
                return;
            };
            client.test_short_merged_read_once(7);
            let outcome = client
                .readv_path_compound(
                    &[PathReadOp {
                        file: FileRef::Path(path.clone()),
                        offset: 0,
                        count: data.len(),
                        stateid: None,
                    }],
                    close,
                )
                .unwrap();
            assert!(!client.test_merged_short_pending(), "fault must execute");
            let actual = outcome.results[0].as_ref().unwrap().0.clone();
            cleanup(&mut client, &dir, &path, outcome.opened);
            assert!(
                actual == data,
                "short READ dropped an interior range: got {}, expected {}",
                actual.len(),
                data.len()
            );
        }
    }
    #[test]
    fn short_read_repair_failure_retains_prefix_and_other_completed_input() {
        use std::sync::Arc;
        use vfsi_core::internal::faults::{FaultScript, OpenFaultPoint};
        for close in [false, true] {
            let Some((mut client, dir, path, data)) = fixture("read-prefix-failure", close) else {
                return;
            };
            let script = Arc::new(FaultScript::one(
                OpenFaultPoint::BeforeReadRepair { index: 0 },
                std::io::Error::from_raw_os_error(libc::EACCES),
            ));
            client.set_fault_injector(script.clone());
            client.test_short_merged_read_once(7);
            let _ = vfsi_nfs::compound::thread_compound_stats();
            let outcome = client
                .readv_path_compound(
                    &[
                        PathReadOp {
                            file: FileRef::Path(path.clone()),
                            offset: 0,
                            count: data.len(),
                            stateid: None,
                        },
                        PathReadOp {
                            file: FileRef::Path(path.clone()),
                            offset: 17,
                            count: 4,
                            stateid: None,
                        },
                    ],
                    close,
                )
                .unwrap();
            let compounds = vfsi_nfs::compound::thread_compound_stats().0;
            assert!(script.is_consumed());
            assert_eq!(outcome.results.len(), 2);
            let error = outcome.results[0].as_ref().unwrap_err();
            assert_eq!(error.state(), vfsi_core::FailureState::Failed);
            assert_eq!(test_native_code(error.cause()), libc::EACCES as u32);
            let Some(vfsi_core::IoProgress::Read(prefix)) = error.progress() else {
                panic!("missing prefix")
            };
            assert_eq!(prefix.offset(), 0);
            assert_eq!(prefix.data().unwrap(), &data[..7]);
            assert_eq!(outcome.results[1].as_ref().unwrap().0, data[17..21]);
            assert_eq!(compounds, 1, "completed sibling must not be replayed");
            cleanup(&mut client, &dir, &path, outcome.opened);
        }
    }
    #[test]
    fn short_write_fills_only_the_missing_wire_suffix() {
        for close in [false, true] {
            let Some((mut client, dir, path, original)) = fixture("write", close) else {
                return;
            };
            let data: Vec<_> = original.iter().map(|b| b ^ 0xff).collect();
            client.test_short_merged_write_once(7);
            let outcome = client
                .writev_path_compound(
                    &[PathWriteOp {
                        file: FileRef::Path(path.clone()),
                        offset: 0,
                        data: &data,
                        create: false,
                        truncate: false,
                        stateid: None,
                    }],
                    close,
                )
                .unwrap();
            assert!(!client.test_merged_short_pending(), "fault must execute");
            // Multiple compounds reuse one path owner. Only the newest
            // stateid for each object remains valid for cleanup.
            let mut seen = std::collections::HashSet::new();
            let closes: Vec<_> = outcome
                .opened
                .iter()
                .rev()
                .filter(|(fh, _)| seen.insert(fh.clone()))
                .map(|(fh, stateid)| CloseOp {
                    fh: fh.clone(),
                    stateid: *stateid,
                })
                .collect();
            client.close_many_path(&closes).unwrap();
            let read = client
                .readv_path_compound(
                    &[PathReadOp {
                        file: FileRef::Path(path.clone()),
                        offset: 0,
                        count: data.len(),
                        stateid: None,
                    }],
                    true,
                )
                .unwrap();
            let actual = read.results[0].as_ref().unwrap().0.clone();
            cleanup(&mut client, &dir, &path, Vec::new());
            assert!(
                actual == data,
                "short WRITE left an interior range unchanged"
            );
            assert_eq!(outcome.results[0].as_ref().unwrap().0, data.len());
        }
    }

    #[test]
    fn retained_handle_repairs_keep_the_renamed_object_pinned() {
        for write in [false, true] {
            for close in [false, true] {
                let Some((mut client, dir, path, original)) =
                    fixture(if write { "pinned-write" } else { "pinned-read" }, close)
                else {
                    return;
                };
                let (fh, stateid) = client
                    .open(&dir, b"file", OPEN4_SHARE_ACCESS_BOTH, OpenCreate::NoCreate)
                    .unwrap();
                client.rename(&dir, "file", &dir, "saved").unwrap();
                let (replacement, replacement_state) = client
                    .open(
                        &dir,
                        b"file",
                        OPEN4_SHARE_ACCESS_BOTH,
                        OpenCreate::Unchecked,
                    )
                    .unwrap();
                client
                    .write(&replacement, &replacement_state, 0, b"NEW")
                    .unwrap();
                let expected = if write {
                    original.iter().map(|b| b ^ 0xff).collect::<Vec<_>>()
                } else {
                    original
                };
                if write {
                    client.test_short_merged_write_once(7);
                    let outcome = client
                        .writev_path_compound(
                            &[PathWriteOp {
                                file: FileRef::Handle(fh.clone()),
                                offset: 0,
                                data: &expected,
                                create: false,
                                truncate: false,
                                stateid: Some(stateid),
                            }],
                            close,
                        )
                        .unwrap();
                    assert_eq!(outcome.results[0].as_ref().unwrap().0, expected.len());
                    assert!(outcome.opened.is_empty());
                } else {
                    client.test_short_merged_read_once(7);
                }
                let outcome = client
                    .readv_path_compound(
                        &[PathReadOp {
                            file: FileRef::Handle(fh.clone()),
                            offset: 0,
                            count: expected.len(),
                            stateid: Some(stateid),
                        }],
                        close,
                    )
                    .unwrap();
                assert!(!client.test_merged_short_pending());
                assert!(outcome.opened.is_empty());
                assert_eq!(
                    client
                        .read(&replacement, &replacement_state, 0, 8)
                        .unwrap()
                        .0,
                    b"NEW"
                );
                client.close(&fh, &stateid).unwrap();
                client.close(&replacement, &replacement_state).unwrap();
                client.remove(&dir, "saved").unwrap();
                cleanup(&mut client, &dir, &path, Vec::new());
                assert_eq!(&outcome.results[0].as_ref().unwrap().0, &expected);
            }
        }
    }
    #[test]
    fn zero_progress_merged_io_is_an_error() {
        for write in [false, true] {
            for close in [false, true] {
                let Some((mut client, dir, path, data)) =
                    fixture(if write { "zero-write" } else { "zero-read" }, close)
                else {
                    return;
                };
                let opened;
                let error = if write {
                    client.test_short_merged_write_once(0);
                    let outcome = client
                        .writev_path_compound(
                            &[PathWriteOp {
                                file: FileRef::Path(path.clone()),
                                offset: 0,
                                data: &data,
                                create: false,
                                truncate: false,
                                stateid: None,
                            }],
                            close,
                        )
                        .unwrap();
                    opened = outcome.opened;
                    let error = outcome.results[0].as_ref().unwrap_err();
                    assert_eq!(error.state(), vfsi_core::FailureState::Failed);
                    let _: &std::io::Error = error.cause();
                    assert!(error.progress().is_none());
                    (test_native_code(error.cause()), 0)
                } else {
                    client.test_short_merged_read_once(0);
                    let outcome = client
                        .readv_path_compound(
                            &[PathReadOp {
                                file: FileRef::Path(path.clone()),
                                offset: 0,
                                count: data.len(),
                                stateid: None,
                            }],
                            close,
                        )
                        .unwrap();
                    opened = outcome.opened;
                    let error = outcome.results[0].as_ref().unwrap_err();
                    assert_eq!(error.state(), vfsi_core::FailureState::Failed);
                    let _: &std::io::Error = error.cause();
                    (test_native_code(error.cause()), 0)
                };
                assert!(!client.test_merged_short_pending());
                cleanup(&mut client, &dir, &path, opened);
                assert_eq!(error.0, nfsv41_sys::nfsstat4_NFS4ERR_IO);
                assert_eq!(error.1, 0);
            }
        }
    }
    #[test]
    fn short_repair_preserves_later_overlapping_write_order() {
        for close in [false, true] {
            let Some((mut client, dir, path, _)) = fixture("overlap", close) else {
                return;
            };
            let first = b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
            let last = b"ZZZZZZZZ";
            client.test_short_merged_write_once(7);
            let outcome = client
                .writev_path_compound(
                    &[
                        PathWriteOp {
                            file: FileRef::Path(path.clone()),
                            offset: 0,
                            data: first,
                            create: false,
                            truncate: false,
                            stateid: None,
                        },
                        PathWriteOp {
                            file: FileRef::Path(path.clone()),
                            offset: 8,
                            data: last,
                            create: false,
                            truncate: false,
                            stateid: None,
                        },
                    ],
                    close,
                )
                .unwrap();
            let mut seen = std::collections::HashSet::new();
            let closes: Vec<_> = outcome
                .opened
                .iter()
                .rev()
                .filter(|(fh, _)| seen.insert(fh.clone()))
                .map(|(fh, stateid)| CloseOp {
                    fh: fh.clone(),
                    stateid: *stateid,
                })
                .collect();
            client.close_many_path(&closes).unwrap();
            let read = client
                .readv_path_compound(
                    &[PathReadOp {
                        file: FileRef::Path(path.clone()),
                        offset: 0,
                        count: 32,
                        stateid: None,
                    }],
                    true,
                )
                .unwrap();
            cleanup(&mut client, &dir, &path, Vec::new());
            let mut expected = first.to_vec();
            expected[8..16].copy_from_slice(last);
            assert_eq!(&read.results[0].as_ref().unwrap().0, &expected);
            assert_eq!(
                outcome
                    .results
                    .iter()
                    .map(|result| result.as_ref().unwrap().0)
                    .collect::<Vec<_>>(),
                [32, 8]
            );
        }
    }

    #[test]
    fn short_repair_does_not_overwrite_a_later_failed_alias_prefix() {
        let Some((mut client, dir, path, _)) = fixture("failed-alias", false) else {
            return;
        };
        client.set_max_compound_bytes(2300);
        let fh = client.lookup(&dir, b"file").unwrap();
        client.link(&dir, &fh, "alias").unwrap();
        let parent = &path[..path.len() - 4];
        let mut alias = parent.to_vec();
        alias.extend_from_slice(b"alias");
        let earlier = b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let later = vec![b'Z'; client.per_op_bytes() * 2];
        client.test_short_merged_write_once(7);
        client.test_fail_merged_write_once(1, 1);
        let mut outcome = client
            .writev_path_compound(
                &[
                    PathWriteOp {
                        file: FileRef::Path(path.clone()),
                        offset: 0,
                        data: earlier,
                        create: false,
                        truncate: false,
                        stateid: None,
                    },
                    PathWriteOp {
                        file: FileRef::Path(alias.clone()),
                        offset: 8,
                        data: &later,
                        create: false,
                        truncate: false,
                        stateid: None,
                    },
                ],
                false,
            )
            .unwrap();
        // Finish the WRITE path owner before a read opens/closes the same owner.
        close_opens(&mut client, std::mem::take(&mut outcome.opened));
        let read = client
            .readv_path_compound(
                &[PathReadOp {
                    file: FileRef::Path(path.clone()),
                    offset: 0,
                    count: 32,
                    stateid: None,
                }],
                true,
            )
            .unwrap();
        client.remove(&dir, "alias").unwrap();
        cleanup(
            &mut client,
            &dir,
            &path,
            std::mem::take(&mut outcome.opened),
        );
        assert_eq!(
            &&read.results[0].as_ref().unwrap().0[8..32],
            &[b'Z'; 24],
            "earlier gap repair overwrote later accepted alias bytes"
        );
        let error = outcome.results[0]
            .as_ref()
            .expect_err("a later attempted alias prevents safe earlier repair");
        assert_eq!(
            test_native_code(error.cause()),
            nfsv41_sys::nfsstat4_NFS4ERR_IO
        );
        let _: &std::io::Error = error.cause();
        assert_eq!(
            error.progress(),
            Some(&vfsi_core::IoProgress::Write { bytes_written: 7 })
        );
    }
    #[test]
    fn independent_merged_ranges_keep_one_compound_without_repairs() {
        let Some((mut client, dir, path, _)) = fixture("batch", true) else {
            return;
        };
        let pieces = [b"first".as_slice(), b"second", b"third"];
        let ops: Vec<_> = pieces
            .iter()
            .enumerate()
            .map(|(index, data)| PathWriteOp {
                file: FileRef::Path(path.clone()),
                offset: index as u64 * 32,
                data,
                create: false,
                truncate: false,
                stateid: None,
            })
            .collect();
        let _ = vfsi_nfs::compound::thread_compound_stats();
        let outcome = client.writev_path_compound(&ops, true).unwrap();
        let writes = vfsi_nfs::compound::thread_compound_stats().0;
        let ops: Vec<_> = pieces
            .iter()
            .enumerate()
            .map(|(index, data)| PathReadOp {
                file: FileRef::Path(path.clone()),
                offset: index as u64 * 32,
                count: data.len(),
                stateid: None,
            })
            .collect();
        let read = client.readv_path_compound(&ops, true).unwrap();
        let reads = vfsi_nfs::compound::thread_compound_stats().0;
        cleanup(&mut client, &dir, &path, outcome.opened);
        assert_eq!(writes, 1);
        assert_eq!(reads, 1);
        assert_eq!(
            outcome
                .results
                .iter()
                .map(|result| result.as_ref().unwrap().0)
                .collect::<Vec<_>>(),
            [5, 6, 5]
        );
        assert_eq!(
            read.results
                .into_iter()
                .map(|result| result.unwrap().0)
                .collect::<Vec<_>>(),
            pieces.map(<[u8]>::to_vec)
        );
    }
}

#[cfg(feature = "test-faults")]
#[test]
fn ordinary_mixed_vectors_keep_one_merged_compound() {
    let Some(server) = server() else { return };
    let mut fs = NfsVecFs::connect_minor(&server, minor()).unwrap();
    let root = format!("/prr-rust11-mixed-batch-{}", std::process::id());
    fs.ensure_dir_impl(Path::new(&root), 0o755).unwrap();
    let first = format!("{root}/first");
    let second = format!("{root}/second");
    let file = fs
        .open_raw_impl(Path::new(&first), libc::O_CREAT | libc::O_RDWR, 0o600)
        .unwrap();
    let requests = [
        vfsi_sync::WriteOp::new(file.clone(), VfOffset::At(0), b"first".to_vec()),
        vfsi_sync::WriteOp::from_os_path(Path::new(&second), VfOffset::At(0), b"second".to_vec())
            .with_creation(),
    ];
    let _ = vfsi_nfs::compound::thread_compound_stats();
    let result = fs
        .vwrite_impl(&vfsi_sync::test_support::borrow_writes(&requests))
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                .map_err(vfsi_core::IndexedError::into_cause)
        })
        .unwrap();
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    let actual = fs.read_raw_impl(&file, 0, 8).unwrap();
    fs.close_impl(&file).unwrap();
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&root)];
        vfsi_core::internal::collect_vec_result(
            fs.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
    assert_eq!(compounds, 1);
    assert_eq!(actual, b"first");
    assert_eq!(
        result.iter().map(|r| r.bytes_written).collect::<Vec<_>>(),
        [5, 6]
    );
}

#[cfg(feature = "test-faults")]
#[test]
fn mixed_append_queries_size_only_once_per_independent_descriptor() {
    let Some(server) = server() else { return };
    let mut counts = Vec::new();
    for append in [false, true] {
        let mut fs = NfsVecFs::connect_minor(&server, minor()).unwrap();
        fs.set_merged_mode("off");
        let root = format!("/prr-rust11-append-count-{}-{append}", std::process::id());
        fs.ensure_dir_impl(Path::new(&root), 0o755).unwrap();
        let first = format!("{root}/first");
        let second = format!("{root}/second");
        let file = fs
            .open_raw_impl(
                Path::new(&first),
                libc::O_CREAT | libc::O_RDWR | if append { libc::O_APPEND } else { 0 },
                0o600,
            )
            .unwrap();
        let requests = [
            vfsi_sync::WriteOp::new(file.clone(), VfOffset::At(0), b"x".to_vec()),
            vfsi_sync::WriteOp::from_os_path(Path::new(&second), VfOffset::At(0), b"y".to_vec())
                .with_creation(),
        ];
        let _ = vfsi_nfs::compound::thread_compound_stats();
        fs.vwrite_impl(&vfsi_sync::test_support::borrow_writes(&requests))
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        counts.push(vfsi_nfs::compound::thread_compound_stats().0);
        fs.close_impl(&file).unwrap();
        {
            let remove_roots: &[&std::path::Path] = &[Path::new(&root)];
            vfsi_core::internal::collect_vec_result(
                fs.remove_paths_impl(remove_roots, true),
                remove_roots.len(),
            )
            .map(|_| ())
        }
        .unwrap();
    }
    assert_eq!(
        counts[1],
        counts[0] + 1,
        "append must add exactly one GETATTR, counts={counts:?}"
    );
}

#[test]
fn named_overwrites_truncate_after_earlier_aliased_writes() {
    let Some(server) = server() else { return };
    for mode in ["off", "openwrite", "full"] {
        for hardlink in [false, true] {
            let mut fs = NfsVecFs::connect_minor(&server, minor()).unwrap();
            fs.set_merged_mode(mode);
            let root = format!(
                "/prr-named-overwrites-{}-{mode}-{hardlink}",
                std::process::id()
            );
            fs.ensure_dir_impl(Path::new(&root), 0o755).unwrap();
            let first = format!("{root}/first");
            let alias = format!("{root}/alias");
            let missing = format!("{root}/missing/file");
            let file = fs
                .open_raw_impl(Path::new(&first), libc::O_CREAT | libc::O_RDWR, 0o600)
                .unwrap();
            fs.close_impl(&file).unwrap();
            let last = if hardlink {
                let results = fs
                    .vhardlink_impl(&[Path::new(&first)], &[Path::new(&alias)])
                    .unwrap();
                assert!(results.into_iter().next().unwrap().is_ok());
                &alias
            } else {
                &first
            };
            let requests = [
                vfsi_sync::WriteOp::from_os_path(
                    Path::new(&first),
                    VfOffset::At(0),
                    b"old long payload".to_vec(),
                )
                .with_creation()
                .with_truncate(),
                vfsi_sync::WriteOp::from_os_path(
                    Path::new(&missing),
                    VfOffset::At(0),
                    b"invalid parent".to_vec(),
                )
                .with_creation()
                .with_truncate(),
                vfsi_sync::WriteOp::from_os_path(Path::new(last), VfOffset::At(0), b"Z".to_vec())
                    .with_creation()
                    .with_truncate(),
            ];
            let results = fs
                .vwrite_impl(&vfsi_sync::test_support::borrow_writes(&requests))
                .unwrap();
            let actual = fs
                .read_raw_impl(&FileOperand::from_os_path(Path::new(&first)), 0, 32)
                .unwrap();
            let roots = [Path::new(&root)];
            vfsi_core::internal::collect_vec_result(fs.remove_paths_impl(&roots, true), 1).unwrap();

            assert_eq!(results.len(), requests.len());
            assert_eq!(results[0].as_ref().unwrap().bytes_written, 16);
            assert_eq!(
                results[1].as_ref().unwrap_err().cause().kind(),
                std::io::ErrorKind::NotFound
            );
            assert_eq!(results[2].as_ref().unwrap().bytes_written, 1);
            assert_eq!(actual, b"Z", "mode={mode}, hardlink={hardlink}");
        }
    }
}

#[test]
fn phased_named_truncate_follows_earlier_aliased_positional_descriptor_write() {
    let Some(server) = server() else { return };
    for hardlink in [false, true] {
        let mut fs = NfsVecFs::connect_minor(&server, minor()).unwrap();
        fs.set_merged_mode("off");
        let root = format!(
            "/prr-phased-mixed-overwrites-{}-{hardlink}",
            std::process::id()
        );
        fs.ensure_dir_impl(Path::new(&root), 0o755).unwrap();
        let first = format!("{root}/first");
        let alias = format!("{root}/alias");
        let file = fs
            .open_raw_impl(Path::new(&first), libc::O_CREAT | libc::O_RDWR, 0o600)
            .unwrap();
        let last = if hardlink {
            let results = fs
                .vhardlink_impl(&[Path::new(&first)], &[Path::new(&alias)])
                .unwrap();
            assert!(results.into_iter().next().unwrap().is_ok());
            &alias
        } else {
            &first
        };
        let requests = [
            vfsi_sync::WriteOp::new(file.clone(), VfOffset::At(0), b"long payload".to_vec()),
            vfsi_sync::WriteOp::from_os_path(Path::new(last), VfOffset::At(0), b"Z".to_vec())
                .with_truncate(),
        ];
        let outcomes = fs
            .vwrite_impl(&vfsi_sync::test_support::borrow_writes(&requests))
            .unwrap();
        let actual = fs.read_raw_impl(&file, 0, 32).unwrap();
        fs.close_impl(&file).unwrap();
        let roots = [Path::new(&root)];
        vfsi_core::internal::collect_vec_result(fs.remove_paths_impl(&roots, true), 1).unwrap();

        assert_eq!(outcomes.len(), requests.len());
        assert_eq!(outcomes[0].as_ref().unwrap().bytes_written, 12);
        assert_eq!(outcomes[1].as_ref().unwrap().bytes_written, 1);
        assert_eq!(actual, b"Z", "hardlink={hardlink}");
    }
}

#[test]
fn mixed_append_respects_later_path_truncation_boundaries() {
    let Some(server) = server() else { return };
    for mode in ["full", "openwrite", "off"] {
        for alias in [false, true] {
            for reverse in [false, true] {
                let mut fs = NfsVecFs::connect_minor(&server, minor()).unwrap();
                fs.set_merged_mode(mode);
                let root = format!(
                    "/prr-rust11-trunc-{}-{mode}-{alias}-{reverse}",
                    std::process::id()
                );
                fs.ensure_dir_impl(Path::new(&root), 0o755).unwrap();
                let first = format!("{root}/first");
                let link = format!("{root}/alias");
                let file = fs
                    .open_raw_impl(
                        Path::new(&first),
                        libc::O_CREAT | libc::O_RDWR | libc::O_APPEND,
                        0o600,
                    )
                    .unwrap();
                fs.write_raw_impl(&file, 0, b"original").unwrap();
                if alias {
                    fs.vhardlink_impl(&[Path::new(&first)], &[Path::new(&link)])
                        .and_then(|outcomes| {
                            let count = outcomes.len();
                            vfsi_core::internal::collect_vec_result(Ok(outcomes), count)
                                .map(|_| ())
                                .map_err(vfsi_core::IndexedError::into_cause)
                        })
                        .unwrap();
                }
                let mut requests = [
                    vfsi_sync::WriteOp::new(file.clone(), VfOffset::At(0), b"long-append".to_vec()),
                    vfsi_sync::WriteOp::from_os_path(
                        Path::new(if alias { &link } else { &first }),
                        VfOffset::At(0),
                        b"Z".to_vec(),
                    )
                    .with_truncate(),
                ];
                if reverse {
                    requests.reverse();
                }
                fs.vwrite_impl(&vfsi_sync::test_support::borrow_writes(&requests))
                    .and_then(|outcomes| {
                        let count = outcomes.len();
                        vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                            .map_err(vfsi_core::IndexedError::into_cause)
                    })
                    .unwrap();
                let actual = fs.read_raw_impl(&file, 0, 32).unwrap();
                fs.close_impl(&file).unwrap();
                {
                    let remove_roots: &[&std::path::Path] = &[Path::new(&root)];
                    vfsi_core::internal::collect_vec_result(
                        fs.remove_paths_impl(remove_roots, true),
                        remove_roots.len(),
                    )
                    .map(|_| ())
                }
                .unwrap();
                assert_eq!(
                    actual,
                    if reverse {
                        b"Zlong-append".as_slice()
                    } else {
                        b"Z"
                    },
                    "mode={mode}, alias={alias}, reverse={reverse}"
                );
            }
        }
    }
}

#[test]
fn copy_range_overflow_does_not_create_missing_destinations() {
    use vfsi_sync::{CopyOptions, ExtentPair};

    let Some(server) = server() else { return };
    let mut fs = NfsVecFs::connect_minor(&server, minor()).unwrap();
    let root = std::path::PathBuf::from(format!("/prr-copy-overflow-{}", std::process::id()));
    fs.ensure_dir_impl(&root, 0o755).unwrap();
    let src = root.join("source");
    let fd = fs
        .open_raw_impl(&src, libc::O_CREAT | libc::O_WRONLY, 0o600)
        .unwrap();
    assert_eq!(fs.write_raw_impl(&fd, 0, b"ab").unwrap(), 2);
    fs.close_impl(&fd).unwrap();

    for path_copy in [false, true] {
        let invalid = root.join(format!("invalid-{path_copy}"));
        let valid = root.join(format!("valid-{path_copy}"));
        let pairs = [
            ExtentPair::from_os_paths(&src, 0, &invalid, u64::MAX, Some(1)),
            ExtentPair::from_os_paths(&src, 0, &valid, 1, Some(u64::MAX)),
        ];
        let results = if path_copy {
            fs.vcopy_impl(&pairs, CopyOptions::new())
        } else {
            fs.vcopy_data_impl(&pairs)
        }
        .unwrap();
        assert_eq!(results.len(), pairs.len());
        let error = results[0].as_ref().unwrap_err();
        assert_eq!(
            vfsi_core::native_status(error.cause()),
            Some(vfsi_core::StatusCode::Errno(libc::EOVERFLOW as u32))
        );
        assert!(!fs.exists_impl(&invalid).unwrap());
        assert!(results[1].is_ok(), "{:?}", results[1]);
        assert_eq!(
            fs.read_raw_impl(&FileOperand::from_os_path(&valid), 0, 3)
                .unwrap(),
            b"\0ab"
        );
    }

    let results = fs.remove_paths_impl(&[root.as_path()], true);
    vfsi_core::internal::collect_vec_result(results, 1).unwrap();
}
