#![cfg(all(feature = "cache", target_os = "linux"))]
use vfsi_cache::{Cache, Consistency};
use vfsi_nfs::{NfsVecFs, api::*, telemetry::Telemetry};

#[test]
#[ignore = "needs a private vnfs-test-server export and its local path"]
fn persistent_reopen() {
    let server = std::env::var("VFSI_NFS_SERVER").unwrap();
    let dir = std::path::PathBuf::from(std::env::var_os("VFSI_CACHE_EXPORT").unwrap());
    for minor in [1, 2] {
        let temp = tempfile::tempdir().unwrap();
        let file = tempfile::NamedTempFile::new_in(&dir).unwrap();
        let name = file.path().file_name().unwrap().to_str().unwrap();
        let link = format!("{name}.link");
        std::fs::write(file.path(), [1; 4096]).unwrap();
        std::fs::hard_link(file.path(), dir.join(&link)).unwrap();
        let metrics = Telemetry::default();
        let mut raw = NfsVecFs::connect_minor(&server, minor).unwrap();
        raw.set_telemetry(Some(metrics.clone()));
        let fs = raw
            .cached(
                Cache::builder()
                    .consistency(Consistency::CloseToOpen)
                    .directory(temp.path().join("cache"))
                    .allow_tmpfs_for_tests()
                    .max_disk_bytes(1 << 20),
            )
            .unwrap();
        for (round, expected) in [1, 1, 2].into_iter().enumerate() {
            if round == 2 {
                std::fs::write(file.path(), [2; 4096]).unwrap();
            }
            let before = metrics.snapshot();
            let mut rows = fs.vopen_each(&[name, "absent-cache-file", &link]).unwrap();
            assert!(rows.remove(1).is_err());
            let files = rows.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
            let opened = metrics.snapshot();
            let reads = fs
                .vread_ops(
                    files.iter().map(|f| ReadOp::range(f, 0, 4096)),
                    Default::default(),
                )
                .unwrap();
            for read in reads {
                assert_eq!(read.data().unwrap(), [expected; 4096]);
            }
            let calls = metrics.snapshot().calls - opened.calls;
            eprintln!(
                "minor={minor} round={round} open={} read={calls} {:?}",
                opened.calls - before.calls,
                fs.stats()
            );
            assert_eq!(calls, u64::from(round != 1));
            fs.vclose(files).unwrap();
        }
        assert_eq!(fs.stats().validation_batches, 3);
        // Both names are warm. Neither may authorize a new open on its own.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o000)).unwrap();
        let denied = fs.vopen_each(&[name, &link]).unwrap();
        assert!(denied.iter().all(Result::is_err));
        assert_eq!(fs.stats().validation_batches, 3);
        std::fs::remove_file(dir.join(link)).unwrap();
    }
}

#[test]
#[ignore = "needs a private vnfs-test-server export and its local path"]
fn raw_session_write_and_recovery() {
    use vfsi_nfs::nfs::cache::Session;
    use vfsi_sync::backend::{HandleBackend, VectorBackend};
    use vfsi_sync::{FileOperand, ReadOp, VfOffset, WriteOp};
    let server = std::env::var("VFSI_NFS_SERVER").unwrap();
    let dir = std::path::PathBuf::from(std::env::var_os("VFSI_CACHE_EXPORT").unwrap());
    for minor in [1, 2] {
        let temp = tempfile::tempdir().unwrap();
        let session = Session::new(
            Cache::builder()
                .consistency(Consistency::CloseToOpen)
                .directory(temp.path().join("cache"))
                .allow_tmpfs_for_tests()
                .max_disk_bytes(1 << 20)
                .nfs_engine()
                .unwrap(),
        );
        let mut raw = NfsVecFs::connect_minor(&server, minor).unwrap();
        raw.attach_cache(session.engine.clone());
        assert!(raw.cache_identity(&FileOperand::from_fd(-1)).is_err());
        let mut inputs = Vec::new();
        let mut ops = Vec::new();
        for _ in 0..2 {
            let file = tempfile::NamedTempFile::new_in(&dir).unwrap();
            std::fs::write(file.path(), [1; 4096]).unwrap();
            let path = std::path::Path::new(file.path().file_name().unwrap());
            let op = raw.open_raw_impl(path, libc::O_RDONLY, 0).unwrap();
            ops.push(ReadOp::at(op, 0, 4096));
            inputs.push(file);
        }
        let files = ops.iter().map(|op| op.file.clone()).collect::<Vec<_>>();
        session
            .prepare(&mut raw, &files, &[libc::O_RDONLY; 2], false)
            .unwrap()();
        let read = |raw: &mut NfsVecFs| {
            session
                .read(&ops, 8192, |miss| raw.vread_impl(miss))
                .unwrap()
                .into_iter()
                .map(|row| row.unwrap().data[0])
                .collect::<Vec<_>>()
        };
        assert_eq!(read(&mut raw), [1, 1]);
        assert_eq!(read(&mut raw), [1, 1]);
        assert_eq!(session.engine.stats().hits, 2);
        let alias = inputs[0].path().with_extension("alias");
        std::fs::hard_link(inputs[0].path(), &alias).unwrap();
        let writer = raw
            .open_raw_impl(
                std::path::Path::new(alias.file_name().unwrap()),
                libc::O_WRONLY,
                0,
            )
            .unwrap();
        raw.write_impl(WriteOp::new(&writer, VfOffset::At(0), &[2][..]))
            .unwrap();
        raw.close_impl(&writer).unwrap();
        std::fs::remove_file(&alias).unwrap();
        assert_eq!(read(&mut raw), [2, 1]);
        assert_eq!(session.engine.stats().hits, 3);
        raw.reconnect().unwrap();
        assert_eq!(read(&mut raw), [2, 1]);
        assert_eq!(session.engine.stats().hits, 3);
        for file in files {
            raw.close_impl(&file).unwrap();
        }
    }
}

#[test]
#[ignore = "needs a private vnfs-test-server export and its local path"]
fn whole_path_fast_path_has_identical_compounds() {
    let dir = std::path::PathBuf::from(std::env::var_os("VFSI_CACHE_EXPORT").unwrap());
    let temp = tempfile::tempdir_in(&dir).unwrap();
    let paths = (0..1000)
        .map(|i| {
            let file = temp.path().join(i.to_string());
            std::fs::write(&file, (i as u32).to_be_bytes()).unwrap();
            file.strip_prefix(&dir).unwrap().to_owned()
        })
        .collect::<Vec<_>>();
    let server = std::env::var("VFSI_NFS_SERVER").unwrap();
    let run = |metrics: &Telemetry, fs: &dyn Fn() -> Vec<Vec<u8>>| {
        let before = metrics.snapshot();
        let data = fs();
        for (i, row) in data.iter().enumerate() {
            assert_eq!(*row, (i as u32).to_be_bytes());
        }
        assert_eq!(data.len(), 1000);
        let after = metrics.snapshot();
        (
            after.calls - before.calls,
            after.operations - before.operations,
        )
    };
    let metrics = Telemetry::default();
    let connect = || {
        let mut raw = NfsVecFs::connect_minor(&server, 2).unwrap();
        raw.set_telemetry(Some(metrics.clone()));
        raw
    };
    let plain = vfsi_nfs::FsClient::new(connect());
    eprintln!("whole plain");
    let baseline = run(&metrics, &|| plain.vread(&paths).unwrap());
    assert!(baseline.0 > 0);
    let store = tempfile::tempdir().unwrap();
    for bypass in [false, true] {
        let fs = connect()
            .cached(
                Cache::builder()
                    .consistency(Consistency::CloseToOpen)
                    .max_disk_bytes(1 << 20)
                    .directory(store.path().join("cache"))
                    .allow_tmpfs_for_tests(),
            )
            .unwrap()
            .bypass(bypass);
        eprintln!("whole bypass={bypass}");
        assert_eq!(run(&metrics, &|| fs.vread(&paths).unwrap()), baseline);
        assert_eq!(fs.stats().validations, 0);
        assert_eq!(fs.stats().source_reads, 0);
    }
    eprintln!("whole complete {baseline:?}");
}

#[test]
#[ignore = "needs a private vnfs-test-server export and its local path"]
fn raw_session_path_mutations_evict_aliases() {
    use vfsi_nfs::nfs::cache::Session;
    use vfsi_sync::backend::{HandleBackend, VectorBackend};
    use vfsi_sync::{ExtentPair, ReadOp};
    let server = std::env::var("VFSI_NFS_SERVER").unwrap();
    let dir = std::path::PathBuf::from(std::env::var_os("VFSI_CACHE_EXPORT").unwrap());
    for minor in [1, 2] {
        let temp = tempfile::tempdir().unwrap();
        let session = Session::new(
            Cache::builder()
                .consistency(Consistency::CloseToOpen)
                .directory(temp.path().join("cache"))
                .allow_tmpfs_for_tests()
                .max_disk_bytes(1 << 20)
                .nfs_engine()
                .unwrap(),
        );
        let mut raw = NfsVecFs::connect_minor(&server, minor).unwrap();
        raw.attach_cache(session.engine.clone());
        let folder = tempfile::tempdir_in(&dir).unwrap();
        let base = folder.path().strip_prefix(&dir).unwrap();
        let source = base.join("empty");
        std::fs::write(dir.join(&source), []).unwrap();
        for action in ["scalar", "vector", "copy", "counts", "adb"] {
            let path = base.join(action);
            let alias = path.with_extension("alias");
            std::fs::write(dir.join(&path), [1; 4096]).unwrap();
            std::fs::hard_link(dir.join(&path), dir.join(&alias)).unwrap();
            let file = raw.open_raw_impl(&path, libc::O_RDONLY, 0).unwrap();
            let ops = [ReadOp::at(file.clone(), 0, 4096)];
            session
                .prepare(
                    &mut raw,
                    std::slice::from_ref(&file),
                    &[libc::O_RDONLY],
                    false,
                )
                .unwrap()();
            let read = |raw: &mut NfsVecFs| {
                session
                    .read(&ops, 4096, |miss| raw.vread_impl(miss))
                    .unwrap()
                    .pop()
                    .unwrap()
                    .unwrap()
                    .data
            };
            assert_eq!(read(&mut raw), [1; 4096]);
            let hits = session.engine.stats().hits;
            assert_eq!(read(&mut raw), [1; 4096]);
            assert_eq!(session.engine.stats().hits, hits + 1);
            let flags = libc::O_WRONLY | libc::O_TRUNC;
            let pairs = [ExtentPair::from_os_paths(&source, 0, &alias, 0, None)];
            match action {
                "scalar" => {
                    let f = raw.open_raw_impl(&alias, flags, 0).unwrap();
                    raw.close_impl(&f).unwrap();
                }
                "vector" => {
                    let f = raw
                        .vopen_raw_impl(&[&alias], &[flags], &[0])
                        .unwrap()
                        .pop()
                        .unwrap()
                        .unwrap();
                    raw.close_impl(&f).unwrap();
                }
                "copy" => raw.vcopy_data_impl(&pairs).unwrap().pop().unwrap().unwrap(),
                "counts" => assert_eq!(
                    raw.copy_data_with_counts(&pairs)
                        .unwrap()
                        .pop()
                        .unwrap()
                        .unwrap(),
                    0
                ),
                _ => {
                    raw.vwrite_adb_impl(&[vfsi_sync::Adb::blocknum_only(
                        alias.to_str().unwrap(),
                        0,
                        8,
                        1,
                        0,
                        7,
                    )])
                    .unwrap();
                }
            }
            let expected = std::fs::read(dir.join(&path)).unwrap();
            assert_ne!(expected, [1; 4096]);
            assert!(
                read(&mut raw) == expected,
                "{action} left stale cache bytes"
            );
            raw.close_impl(&file).unwrap();
            session.forget([file.fd().unwrap()]);
        }
    }
}
