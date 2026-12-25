#![cfg(windows)]
mod support;
use std::path::Path;
use vfsi_sync::{FailureState, test_support::*};
use vfsi_windows::{backend, rooted_client};

#[test]
fn each_with_standalone_reads_keep_mixed_results() {
    let dir = support::TempDir::new().unwrap();
    let paths = [dir.0.join("missing"), dir.0.join("data")];
    std::fs::write(&paths[1], b"ok").unwrap();
    let opts = vfsi_sync::ReadOptions::default();
    let results = vfsi_windows::vread_each_with(&paths, opts).unwrap();
    #[allow(deprecated)]
    let legacy = vfsi_windows::vread_with_each(&paths, opts).unwrap();
    for outcomes in [results, legacy] {
        assert!(outcomes[0].is_err());
        assert_eq!(outcomes[1].as_ref().unwrap(), b"ok");
    }
}

#[test]
fn exclusive_create_rejects_existing_and_dangling_links() {
    use std::os::windows::fs::symlink_file;
    use vfsi_sync::{ScalarExt, VfsiExt};
    let temp = support::TempDir::new().unwrap();
    let client = rooted_client(&temp.0).unwrap();
    std::fs::write(temp.0.join("target"), b"keep").unwrap();
    symlink_file("target", temp.0.join("link")).unwrap();
    symlink_file("absent", temp.0.join("dangling")).unwrap();
    for name in ["link", "dangling"] {
        assert!(client.create(name).is_err());
        assert!(client.vcreate(&[name]).is_err());
        assert!(temp.0.join(name).is_symlink());
    }
    assert_eq!(std::fs::read(temp.0.join("target")).unwrap(), b"keep");
    assert!(!temp.0.join("absent").exists());
}

#[test]
fn exclusive_create_windows() {
    let temp = support::TempDir::new().unwrap();
    let client = rooted_client(&temp.0).unwrap();
    exclusive_create_shortcuts(&client);
}

#[test]
fn run_suite_windows() {
    let temp = support::TempDir::new().unwrap();
    let mut b = backend(&temp.0).unwrap();
    run_suite(&mut b, "/suite");
}
#[test]
fn read_vector_outcomes_windows() {
    let temp = support::TempDir::new().unwrap();
    let mut b = backend(&temp.0).unwrap();
    read_vector_outcomes(&mut b, Path::new("/reads"));
}
#[test]
fn write_vector_outcomes_windows() {
    let temp = support::TempDir::new().unwrap();
    let mut b = backend(&temp.0).unwrap();
    write_vector_outcomes(&mut b, Path::new("/writes"), FailureState::Failed);
}
#[test]
fn raw_file_path_intent_windows() {
    let temp = support::TempDir::new().unwrap();
    let mut b = backend(&temp.0).unwrap();
    raw_file_path_intent(&mut b, Path::new("/"));
}
#[test]
fn public_read_outcomes_windows() {
    let temp = support::TempDir::new().unwrap();
    let client = rooted_client(&temp.0).unwrap();
    let other = rooted_client(&temp.0).unwrap();
    public_read_outcomes(&client, &other, "/");
}
#[test]
fn public_sync_outcomes_windows() {
    let temp = support::TempDir::new().unwrap();
    let client = rooted_client(&temp.0).unwrap();
    let other = rooted_client(&temp.0).unwrap();
    public_sync_outcomes(&client, &other, "/");
}
#[test]
fn public_close_outcomes_windows() {
    let temp = support::TempDir::new().unwrap();
    let client = rooted_client(&temp.0).unwrap();
    let other = rooted_client(&temp.0).unwrap();
    public_close_outcomes(&client, &other, "/");
}
#[test]
fn public_write_outcomes_windows() {
    let temp = support::TempDir::new().unwrap();
    let client = rooted_client(&temp.0).unwrap();
    let other = rooted_client(&temp.0).unwrap();
    public_write_outcomes(&client, &other, "/", FailureState::Failed);
}
#[test]
fn pruning_windows() {
    let temp = support::TempDir::new().unwrap();
    let client = rooted_client(&temp.0).unwrap();
    let fixture = rooted_client(&temp.0).unwrap();
    run_pruning_suite(&client, &fixture, "/prune", true);
}

#[cfg(feature = "test-faults")]
#[test]
fn registration_failure_releases_only_its_handle() {
    use std::sync::Arc;
    use vfsi_core::internal::faults::{FaultScript, OpenFaultPoint};
    use vfsi_sync::backend::{HandleBackend, VectorBackend};
    let temp = support::TempDir::new().unwrap();
    let mut b = backend(&temp.0).unwrap();
    let faults = Arc::new(FaultScript::one(
        OpenFaultPoint::AfterRegister { index: 1 },
        std::io::ErrorKind::Other.into(),
    ));
    b.set_fault_injector(faults.clone());
    let mut results = b
        .vopen_raw_impl(
            &[Path::new("a"), Path::new("b")],
            &[libc::O_CREAT | libc::O_RDWR; 2],
            &[0o666; 2],
        )
        .unwrap();
    assert!(faults.is_consumed());
    assert!(results.pop().unwrap().is_err());
    assert_eq!(b.test_open_handle_count(), 1);
    b.close_impl(&results.pop().unwrap().unwrap()).unwrap();
    assert_eq!(b.test_open_handle_count(), 0);
}

#[test]
fn process_vectors_and_raw_path_intent() {
    let temp = support::TempDir::new().unwrap();
    let mut b = vfsi_windows::WindowsBackend::process(vfsi_windows::WindowsIo);
    read_vector_outcomes(&mut b, &temp.0.join("reads"));
    write_vector_outcomes(&mut b, &temp.0.join("writes"), FailureState::Failed);
    raw_file_path_intent(&mut b, &temp.0);
}

#[test]
fn append_after_truncate_uses_end_even_with_explicit_offset() {
    use vfsi_sync::{
        VfOffset, WriteOp,
        backend::{HandleBackend, VectorBackend},
    };
    let tmp = support::TempDir::new().unwrap();
    let mut rooted = backend(&tmp.0).unwrap();
    let mut process = vfsi_windows::WindowsBackend::process(vfsi_windows::WindowsIo);
    process.chdir(&tmp.0).unwrap();
    for b in [&mut process, &mut rooted] {
        std::fs::write(tmp.0.join("file"), b"stale").unwrap();
        let f = b
            .open_raw_impl(
                Path::new("file"),
                libc::O_WRONLY | libc::O_APPEND | libc::O_TRUNC,
                0,
            )
            .unwrap();
        let writes = [
            WriteOp::new(&f, VfOffset::At(4), b"a".as_slice()),
            WriteOp::new(&f, VfOffset::At(0), b"b".as_slice()),
            WriteOp::new(&f, VfOffset::At(u64::MAX), b"c".as_slice()),
        ];
        let results = b.vwrite_impl(&writes).unwrap();
        assert_eq!(results[0].as_ref().unwrap().offset, 0);
        assert_eq!(results[1].as_ref().unwrap().offset, 1);
        assert_eq!(results[2].as_ref().unwrap().offset, 2);
        b.close_impl(&f).unwrap();
        assert_eq!(std::fs::read(tmp.0.join("file")).unwrap(), b"abc");
    }
}

#[test]
fn concurrent_append_offsets_identify_each_record() {
    use vfsi_sync::{
        VfOffset, WriteOp,
        backend::{HandleBackend, VectorBackend},
    };
    let tmp = support::TempDir::new().unwrap();
    std::fs::write(tmp.0.join("log"), b"").unwrap();
    let barrier = std::sync::Barrier::new(4);
    let records = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4u32)
            .map(|worker| {
                let barrier = &barrier;
                let root = &tmp.0;
                scope.spawn(move || {
                    let mut b = backend(root).unwrap();
                    let f = b
                        .open_raw_impl(Path::new("log"), libc::O_WRONLY | libc::O_APPEND, 0)
                        .unwrap();
                    barrier.wait();
                    (0..128)
                        .map(|i| {
                            let bytes = (worker * 128 + i).to_le_bytes();
                            let w = WriteOp::new(&f, VfOffset::Cur, bytes.as_slice());
                            let out = b.vwrite_impl(&[w]).unwrap().pop().unwrap().unwrap();
                            (out.offset as usize, bytes)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect::<Vec<_>>()
    });
    let data = std::fs::read(tmp.0.join("log")).unwrap();
    assert_eq!(data.len(), records.len() * 4);
    for (offset, bytes) in records {
        assert_eq!(&data[offset..offset + 4], &bytes)
    }
}

#[test]
fn build_tree_mode_replace_preflight_protects_existing_data() {
    use std::fs;
    use vfsi_sync::{TreeBuildMode, TreeEntry, TreeOptions, VfsiExt};
    let tmp = support::TempDir::new().unwrap();
    let client = rooted_client(&tmp.0).unwrap();
    let opts = TreeOptions::new().with_mode(TreeBuildMode::Replace);
    let dir = tmp.0.join("out");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("keep"), b"original").unwrap();
    for bad in [
        TreeEntry::dir("../escape"),
        TreeEntry::file("x", b"duplicate"),
        TreeEntry::dir("x/sub"),
    ] {
        let entries = [TreeEntry::file("x", b"new"), bad];
        let err = client
            .build_tree_each_with("out", entries, opts)
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(!dir.join("x").exists());
    }
    std::os::windows::fs::symlink_dir("out", tmp.0.join("alias")).unwrap();
    for root in ["alias", "alias/", "alias/.", "/", "."] {
        assert!(client.build_tree_with(root, [], opts).is_err(), "{root}");
        assert!(
            client
                .tree_builder(root)
                .with_options(opts)
                .build()
                .is_err(),
            "{root}"
        );
    }
    assert_eq!(fs::read(dir.join("keep")).unwrap(), b"original");
}

#[test]
fn build_tree_modes_windows() {
    use std::fs;
    use vfsi_sync::{TreeBuildMode::*, TreeEntry, TreeOptions, VfsiExt};
    let tmp = support::TempDir::new().unwrap();
    let fs = rooted_client(&tmp.0).unwrap();
    let opts = |mode| TreeOptions::new().with_mode(mode);
    for streaming in [false, true] {
        let root = if streaming {
            "nested/stream"
        } else {
            "nested/batch"
        };
        let dir = tmp.0.join(root);
        let run = |mode, path: &str, data: &[u8]| -> std::io::Result<()> {
            if streaming {
                fs.tree_builder(root)
                    .with_mode(mode)
                    .add_stream(path, data)
                    .build()
                    .map_err(vfsi_sync::IndexedError::into_cause)
            } else {
                fs.build_tree_with(root, [TreeEntry::file(path, data)], opts(mode))
                    .map_err(vfsi_sync::IndexedError::into_cause)
            }
        };
        run(Atomic, "d/a", b"original").unwrap();
        assert!(run(Atomic, "b", b"x").is_err());
        assert!(run(MergeStrict, "d/a", b"x").is_err());
        assert_eq!(fs::read(dir.join("d/a")).unwrap(), b"original");
        run(MergeStrict, "keep", b"k").unwrap();
        fs::hard_link(dir.join("d/a"), dir.join("prior")).unwrap();
        run(MergeReplace, "d/a", b"x").unwrap();
        assert_eq!(fs::read(dir.join("prior")).unwrap(), b"original");
        assert_eq!(fs::read(dir.join("d/a")).unwrap(), b"x");
        assert!(run(MergeReplace, "d", b"x").is_err());
        std::os::windows::fs::symlink_file("keep", dir.join("alias")).unwrap();
        assert!(run(MergeReplace, "alias", b"x").is_err());
        assert_eq!(fs::read(dir.join("keep")).unwrap(), b"k");
        run(Replace, "new", b"new").unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        assert_eq!(fs::read(dir.join("new")).unwrap(), b"new");
        fs.build_tree_with(root, [], opts(Replace)).unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    }
}

#[test]
fn build_tree_and_stream_windows() {
    use std::fs;
    use vfsi_sync::{FailureState, TreeEntry, TreeOptions, VfsiExt};
    let temp = support::TempDir::new().unwrap();
    let client = rooted_client(&temp.0).unwrap();
    client
        .build_tree(
            "out",
            [
                TreeEntry::file("docs/a", b"original"),
                TreeEntry::dir("empty"),
                TreeEntry::file("zero", b""),
            ],
        )
        .unwrap();
    let out = temp.0.join("out");
    assert!(out.join("empty").is_dir());
    assert_eq!(fs::metadata(out.join("zero")).unwrap().len(), 0);
    let results = client
        .build_tree_each(
            "out",
            [
                TreeEntry::file("docs/a", b"bad"),
                TreeEntry::file("zero/b", b"bad"),
                TreeEntry::file("docs/b", b"ok"),
            ],
        )
        .unwrap();
    assert!(results[0].is_err());
    assert_eq!(
        results[1].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    assert!(results[2].is_ok(), "{results:?}");
    assert_eq!(fs::read(out.join("docs/a")).unwrap(), b"original");
    assert_eq!(fs::read(out.join("docs/b")).unwrap(), b"ok");
    let plan = client
        .tree_builder("out")
        .with_options(TreeOptions::new().with_max_bytes(6))
        .add_directory("empty")
        .add_writer("new/data", |file| {
            file.write_all(b"ab")?;
            file.write_all(b"cd")
        })
        .add_stream("new/next", &b"ef"[..])
        .add_file("over", b"g");
    assert!(plan.build().is_err());
    assert_eq!(fs::read(out.join("new/data")).unwrap(), b"abcd");
    assert!(!out.join("over").exists());
}

#[test]
fn build_tree_does_not_follow_directory_links() {
    use vfsi_sync::{TreeEntry, VfsiExt};
    let temp = support::TempDir::new().unwrap();
    let client = rooted_client(&temp.0).unwrap();
    let out = temp.0.join("out");
    std::fs::create_dir_all(out.join("real")).unwrap();
    std::os::windows::fs::symlink_dir("real", out.join("alias")).unwrap();
    assert!(
        client
            .build_tree("out", [TreeEntry::file("alias/x", b"x")])
            .is_err()
    );
    assert!(
        client
            .tree_builder("out")
            .add_stream("alias/y", &b"y"[..])
            .build()
            .is_err()
    );
    assert_eq!(std::fs::read_dir(out.join("real")).unwrap().count(), 0);
}

#[test]
fn build_tree_unified_windows() {
    let temp = support::TempDir::new().unwrap();
    let client = rooted_client(&temp.0).unwrap();
    public_tree_sources(&client);
}

#[test]
fn build_tree_atomic_windows() {
    let tmp = support::TempDir::new().unwrap();
    public_atomic_trees(&rooted_client(&tmp.0).unwrap());
}

#[test]
fn build_tree_retry_windows() {
    use vfsi_sync::{TreeBuildMode, TreeEntry, TreeOptions, VfsiExt};
    let tmp = support::TempDir::new().unwrap();
    let client = rooted_client(&tmp.0).unwrap();
    public_tree_retries(&client);
    let alias = || [TreeEntry::file("a", b"1"), TreeEntry::file("A", b"2")];
    assert!(
        client
            .build_tree_with(
                "out",
                alias(),
                TreeOptions::new().with_mode(TreeBuildMode::Replace)
            )
            .is_err()
    );
    assert!(
        client
            .build_tree_with(
                "out",
                [
                    TreeEntry::file("parent", b"a"),
                    TreeEntry::file("PARENT/child", b"b")
                ],
                TreeOptions::new().with_mode(TreeBuildMode::Replace)
            )
            .is_err()
    );
    assert_eq!(std::fs::read(tmp.0.join("out/taken")).unwrap(), b"winner");
    let results = client
        .build_tree_each_with(
            "alias",
            alias(),
            TreeOptions::new().with_mode(TreeBuildMode::MergeReplace),
        )
        .unwrap();
    assert!(results[0].is_ok() && results[1].is_err());
    assert_eq!(std::fs::read(tmp.0.join("alias/a")).unwrap(), b"1");
}

#[test]
fn malformed_write_completions_are_unknown_after_dispatch() {
    use vfsi_sync::{
        WriteOp,
        backend::{HandleBackend, VectorBackend},
    };
    struct Broken(Vec<usize>);
    impl vfsi_windows::DescriptorIo for Broken {
        fn batch_depth(&self) -> Option<usize> {
            Some(2)
        }
        fn read(&mut self, _: Vec<vfsi_windows::Read>) -> Vec<std::io::Result<Vec<u8>>> {
            unreachable!()
        }
        fn write(&mut self, ops: &[vfsi_windows::Write<'_>]) -> Vec<vfsi_sync::OpResult<usize>> {
            assert_eq!(ops.len(), 2);
            self.0.iter().copied().map(Ok).collect()
        }
    }
    let root = support::TempDir::new().unwrap();
    let path = root.0.join("data");
    std::fs::write(&path, b"ab").unwrap();
    for counts in [vec![1], vec![1, 1, 1], vec![2, 1]] {
        let oversized = counts.len() == 2;
        let mut b = vfsi_windows::WindowsBackend::process(Broken(counts));
        let file = b.open_raw_impl(&path, libc::O_RDWR, 0).unwrap();
        let rows = b
            .vwrite_impl(&[
                WriteOp::at(&file, 0, b"x".as_slice()),
                WriteOp::at(&file, 1, b"y".as_slice()),
            ])
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].as_ref().unwrap_err().state(), FailureState::Unknown);
        if oversized {
            assert_eq!(rows[1].as_ref().unwrap().bytes_written, 1);
        } else {
            assert_eq!(rows[1].as_ref().unwrap_err().state(), FailureState::Unknown);
        }
        b.close_impl(&file).unwrap();
    }
}

#[test]
fn malformed_read_batches_do_not_relabel_sibling_bytes() {
    use vfsi_sync::{
        ReadOp,
        backend::{HandleBackend, VectorBackend},
    };
    struct Broken(usize);
    impl vfsi_windows::DescriptorIo for Broken {
        fn read(&mut self, ops: Vec<vfsi_windows::Read>) -> Vec<std::io::Result<Vec<u8>>> {
            assert_eq!(ops.len(), 2);
            (0..self.0).map(|_| Ok(vec![42])).collect()
        }
        fn read_into(
            &mut self,
            ops: &mut [vfsi_windows::ReadInto<'_>],
        ) -> Vec<vfsi_sync::OpResult<usize>> {
            assert_eq!(ops.len(), 2);
            (0..self.0).map(|_| Ok(1)).collect()
        }
    }
    let root = support::TempDir::new().unwrap();
    let path = root.0.join("reads");
    std::fs::write(&path, b"ab").unwrap();
    for count in [1, 3] {
        let mut b = vfsi_windows::WindowsBackend::process(Broken(count));
        let file = b.open_raw_impl(&path, libc::O_RDONLY, 0).unwrap();
        let ops = [
            ReadOp::at(file.clone(), 0, 1),
            ReadOp::at(file.clone(), 1, 1),
        ];
        let owned = b.vread_impl(&ops).unwrap();
        let buffered = b
            .vread_into_impl(&ops, &mut [&mut [0u8], &mut [0u8]])
            .unwrap();
        for i in 0..2 {
            assert_eq!(
                owned[i].as_ref().unwrap_err().state(),
                FailureState::Unknown
            );
            assert_eq!(
                buffered[i].as_ref().unwrap_err().state(),
                FailureState::Unknown
            );
        }
        b.close_impl(&file).unwrap();
    }
}

#[test]
fn cursor_reads_advance_only_by_validated_failure_progress() {
    use vfsi_core::{IoProgress, OpError, api::ReadOutput};
    use vfsi_sync::{
        ReadOp, VfOffset,
        backend::{HandleBackend, VectorBackend},
    };
    struct Partial(bool);
    impl Partial {
        fn failure(&self, buffered: bool) -> OpError {
            let offset = u64::from(self.0);
            let prefix = if buffered {
                ReadOutput::buffered(offset, 2, false)
            } else {
                ReadOutput::owned(offset, b"ab".to_vec(), false)
            };
            OpError::failed(
                std::io::ErrorKind::Other.into(),
                Some(IoProgress::Read(prefix)),
            )
        }
    }
    impl vfsi_windows::DescriptorIo for Partial {
        fn read(&mut self, _: Vec<vfsi_windows::Read>) -> Vec<std::io::Result<Vec<u8>>> {
            unreachable!()
        }
        fn read_outcomes(
            &mut self,
            _: Vec<vfsi_windows::Read>,
        ) -> Vec<vfsi_sync::OpResult<Vec<u8>>> {
            vec![Err(self.failure(false))]
        }
        fn read_into(
            &mut self,
            ops: &mut [vfsi_windows::ReadInto<'_>],
        ) -> Vec<vfsi_sync::OpResult<usize>> {
            ops[0].data[..2].copy_from_slice(b"ab");
            vec![Err(self.failure(true))]
        }
    }
    let root = support::TempDir::new().unwrap();
    let path = root.0.join("partial");
    std::fs::write(&path, b"abcd").unwrap();
    for buffered in [true, false] {
        for invalid in [true, false] {
            let mut b = vfsi_windows::WindowsBackend::process(Partial(invalid));
            let file = b.open_raw_impl(&path, libc::O_RDONLY, 0).unwrap();
            let ops = [ReadOp::new(file.clone(), VfOffset::Cur, 4)];
            let error = if buffered {
                b.vread_into_impl(&ops, &mut [&mut [0u8; 4]])
                    .unwrap()
                    .pop()
                    .unwrap()
                    .unwrap_err()
            } else {
                b.vread_impl(&ops).unwrap().pop().unwrap().unwrap_err()
            };
            assert_eq!(
                error.state(),
                if invalid {
                    FailureState::Unknown
                } else {
                    FailureState::Failed
                }
            );
            assert_eq!(
                b.seek_impl(&file, std::io::SeekFrom::Current(0)).unwrap(),
                if invalid { 0 } else { 2 }
            );
            b.close_impl(&file).unwrap();
        }
    }
}

#[test]
fn malformed_sync_outcomes_preserve_local_rejections() {
    use vfsi_core::{IoProgress, OpError, api::SyncMode};
    use vfsi_sync::{FileOperand, backend::HandleBackend};
    struct Broken(usize);
    impl vfsi_windows::DescriptorIo for Broken {
        fn read(&mut self, _: Vec<vfsi_windows::Read>) -> Vec<std::io::Result<Vec<u8>>> {
            unreachable!()
        }
        fn sync(
            &mut self,
            files: &[std::sync::Arc<std::fs::File>],
            _: SyncMode,
        ) -> Vec<vfsi_sync::OpResult<()>> {
            assert_eq!(files.len(), 1);
            if self.0 == 1 {
                return vec![Err(OpError::failed(
                    std::io::ErrorKind::Other.into(),
                    Some(IoProgress::Write { bytes_written: 1 }),
                ))];
            }
            (0..self.0).map(|_| Ok(())).collect()
        }
    }
    let root = support::TempDir::new().unwrap();
    let path = root.0.join("sync");
    std::fs::write(&path, b"x").unwrap();
    for count in 0..=2 {
        let mut b = vfsi_windows::WindowsBackend::process(Broken(count));
        let file = b.open_raw_impl(&path, libc::O_RDWR, 0).unwrap();
        let rows = b
            .vfsync_impl(&[FileOperand::from_fd(-1), file.clone()], SyncMode::All)
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].as_ref().unwrap_err().state(),
            FailureState::NotAttempted
        );
        let error = rows[1].as_ref().unwrap_err();
        assert_eq!(error.state(), FailureState::Unknown);
        assert!(error.progress().is_none());
        b.close_impl(&file).unwrap();
    }
}
