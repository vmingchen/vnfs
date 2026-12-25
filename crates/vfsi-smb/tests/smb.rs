//! Opt-in integration coverage for the SMB2/3 backend.
//!
//! Set `VFSI_SMB_SERVER` and `VFSI_SMB_SHARE` to run against a Samba share.
//! `VFSI_SMB_USERNAME`, `VFSI_SMB_PASSWORD`, and `VFSI_SMB_DOMAIN` default to
//! empty strings for guest access.
//! Set `VFSI_SMB_LOCAL_ROOT` to the share's local backing directory to exercise
//! hard links, reparse points, and external renames. `VFSI_SMB_REQUIRED=1`
//! fails tests when their required server or backing-directory fixture is missing.
//! Set `VFSI_SMB_RESTART_COMMAND` to a command that restarts the configured
//! server to enable recovery coverage.
//! The ignored DFS rejection test additionally needs `VFSI_SMB_DFS_SHARE`
//! naming a share configured with `msdfs root = yes` on that server.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    fs,
    path::{Path, PathBuf},
};
use vfsi_smb::{SmbConnectOptions, SmbVecFs};
use vfsi_sync::backend::{HandleBackend, VectorBackend};
use vfsi_sync::test_support::borrow_writes;
use vfsi_sync::*;
use vfsi_sync::{
    AttrMask, Capabilities, ExtentPair, FileOperand, ReadOp, VfAttrs, VfOffset, WriteOp,
};

use vfsi_sync::test_support as common;

#[cfg(feature = "test-faults")]
use std::sync::Arc;
#[cfg(feature = "test-faults")]
use vfsi_core::internal::faults::{FaultScript, OpenFaultPoint};
use vfsi_sync::test_support::test_native_code;

fn required(name: &str) -> bool {
    std::env::var(name).as_deref() == Ok("1")
}

fn require_local_root() -> Option<String> {
    let path = std::env::var("VFSI_SMB_LOCAL_ROOT")
        .ok()
        .filter(|path| !path.is_empty());
    assert!(
        path.is_some() || !required("VFSI_SMB_REQUIRED"),
        "VFSI_SMB_LOCAL_ROOT is required for this SMB test fixture"
    );
    path
}

/// Remove test fixtures through the local backing directory when the server
/// is running on this host. SMB intentionally lacks no-follow metadata, so the
/// generic recursive remover rejects these path-based cleanups.
fn cleanup_test_tree(path: &Path) {
    let Ok(local_root) = std::env::var("VFSI_SMB_LOCAL_ROOT") else {
        return;
    };
    let relative = path
        .strip_prefix("/")
        .expect("SMB test fixture paths are share-root relative");
    assert!(
        relative
            .components()
            .all(|component| { matches!(component, std::path::Component::Normal(_)) })
    );
    match fs::remove_dir_all(Path::new(&local_root).join(relative)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("remove local SMB test fixture {path:?}: {error}"),
    }
}

fn connect() -> Option<SmbVecFs> {
    connect_with_test_options(SmbConnectOptions::default())
}

fn connect_with_test_options(options: SmbConnectOptions) -> Option<SmbVecFs> {
    let (server, share) = match (
        std::env::var("VFSI_SMB_SERVER"),
        std::env::var("VFSI_SMB_SHARE"),
    ) {
        (Ok(server), Ok(share)) => (server, share),
        _ => {
            assert!(
                !required("VFSI_SMB_REQUIRED"),
                "VFSI_SMB_SERVER and VFSI_SMB_SHARE are required in this integration job"
            );
            return None;
        }
    };
    let username = std::env::var("VFSI_SMB_USERNAME").unwrap_or_default();
    let password = std::env::var("VFSI_SMB_PASSWORD").unwrap_or_default();
    let domain = std::env::var("VFSI_SMB_DOMAIN").unwrap_or_default();
    Some(
        SmbVecFs::connect_with_options(&server, &share, &username, &password, &domain, options)
            .expect("connect to configured SMB test share"),
    )
}

#[test]
fn invalid_path_components_do_not_disappear_before_open() {
    use std::os::unix::ffi::OsStrExt;
    let Some(mut fs) = connect() else { return };
    for (raw, kind) in [
        (
            b"bad\0/../file".as_slice(),
            std::io::ErrorKind::InvalidInput,
        ),
        (
            b"bad\xff/../file".as_slice(),
            std::io::Error::from_raw_os_error(libc::EILSEQ).kind(),
        ),
    ] {
        let path = Path::new(std::ffi::OsStr::from_bytes(raw));
        let err = fs.open_raw_impl(path, libc::O_RDONLY, 0).unwrap_err();
        assert_eq!(err.kind(), kind);
    }
}

#[test]
fn concurrent_clients_keep_independent_io_and_shutdown() {
    let Some(first) = connect() else {
        return;
    };
    let mut clients = vec![first, connect().unwrap(), connect().unwrap()];
    #[cfg(target_os = "linux")]
    eprintln!(
        "SMB three-client threads: {}",
        fs::read_to_string("/proc/self/status")
            .unwrap()
            .lines()
            .find(|line| line.starts_with("Threads:"))
            .unwrap()
    );
    let prefix = format!("/runtime-sharing-{}", std::process::id());
    clients[0]
        .ensure_dir_impl(Path::new(&prefix), 0o777)
        .unwrap();
    let started = std::time::Instant::now();
    let clients = std::thread::scope(|scope| {
        let workers: Vec<_> = clients
            .into_iter()
            .enumerate()
            .map(|(index, mut client)| {
                let path = format!("{prefix}/{index}");
                scope.spawn(move || {
                    let payload = vec![index as u8; 64 * 1024];
                    for _ in 0..16 {
                        client
                            .vwrite_impl(&[WriteOp::at(
                                FileOperand::from_path(&path),
                                0,
                                payload.as_slice(),
                            )
                            .with_creation()
                            .borrowed()])
                            .and_then(|outcomes| {
                                let count = outcomes.len();
                                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                                    .map_err(vfsi_core::IndexedError::into_cause)
                            })
                            .unwrap();
                        let reads = client
                            .vread_impl(&[ReadOp::at(
                                FileOperand::from_path(&path),
                                0,
                                payload.len(),
                            )])
                            .and_then(|outcomes| {
                                let count = outcomes.len();
                                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                                    .map_err(vfsi_core::IndexedError::into_cause)
                            })
                            .unwrap();
                        assert_eq!(reads[0].data, payload);
                    }
                    client
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>()
    });
    eprintln!("SMB concurrent three-client I/O: {:?}", started.elapsed());
    let mut clients = clients.into_iter();
    clients.next().unwrap().shutdown().unwrap();
    for (index, mut client) in clients.enumerate() {
        assert_eq!(
            client
                .vread_impl(&[ReadOp::at(
                    FileOperand::from_path(&format!("{prefix}/{}", index + 1)),
                    0,
                    1
                )])
                .and_then(|outcomes| {
                    let count = outcomes.len();
                    vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                        .map_err(vfsi_core::IndexedError::into_cause)
                })
                .unwrap()[0]
                .data,
            [index as u8 + 1]
        );
        client.shutdown().unwrap();
    }
    cleanup_test_tree(Path::new(&prefix));
}

#[test]
fn single_client_small_vectors_and_large_transfers() {
    let Some(mut client) = connect() else {
        return;
    };
    let prefix = format!("/runtime-single-{}", std::process::id());
    client.ensure_dir_impl(Path::new(&prefix), 0o777).unwrap();
    for (count, size) in [(32, 4096), (1, 2 * 1024 * 1024)] {
        let files: Vec<_> = (0..count)
            .map(|index| FileOperand::from_path(&format!("{prefix}/{count}-{index}")))
            .collect();
        let payloads: Vec<_> = (0..count)
            .map(|index| vec![index as u8 + 1; size])
            .collect();
        let writes: Vec<_> = files
            .iter()
            .zip(&payloads)
            .map(|(file, bytes)| {
                WriteOp::new(file, VfOffset::At(0), bytes.as_slice()).with_creation()
            })
            .collect();
        let reads: Vec<_> = files
            .iter()
            .map(|file| ReadOp::at(file.clone(), 0, size))
            .collect();
        let started = std::time::Instant::now();
        for _ in 0..8 {
            let written = client
                .vwrite_impl(&writes)
                .and_then(|outcomes| {
                    let count = outcomes.len();
                    vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                        .map_err(vfsi_core::IndexedError::into_cause)
                })
                .unwrap();
            assert_eq!(written.len(), count);
            assert!(written.iter().all(|result| result.bytes_written == size));
            let data = client
                .vread_impl(&reads)
                .and_then(|outcomes| {
                    let count = outcomes.len();
                    vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                        .map_err(vfsi_core::IndexedError::into_cause)
                })
                .unwrap();
            assert_eq!(data.len(), count);
            for (result, payload) in data.iter().zip(&payloads) {
                assert_eq!(&result.data, payload);
            }
        }
        eprintln!(
            "SMB single case={count}-{size} I/O: {:?}",
            started.elapsed()
        );
    }
    client.shutdown().unwrap();
    cleanup_test_tree(Path::new(&prefix));
}

#[test]
#[ignore = "requires VFSI_SMB_SERVER and a VFSI_SMB_DFS_SHARE advertising DFS"]
fn dfs_share_is_rejected_at_connect_while_an_ordinary_share_works() {
    let server = std::env::var("VFSI_SMB_SERVER").expect("VFSI_SMB_SERVER is required");
    let share = std::env::var("VFSI_SMB_DFS_SHARE").expect("VFSI_SMB_DFS_SHARE is required");
    let username = std::env::var("VFSI_SMB_USERNAME").unwrap_or_default();
    let password = std::env::var("VFSI_SMB_PASSWORD").unwrap_or_default();
    let domain = std::env::var("VFSI_SMB_DOMAIN").unwrap_or_default();
    let ordinary = connect().expect("ordinary share fixture is required");
    ordinary.shutdown().unwrap();
    let error = SmbVecFs::connect(&server, &share, &username, &password, &domain)
        .err()
        .expect("DFS membership must be rejected before exposing a backend");
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    assert!(!vfsi_core::transport_kind(&(error)).is_some());
    assert_eq!(
        vfsi_core::internal::errors::path(&(error)),
        Some(Path::new(&share))
    );
    assert!(
        error
            .to_string()
            .contains("SMB DFS referrals are unsupported")
    );
}

#[test]
fn recursive_copy_uses_share_defaults_for_every_destination_directory() {
    let Some(mut fs) = connect() else { return };
    let root = PathBuf::from(format!("/vfsi-smb-copy-defaults-{}", std::process::id()));
    let source = root.join("source");
    fs.ensure_dir_impl(&source.join("nested/empty"), 0o777)
        .unwrap();
    fs.vwrite_impl(&borrow_writes(&[
        WriteOp::from_os_path(&source.join("root-file"), VfOffset::At(0), b"root".to_vec())
            .with_creation(),
        WriteOp::from_os_path(
            &source.join("nested/file"),
            VfOffset::At(0),
            b"child".to_vec(),
        )
        .with_creation(),
    ]))
    .and_then(|outcomes| {
        let count = outcomes.len();
        vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
            .map_err(vfsi_core::IndexedError::into_cause)
    })
    .unwrap();
    for server_copy in [false, true] {
        let destination = root.join(format!("copy-{server_copy}"));
        fs.copy_tree_impl(&source, &destination, false, server_copy)
            .unwrap();
        for (path, contents) in [
            ("root-file", b"root".as_slice()),
            ("nested/file", b"child".as_slice()),
        ] {
            assert_eq!(
                fs.read_raw_impl(&FileOperand::from_os_path(&destination.join(path)), 0, 16)
                    .unwrap(),
                contents
            );
        }
        assert_eq!(
            fs.stat_impl(&destination.join("nested/empty"))
                .unwrap()
                .ftype,
            VfType::Directory
        );
        {
            let remove_roots: &[&std::path::Path] = &[
                &destination.join("nested/file"),
                &destination.join("root-file"),
            ];
            vfsi_core::internal::collect_vec_result(
                fs.remove_paths_impl(remove_roots, false),
                remove_roots.len(),
            )
            .map(|_| ())
        }
        .unwrap();
        {
            let remove_roots: &[&std::path::Path] = &[
                &destination.join("nested/empty"),
                &destination.join("nested"),
                &destination,
            ];
            vfsi_core::internal::collect_vec_result(
                fs.remove_paths_impl(remove_roots, false),
                remove_roots.len(),
            )
            .map(|_| ())
        }
        .unwrap();
    }
    // Only implicit defaults change: explicit unsupported Unix modes still fail.
    let private = root.join("private");
    assert_eq!(
        fs.mkdir_raw_impl(&private, 0o700).unwrap_err().kind(),
        std::io::ErrorKind::Unsupported
    );
    assert!(!fs.exists_impl(&private).unwrap());
    {
        let remove_roots: &[&std::path::Path] =
            &[&source.join("nested/file"), &source.join("root-file")];
        vfsi_core::internal::collect_vec_result(
            fs.remove_paths_impl(remove_roots, false),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
    {
        let remove_roots: &[&std::path::Path] = &[
            &source.join("nested/empty"),
            &source.join("nested"),
            &source,
            &root,
        ];
        vfsi_core::internal::collect_vec_result(
            fs.remove_paths_impl(remove_roots, false),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
}

#[test]
fn native_directory_visitor_reenters_client_across_snapshot_pages() {
    let Some(backend) = connect() else {
        return;
    };
    let Some(local_root) = require_local_root() else {
        return;
    };
    let name = format!("vfsi-smb-visit-{}", std::process::id());
    let local_dir = Path::new(&local_root).join(&name);
    let _ = fs::remove_dir_all(&local_dir);
    fs::create_dir(&local_dir).unwrap();
    for index in 0..3 {
        fs::write(local_dir.join(format!("item-{index}")), b"x").unwrap();
    }

    let client = vfsi_sync::FsClient::new(backend);
    let remote_dir = format!("/{name}");
    for sort in [false, true] {
        let mut seen = Vec::new();
        client
            .walk(
                &remote_dir,
                vfsi_core::api::WalkOptions::new(vfsi_core::api::ListDirOptions::new())
                    .with_sort_by_name(sort),
                |entry| {
                    assert_eq!(client.attrs(entry.entry.path())?.len(), Some(1));
                    seen.push(entry.entry.path().to_path_buf());
                    Ok(vfsi_core::api::WalkControl::Continue)
                },
            )
            .unwrap();
        assert_eq!(seen.len(), 3);
        if sort {
            assert!(seen.windows(2).all(|pair| pair[0] < pair[1]));
        }
    }
    drop(client);
    fs::remove_dir_all(local_dir).unwrap();
}

#[test]
fn configurable_deadlines_connect_to_samba() {
    let mut options = SmbConnectOptions::default();
    options.connect_timeout = std::time::Duration::from_secs(5);
    options.request_timeout = std::time::Duration::from_secs(5);
    let Some(client) = connect_with_test_options(options) else {
        return;
    };
    client
        .shutdown()
        .expect("disconnect SMB deadline test client");
}

#[cfg(feature = "test-faults")]
#[test]
fn concurrent_write_preflight_detects_hard_link_aliases() {
    let Some(mut client) = connect() else {
        eprintln!("skipping SMB alias test: VFSI_SMB_SERVER/SHARE not set");
        return;
    };
    let Some(local_root) = require_local_root() else {
        return;
    };
    let name = format!("vfsi-smb-alias-{}", std::process::id());
    let local_dir = Path::new(&local_root).join(&name);
    let _ = fs::remove_dir_all(&local_dir);
    fs::create_dir(&local_dir).unwrap();
    fs::set_permissions(&local_dir, fs::Permissions::from_mode(0o777)).unwrap();
    let local_first = local_dir.join("first");
    let local_alias = local_dir.join("alias");
    fs::write(&local_first, b"0000").unwrap();
    fs::set_permissions(&local_first, fs::Permissions::from_mode(0o666)).unwrap();
    fs::hard_link(&local_first, &local_alias).unwrap();

    let first = PathBuf::from(format!("/{name}/first"));
    let alias = PathBuf::from(format!("/{name}/alias"));
    client
        .vwrite_impl(&borrow_writes(&[
            WriteOp::from_os_path(&first, VfOffset::At(0), b"1111".to_vec()),
            WriteOp::from_os_path(&alias, VfOffset::At(0), b"2222".to_vec()),
        ]))
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                .map_err(vfsi_core::IndexedError::into_cause)
        })
        .unwrap();
    assert!(!client.test_last_writev_was_concurrent());
    assert_eq!(
        client
            .vread_all_impl(&[FileOperand::from_os_path(&first)])
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap()[0],
        b"2222"
    );
    client.shutdown().unwrap();
    fs::remove_dir_all(local_dir).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn concurrent_write_preflight_keeps_distinct_files_vectorized() {
    let Some(mut client) = connect() else {
        eprintln!("skipping SMB identity test: VFSI_SMB_SERVER/SHARE not set");
        return;
    };
    let root = PathBuf::from(format!("/vfsi-smb-identities-{}", std::process::id()));
    cleanup_test_tree(&root);
    client.mkdir_raw_impl(&root, 0o777).unwrap();
    let first = root.join("first");
    let second = root.join("second");
    client
        .vwrite_impl(&borrow_writes(&[
            WriteOp::from_os_path(&first, VfOffset::At(0), b"0000".to_vec()).with_creation(),
            WriteOp::from_os_path(&second, VfOffset::At(0), b"0000".to_vec()).with_creation(),
        ]))
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                .map_err(vfsi_core::IndexedError::into_cause)
        })
        .unwrap();
    client
        .vwrite_impl(&borrow_writes(&[
            WriteOp::from_os_path(&first, VfOffset::At(0), b"1111".to_vec()),
            WriteOp::from_os_path(&second, VfOffset::At(0), b"2222".to_vec()),
        ]))
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                .map_err(vfsi_core::IndexedError::into_cause)
        })
        .unwrap();
    assert!(client.test_last_writev_was_concurrent());
    cleanup_test_tree(&root);
    client.shutdown().unwrap();
}

#[test]
fn recursive_remove_requires_no_follow_metadata() {
    let Some(mut fs) = connect() else {
        eprintln!("skipping SMB removal capability test: VFSI_SMB_SERVER/SHARE not set");
        return;
    };
    let root = PathBuf::from(format!("/vfsi-smb-no-lstat-{}", std::process::id()));
    cleanup_test_tree(&root);
    fs.mkdir_raw_impl(&root, 0o777).unwrap();
    let child = root.join("keep");
    fs.vwrite_impl(&borrow_writes(&[WriteOp::from_os_path(
        &child,
        VfOffset::At(0),
        b"x".to_vec(),
    )
    .with_creation()]))
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                .map_err(vfsi_core::IndexedError::into_cause)
        })
        .unwrap();

    let error = {
        let remove_roots: &[&std::path::Path] = &[root.as_path()];
        vfsi_core::internal::collect_vec_result(
            fs.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap_err();
    assert_eq!(error.cause().kind(), std::io::ErrorKind::Unsupported);
    assert!(
        fs.exists_impl(&child).unwrap(),
        "unsupported removal must not mutate"
    );
    cleanup_test_tree(&root);
}

#[test]
fn timestamp_updates_reject_control_values_without_changing_the_file() {
    let Some(mut fs) = connect() else { return };
    let root = PathBuf::from(format!("/vfsi-smb-time-controls-{}", std::process::id()));
    fs.create_dir_impl(&root, 0o777).unwrap();
    let path = root.join("file");
    let file = fs
        .open_raw_impl(&path, libc::O_CREAT | libc::O_RDWR, 0o666)
        .unwrap();
    let baseline = VfAttrs {
        file: file.clone(),
        masks: AttrMask::ATIME | AttrMask::MTIME,
        atime_sec: 1_700_000_000,
        mtime_sec: 1_700_000_001,
        ..VfAttrs::default()
    };
    {
        let batch_updates = std::slice::from_ref(&baseline);
        vfsi_core::internal::collect_vec_result(
            fs.vsetattrs_raw_impl(batch_updates),
            batch_updates.len(),
        )
        .map(|_| ())
    }
    .unwrap();
    for target in [file.clone(), FileOperand::from_os_path(&path)] {
        let update = VfAttrs {
            file: target,
            masks: AttrMask::ATIME | AttrMask::MTIME,
            atime_sec: -11_644_473_600,
            mtime_sec: -11_644_473_600,
            ..VfAttrs::default()
        };
        let error = {
            let batch_updates = &[update];
            vfsi_core::internal::collect_vec_result(
                fs.vsetattrs_raw_impl(batch_updates),
                batch_updates.len(),
            )
            .map(|_| ())
        }
        .unwrap_err();
        assert_eq!(error.cause().kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(error.index(), Some(0));
        let mut attrs = [VfAttrs {
            file: file.clone(),
            masks: AttrMask::ATIME | AttrMask::MTIME,
            ..VfAttrs::default()
        }];
        fs.vgetattrs_impl(&mut attrs).unwrap();
        assert_eq!(attrs[0].atime_sec, baseline.atime_sec);
        assert_eq!(attrs[0].mtime_sec, baseline.mtime_sec);
    }
    fs.close_impl(&file).unwrap();
    cleanup_test_tree(&root);
}

#[test]
fn rust_native_file_workflow_on_smb() {
    let Some(fs) = connect() else {
        eprintln!("skipping SMB integration test: VFSI_SMB_SERVER/SHARE not set");
        return;
    };
    let client = vfsi_sync::FsClient::new(fs);
    let root = PathBuf::from(format!("/vfsi-smb-native-{}", std::process::id()));
    cleanup_test_tree(&root);
    client.mkdir(&root).unwrap();
    let paths = [root.join("one"), root.join("two")];
    let files = client
        .vopen_with(
            &paths,
            vfsi_core::api::OpenOptions::new()
                .with_read(true)
                .with_write(true)
                .with_create(true)
                .with_truncate(true),
        )
        .unwrap();
    client
        .vwrite_native(&[
            files[0].write_request_at(0, b"one"),
            files[1].write_request_at(0, b"two"),
        ])
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                .map_err(vfsi_core::IndexedError::into_cause)
        })
        .unwrap();
    let values = client
        .vread_native(&[
            files[0].read_request_at(0, 3),
            files[1].read_request_at(0, 3),
        ])
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                .map_err(vfsi_core::IndexedError::into_cause)
        })
        .unwrap();
    assert_eq!(values[0].data, b"one");
    assert_eq!(values[1].data, b"two");
    client.vclose_owned(files).unwrap();
    cleanup_test_tree(&root);
}

#[test]
fn descriptor_metadata_never_reopens_a_replaced_path() {
    let Some(mut fs) = connect() else {
        return;
    };
    let root = PathBuf::from(format!("/vfsi-smb-retained-{}", std::process::id()));
    cleanup_test_tree(&root);
    fs.create_dir_impl(&root, 0o777).unwrap();
    let original = root.join("original");
    let renamed = root.join("renamed");
    let file = fs
        .open_raw_impl(&original, libc::O_CREAT | libc::O_RDWR, 0o666)
        .unwrap();
    fs.write_raw_impl(&file, 0, b"original").unwrap();
    assert_eq!(fs.fstat_impl(&file).unwrap().size, 8);
    {
        let rename_pairs = &[(
            FileOperand::from_os_path(&original),
            FileOperand::from_os_path(&renamed),
        )];
        vfsi_core::internal::collect_vec_result(fs.vrename_impl(rename_pairs), rename_pairs.len())
            .map(|_| ())
    }
    .unwrap();
    fs.vwrite_impl(&borrow_writes(&[WriteOp::from_os_path(
        &original,
        VfOffset::At(0),
        b"replacement".to_vec(),
    )
    .with_creation()]))
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                .map_err(vfsi_core::IndexedError::into_cause)
        })
        .unwrap();
    assert_eq!(fs.fstat_impl(&file).unwrap().size, 8);
    assert_eq!(fs.read_raw_impl(&file, 0, 8).unwrap(), b"original");
    assert_eq!(fs.stat_impl(&original).unwrap().size, 11);
    fs.close_impl(&file).unwrap();
    cleanup_test_tree(&root);
}

#[cfg(feature = "test-faults")]
#[test]
fn smb_openv_injected_registration_failure_closes_all_successes() {
    let Some(mut fs) = connect() else {
        eprintln!("skipping SMB integration test: VFSI_SMB_SERVER/SHARE not set");
        return;
    };
    let root = PathBuf::from(format!("/vfsi-smb-openv-fault-{}", std::process::id()));
    cleanup_test_tree(&root);
    fs.mkdir_raw_impl(root.as_path(), 0o777).unwrap();
    let paths = [root.join("f0"), root.join("f1"), root.join("f2")];
    let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeRegister { index: 1 },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "injected registration failure",
        ),
    ));
    fs.set_fault_injector(script.clone());
    let error = vfsi_sync::backend::helpers::open_raw_batch(
        &mut fs,
        &refs,
        &[libc::O_CREAT | libc::O_EXCL | libc::O_RDWR; 3],
        &[0o666; 3],
    )
    .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert!(
        script.is_consumed(),
        "unused faults: {:?}",
        script.remaining()
    );
    assert_eq!(fs.test_open_handle_count(), 0);
    cleanup_test_tree(&root);
}

#[cfg(feature = "test-faults")]
#[test]
fn smb_failed_strict_open_quarantines_unconfirmed_cleanup() {
    let Some(mut fs) = connect() else {
        eprintln!("skipping SMB integration test: VFSI_SMB_SERVER/SHARE not set");
        return;
    };
    let root = PathBuf::from(format!("/vfsi-smb-cleanup-fault-{}", std::process::id()));
    cleanup_test_tree(&root);
    fs.mkdir_raw_impl(root.as_path(), 0o777).unwrap();
    let paths = [root.join("one"), root.join("two")];
    let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
    let script = Arc::new(FaultScript::new([
        (
            OpenFaultPoint::BeforeRegister { index: 1 },
            vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Other,
                "injected registration failure",
            ),
        ),
        (
            OpenFaultPoint::BeforeCloseDispatch { index: 0 },
            vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Other,
                "injected cleanup close failure",
            ),
        ),
    ]));
    fs.set_fault_injector(script.clone());
    assert!(
        vfsi_core::transport_kind(
            vfsi_sync::backend::helpers::open_raw_batch(
                &mut fs,
                &refs,
                &[libc::O_CREAT | libc::O_RDWR; 2],
                &[0o666; 2],
            )
            .unwrap_err()
            .cause()
        )
        .is_some()
    );
    assert!(script.is_consumed());
    assert_eq!(fs.test_open_handle_count(), 0);
    assert_eq!(fs.test_deferred_close_count(), 1);
    let next_path = root.join("next");
    let next = vfsi_sync::backend::helpers::open_raw_batch(
        &mut fs,
        &[next_path.as_path()],
        &[libc::O_CREAT | libc::O_RDWR],
        &[0o666],
    )
    .unwrap();
    assert_eq!(fs.test_deferred_close_count(), 0);
    assert!(
        fs.vclose_impl(&next)
            .unwrap()
            .into_iter()
            .all(|result| result.is_ok())
    );
    cleanup_test_tree(&root);
}

#[cfg(feature = "test-faults")]
#[test]
fn owned_scalar_close_failure_drains_backend_cleanup_before_extraction() {
    let Some(mut fs) = connect() else { return };
    let root = PathBuf::from(format!("/vfsi-smb-owned-close-{}", std::process::id()));
    cleanup_test_tree(&root);
    fs.mkdir_raw_impl(&root, 0o777).unwrap();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeCloseDispatch { index: 0 },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "injected scalar close failure",
        ),
    ));
    fs.set_fault_injector(script.clone());
    let client = vfsi_sync::FsClient::new(fs);
    let file = client.create(root.join("file")).unwrap();
    assert!(vfsi_core::transport_kind(&(file.close().unwrap_err())).is_some());
    assert!(script.is_consumed());
    client
        .drain_cleanup()
        .expect("failed scalar close must drain the retained remote handle");
    let backend = client
        .into_inner()
        .expect("completed deferred cleanup must allow backend extraction");
    assert_eq!(backend.test_open_handle_count(), 0);
    assert_eq!(backend.test_deferred_close_count(), 0);
    backend.shutdown().unwrap();
    cleanup_test_tree(&root);
}

#[cfg(feature = "test-faults")]
#[test]
fn owned_partial_close_drains_live_and_already_closed_handles() {
    let Some(mut fs) = connect() else { return };
    let root = PathBuf::from(format!("/vfsi-smb-owned-closev-{}", std::process::id()));
    cleanup_test_tree(&root);
    fs.mkdir_raw_impl(&root, 0o777).unwrap();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeCloseItem { index: 1 },
        std::io::Error::from_raw_os_error(libc::EIO),
    ));
    fs.set_fault_injector(script.clone());
    let client = vfsi_sync::FsClient::new(fs);
    let paths = [root.join("first"), root.join("second"), root.join("third")];
    let requests: Vec<_> = paths
        .iter()
        .map(|path| OpenOp::new(path, OpenFlags::WRITE | OpenFlags::CREATE_NEW))
        .collect();
    let mut files = client.vopen_ops(&requests).unwrap();
    let error = client.vclose(&mut files).unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert!(script.is_consumed());
    drop(files);
    client
        .drain_cleanup()
        .expect("cleanup must accept confirmed closes and finish the remaining handle");
    let backend = client
        .into_inner()
        .expect("partial vector close must not leave stale cleanup ownership");
    assert_eq!(backend.test_open_handle_count(), 0);
    assert_eq!(backend.test_deferred_close_count(), 0);
    backend.shutdown().unwrap();
    cleanup_test_tree(&root);
}

#[cfg(feature = "test-faults")]
#[test]
fn smb_closev_failure_keeps_handles_available_for_cleanup() {
    let Some(mut fs) = connect() else {
        eprintln!("skipping SMB integration test: VFSI_SMB_SERVER/SHARE not set");
        return;
    };
    let root = PathBuf::from(format!("/vfsi-smb-closev-fault-{}", std::process::id()));
    cleanup_test_tree(&root);
    fs.mkdir_raw_impl(root.as_path(), 0o777).unwrap();
    let paths = [root.join("f0"), root.join("f1")];
    let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
    let files = vfsi_sync::backend::helpers::open_raw_batch(
        &mut fs,
        &refs,
        &[libc::O_CREAT | libc::O_RDWR; 2],
        &[0o666; 2],
    )
    .unwrap();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeCloseDispatch { index: 0 },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "injected close failure",
        ),
    ));
    fs.set_fault_injector(script.clone());
    assert!(vfsi_core::transport_kind(&(fs.vclose_impl(&files).unwrap_err())).is_some());
    assert_eq!(fs.test_open_handle_count(), 2);
    assert!(script.is_consumed());
    assert!(
        fs.vclose_impl(&files)
            .unwrap()
            .into_iter()
            .all(|result| result.is_ok())
    );
    cleanup_test_tree(&root);
}

#[cfg(feature = "test-faults")]
#[test]
fn smb_closev_removes_successes_on_both_sides_of_a_failure() {
    let Some(mut fs) = connect() else {
        eprintln!("skipping SMB integration test: VFSI_SMB_SERVER/SHARE not set");
        return;
    };
    let root = PathBuf::from(format!("/vfsi-smb-close-results-{}", std::process::id()));
    cleanup_test_tree(&root);
    fs.mkdir_raw_impl(root.as_path(), 0o777).unwrap();
    let paths = [root.join("f0"), root.join("f1"), root.join("f2")];
    let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
    let files = vfsi_sync::backend::helpers::open_raw_batch(
        &mut fs,
        &refs,
        &[libc::O_CREAT | libc::O_RDWR; 3],
        &[0o666; 3],
    )
    .unwrap();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeCloseItem { index: 1 },
        std::io::Error::from_raw_os_error(libc::EIO),
    ));
    fs.set_fault_injector(script.clone());
    let outcomes = fs.vclose_impl(&files).unwrap();
    assert!(outcomes[0].is_ok() && outcomes[2].is_ok());
    let error = outcomes[1].as_ref().unwrap_err();
    assert_eq!(error.state(), vfsi_core::FailureState::NotAttempted);
    let _: &std::io::Error = error.cause();
    assert!(script.is_consumed());
    assert_eq!(fs.test_open_handle_count(), 1);
    fs.close_impl(&files[1]).unwrap();
    assert_eq!(fs.test_open_handle_count(), 0);
    cleanup_test_tree(&root);
}

#[cfg(feature = "test-faults")]
#[test]
fn smb_scalar_open_registration_failure_closes_remote_open() {
    let Some(mut fs) = connect() else {
        eprintln!("skipping SMB integration test: VFSI_SMB_SERVER/SHARE not set");
        return;
    };
    let root = PathBuf::from(format!(
        "/vfsi-smb-scalar-open-fault-{}",
        std::process::id()
    ));
    cleanup_test_tree(&root);
    fs.mkdir_raw_impl(root.as_path(), 0o777).unwrap();
    let path = root.join("file");
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeRegister { index: 0 },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "injected scalar registration failure",
        ),
    ));
    fs.set_fault_injector(script.clone());
    assert!(
        vfsi_core::transport_kind(
            &(fs.open_raw_impl(path.as_path(), libc::O_CREAT | libc::O_RDWR, 0o666)
                .unwrap_err())
        )
        .is_some()
    );
    assert!(script.is_consumed());
    assert_eq!(fs.test_open_handle_count(), 0);
    cleanup_test_tree(&root);
}

#[cfg(feature = "test-faults")]
#[test]
fn smb_confirmed_write_advances_descriptor_when_flush_path_fails() {
    let Some(mut fs) = connect() else {
        eprintln!("skipping SMB integration test: VFSI_SMB_SERVER/SHARE not set");
        return;
    };
    let root = PathBuf::from(format!("/vfsi-smb-partial-write-{}", std::process::id()));
    cleanup_test_tree(&root);
    fs.mkdir_raw_impl(root.as_path(), 0o777).unwrap();
    let path = root.join("file");
    let file = fs
        .open_raw_impl(path.as_path(), libc::O_CREAT | libc::O_RDWR, 0o666)
        .unwrap();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::AfterWriteChunk { chunk: 0 },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "injected failure after confirmed write",
        ),
    ));
    fs.set_fault_injector(script.clone());
    assert!(
        vfsi_core::transport_kind(
            &(fs.vwrite_impl(&borrow_writes(&[WriteOp::new(
                file.clone(),
                VfOffset::Cur,
                b"a".to_vec(),
            )]))
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap_err())
        )
        .is_some()
    );
    assert!(script.is_consumed());
    fs.vwrite_impl(&borrow_writes(&[WriteOp::new(
        file.clone(),
        VfOffset::Cur,
        b"b".to_vec(),
    )]))
    .and_then(|outcomes| {
        let count = outcomes.len();
        vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
            .map_err(vfsi_core::IndexedError::into_cause)
    })
    .unwrap();
    let read = fs
        .vread_impl(&[ReadOp::new(file.clone(), VfOffset::At(0), 2)])
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                .map_err(vfsi_core::IndexedError::into_cause)
        })
        .unwrap();
    assert_eq!(read[0].data, b"ab");
    fs.close_impl(&file).unwrap();
    cleanup_test_tree(&root);
}

#[test]
fn samba_round_trip_and_copy() {
    let Some(mut fs) = connect() else {
        eprintln!("skipping SMB integration test: VFSI_SMB_SERVER/SHARE not set");
        return;
    };
    let dialect = fs.dialect() as u16;
    assert!((0x0202..=0x0311).contains(&dialect));
    if let Ok(expected) = std::env::var("VFSI_SMB_EXPECT_DIALECT") {
        let expected = u16::from_str_radix(expected.trim_start_matches("0x"), 16)
            .expect("hex VFSI_SMB_EXPECT_DIALECT");
        assert_eq!(dialect, expected);
    }
    let expect_copy = std::env::var("VFSI_SMB_EXPECT_SERVER_COPY").as_deref() != Ok("0");
    assert_eq!(
        fs.capabilities().contains(Capabilities::SERVER_COPY),
        expect_copy
    );
    assert!(!fs.capabilities().intersects(Capabilities::UNIX_SEMANTICS));
    assert_eq!(fs.server_copy_enabled(), expect_copy);

    let root = PathBuf::from(format!("/vfsi-smb-test-{}", std::process::id()));
    cleanup_test_tree(&root);
    fs.ensure_dir_impl(&root, 0o777)
        .expect("create test directory");

    let batch_dirs = [root.join("batch-a"), root.join("batch-b")];
    let dir_attrs: Vec<VfAttrs> = batch_dirs
        .iter()
        .map(|path| VfAttrs {
            file: FileOperand::from_os_path(path),
            masks: AttrMask::MODE,
            mode: 0o777,
            ..VfAttrs::default()
        })
        .collect();
    fs.vmkdir_impl(&dir_attrs)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_core::internal::collect_vec_result(Ok(outcomes), count)
                .map(|_| ())
                .map_err(vfsi_core::IndexedError::into_cause)
        })
        .expect("concurrent mkdirv");
    let batch_files = [batch_dirs[0].join("one"), batch_dirs[1].join("two")];
    let batch_refs: Vec<&Path> = batch_files.iter().map(PathBuf::as_path).collect();
    let opened = fs
        .vopen_raw_simple_impl(&batch_refs, libc::O_CREAT | libc::O_RDWR, 0o666)
        .expect("concurrent openv");
    assert!(
        fs.vclose_impl(&opened)
            .expect("concurrent closev")
            .into_iter()
            .all(|result| result.is_ok())
    );
    let renamed_files = [batch_dirs[0].join("renamed"), batch_dirs[1].join("renamed")];
    {
        let rename_pairs = &[
            (
                FileOperand::from_os_path(&batch_files[0]),
                FileOperand::from_os_path(&renamed_files[0]),
            ),
            (
                FileOperand::from_os_path(&batch_files[1]),
                FileOperand::from_os_path(&renamed_files[1]),
            ),
        ];
        vfsi_core::internal::collect_vec_result(fs.vrename_impl(rename_pairs), rename_pairs.len())
            .map(|_| ())
    }
    .expect("concurrent renamev");
    {
        let remove_files = &[
            FileOperand::from_os_path(&renamed_files[0]),
            FileOperand::from_os_path(&renamed_files[1]),
        ];
        vfsi_core::internal::collect_vec_result(fs.vremove_impl(remove_files), remove_files.len())
            .map(|_| ())
    }
    .expect("concurrent removev files");
    {
        let remove_files = &[
            FileOperand::from_os_path(&batch_dirs[0]),
            FileOperand::from_os_path(&batch_dirs[1]),
        ];
        vfsi_core::internal::collect_vec_result(fs.vremove_impl(remove_files), remove_files.len())
            .map(|_| ())
    }
    .expect("concurrent removev directories");

    let source = root.join("source.bin");
    let renamed = root.join("renamed.bin");
    let copied = root.join("copied.bin");
    let file = fs
        .open_raw_impl(&source, libc::O_CREAT | libc::O_TRUNC | libc::O_RDWR, 0o666)
        .expect("open source");
    assert_eq!(fs.write_raw_impl(&file, 0, b"hello over smb").unwrap(), 14);
    assert_eq!(fs.read_raw_impl(&file, 6, 4).unwrap(), b"over");
    fs.close_impl(&file).unwrap();

    let path_read = fs
        .vread_impl(&[ReadOp::from_os_path(&source, VfOffset::At(0), 64)])
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                .map_err(vfsi_core::IndexedError::into_cause)
        })
        .unwrap();
    assert_eq!(path_read[0].data, b"hello over smb");

    {
        let rename_pairs = &[(
            FileOperand::from_os_path(&source),
            FileOperand::from_os_path(&renamed),
        )];
        vfsi_core::internal::collect_vec_result(fs.vrename_impl(rename_pairs), rename_pairs.len())
            .map(|_| ())
    }
    .unwrap();
    {
        let copy_pairs = &[ExtentPair::from_os_paths(&renamed, 0, &copied, 0, None)];
        vfsi_core::internal::collect_vec_result(
            fs.vcopy_impl(copy_pairs, vfsi_core::CopyOptions::new()),
            copy_pairs.len(),
        )
        .map(|_| ())
    }
    .unwrap();
    assert_eq!(
        fs.vread_all_impl(&[FileOperand::from_os_path(&copied)])
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap()[0],
        b"hello over smb"
    );

    let patch = WriteOp::from_os_path(&copied, VfOffset::At(6), b"SMB3".to_vec());
    fs.vwrite_impl(&borrow_writes(&[patch]))
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                .map_err(vfsi_core::IndexedError::into_cause)
        })
        .unwrap();
    assert_eq!(
        fs.vread_all_impl(&[FileOperand::from_os_path(&copied)])
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap()[0],
        b"hello SMB3 smb"
    );
    assert_eq!(
        fs.lstat_impl(&copied).unwrap_err().kind(),
        std::io::ErrorKind::Unsupported
    );
    let no_follow_mode = VfAttrs {
        file: FileOperand::from_os_path(&copied),
        masks: AttrMask::MODE,
        mode: 0o600,
        ..VfAttrs::default()
    };
    assert_eq!(
        {
            let batch_updates = &[no_follow_mode];
            vfsi_core::internal::collect_vec_result(
                fs.vsetattrs_raw_nofollow_impl(batch_updates),
                batch_updates.len(),
            )
            .map(|_| ())
        }
        .unwrap_err()
        .cause()
        .kind(),
        std::io::ErrorKind::Unsupported
    );

    // Exceed Samba's usual single-request limit so vwrite_impl chunks
    // the write and vread_all_impl uses the bounded whole-file reader.
    let large = root.join("large.bin");
    let large_data = vec![b'L'; 10 * 1024 * 1024 + 123];
    fs.vwrite_impl(&borrow_writes(&[WriteOp::from_os_path(
        &large,
        VfOffset::At(0),
        large_data.clone(),
    )
    .with_creation()
    .with_truncate()]))
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                .map_err(vfsi_core::IndexedError::into_cause)
        })
        .expect("large SMB write");
    assert_eq!(
        fs.vread_all_impl(&[FileOperand::from_os_path(&large)])
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .expect("large SMB read")[0],
        large_data
    );
    cleanup_test_tree(Path::new(&root));
}

#[test]
fn shared_suite_on_smb() {
    let Some(mut fs) = connect() else {
        eprintln!("skipping SMB conformance test: VFSI_SMB_SERVER/SHARE not set");
        return;
    };
    let base = format!("/vfsi-smb-conformance-{}", std::process::id());
    cleanup_test_tree(Path::new(&base));
    common::run_suite(&mut fs, &base);
    cleanup_test_tree(Path::new(&base));
}

#[test]
fn path_reads_recover_after_server_restart() {
    let Some(mut fs) = connect() else {
        eprintln!("skipping SMB reconnect test: VFSI_SMB_SERVER/SHARE not set");
        return;
    };
    let Ok(restart) = std::env::var("VFSI_SMB_RESTART_COMMAND") else {
        assert!(
            !required("VFSI_SMB_REQUIRE_RECONNECT"),
            "VFSI_SMB_RESTART_COMMAND is required in this reconnect job"
        );
        eprintln!("skipping SMB reconnect test: VFSI_SMB_RESTART_COMMAND not set");
        return;
    };
    let root = PathBuf::from(format!("/vfsi-smb-reconnect-{}", std::process::id()));
    let file = root.join("survives.bin");
    cleanup_test_tree(&root);
    fs.ensure_dir_impl(&root, 0o777).unwrap();
    fs.vwrite_impl(&borrow_writes(&[WriteOp::from_os_path(
        &file,
        VfOffset::At(0),
        b"after restart".to_vec(),
    )
    .with_creation()
    .with_truncate()]))
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                .map_err(vfsi_core::IndexedError::into_cause)
        })
        .unwrap();
    assert!(
        std::process::Command::new("sh")
            .arg("-c")
            .arg(restart)
            .status()
            .expect("run Samba restart command")
            .success()
    );

    let result = fs
        .vread_impl(&[ReadOp::from_os_path(&file, VfOffset::At(0), 64)])
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                .map_err(vfsi_core::IndexedError::into_cause)
        })
        .expect("path read should reconnect and re-establish the share");
    assert_eq!(result[0].data, b"after restart");
    assert_eq!(fs.stat_impl(&file).unwrap().size, 13);
    cleanup_test_tree(&root);
}

#[cfg(unix)]
#[test]
fn path_metadata_follows_symlinks_for_scalar_and_vector_requests() {
    let Some(mut fs) = connect() else { return };
    let Some(local_root) = require_local_root() else {
        return;
    };
    let root = PathBuf::from(format!("/vfsi-smb-follow-stat-{}", std::process::id()));
    let local = Path::new(&local_root).join(root.strip_prefix("/").unwrap());
    fs::create_dir_all(local.join("directory")).unwrap();
    fs::set_permissions(&local, fs::Permissions::from_mode(0o777)).unwrap();
    let contents = b"target contents, not the link";
    fs::write(local.join("file"), contents).unwrap();
    std::os::unix::fs::symlink("file", local.join("file-link")).unwrap();
    std::os::unix::fs::symlink("directory", local.join("dir-link")).unwrap();
    std::os::unix::fs::symlink("missing", local.join("dangling")).unwrap();

    let file = root.join("file-link");
    let dir = root.join("dir-link");
    assert_eq!(fs.stat_impl(&file).unwrap().size, contents.len() as u64);
    assert_eq!(fs.stat_impl(&dir).unwrap().ftype, VfType::Directory);
    let mut attrs = [file.as_path(), dir.as_path()].map(|path| VfAttrs {
        file: FileOperand::from_os_path(path),
        masks: AttrMask::SIZE | AttrMask::MODE,
        ..Default::default()
    });
    fs.vgetattrs_impl(&mut attrs).unwrap();
    assert_eq!(attrs[0].size, contents.len() as u64);
    assert_eq!(attrs[1].ftype, VfType::Directory);
    assert!(!fs.exists_impl(&root.join("dangling")).unwrap());
    assert_eq!(
        fs.stat_impl(&root.join("dangling")).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    attrs[1].file = FileOperand::from_os_path(&root.join("dangling"));
    let outcomes = fs.vgetattrs_impl(&mut attrs).unwrap();
    assert!(outcomes[0].is_ok());
    let error = outcomes[1].as_ref().unwrap_err();
    let _: &std::io::Error = error.cause();
    assert_eq!(error.cause().kind(), std::io::ErrorKind::NotFound);
    cleanup_test_tree(&root);
}

#[test]
fn ordered_paging_declines_unsupported_strict_fresh_directory_opens() {
    use vfsi_core::api::{ListDirOptions, VfsiExt};
    let Some(mut fs) = connect() else { return };
    let root = PathBuf::from(format!("/vfsi-strict-paging-{}", std::process::id()));
    fs.ensure_dir_impl(&root, 0o777).unwrap();
    let client = vfsi_sync::FsClient::new(fs);
    let error = client
        .walk_ordered(
            &root,
            ListDirOptions::new(),
            |_, _| std::cmp::Ordering::Equal,
            |_| false,
            |_, _| panic!("an unsupported directory open must not deliver a listing"),
        )
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    assert!(client.list(&root).unwrap().is_empty());
    client
        .into_inner()
        .ok()
        .unwrap()
        .unlink_impl(&root)
        .unwrap();
}

#[cfg(unix)]
#[test]
fn listing_walk_and_tree_copy_do_not_follow_directory_reparse_points() {
    let Some(mut fs) = connect() else { return };
    let Some(local_root) = require_local_root() else {
        return;
    };
    let root = PathBuf::from(format!("/vfsi-smb-reparse-{}", std::process::id()));
    let source = root.join("source");
    let local_root = Path::new(&local_root).join(root.strip_prefix("/").unwrap());
    let local_source = local_root.join("source");
    let local_outside = local_root.join("outside");
    fs::create_dir_all(&local_source).unwrap();
    fs::create_dir_all(&local_outside).unwrap();
    // Samba may force a different Unix user than the process creating fixtures.
    fs::set_permissions(&local_root, fs::Permissions::from_mode(0o777)).unwrap();
    fs::write(local_outside.join("secret"), b"outside source tree").unwrap();
    std::os::unix::fs::symlink("../outside", local_source.join("alias")).unwrap();

    std::os::unix::fs::symlink("source", local_root.join("root-alias")).unwrap();
    let through_alias = fs
        .listdir_impl(&root.join("root-alias"), AttrMask::MODE, 0, false)
        .expect("ordinary root symlinks retain their follow semantics");
    assert_eq!(through_alias.len(), 1);
    assert_eq!(through_alias[0].ftype, VfType::Symlink);

    let shallow = fs
        .listdir_impl(&source, AttrMask::MODE, 0, false)
        .expect("shallow listing should identify the directory reparse point");
    assert!(shallow.iter().any(|entry| {
        entry
            .file
            .path()
            .is_some_and(|path| path.ends_with("alias"))
            && entry.ftype == VfType::Symlink
    }));

    let walked = fs
        .walk_impl(&source, AttrMask::MODE, &mut |_, _| {})
        .expect("walk should stop at the directory reparse point");
    assert!(!walked.iter().flat_map(|dir| &dir.entries).any(|entry| {
        entry
            .file
            .path()
            .is_some_and(|path| path.ends_with("alias/secret"))
    }));

    let entries = fs
        .listdir_impl(&source, AttrMask::MODE, 0, true)
        .expect("recursive listing should identify the directory reparse point");
    assert!(entries.iter().any(|entry| {
        entry
            .file
            .path()
            .is_some_and(|path| path.ends_with("alias"))
            && entry.ftype == VfType::Symlink
    }));
    assert!(!entries.iter().any(|entry| {
        entry
            .file
            .path()
            .is_some_and(|path| path.ends_with("alias/secret"))
    }));

    let destination = root.join("copy");
    assert!(
        fs.copy_tree_impl(&source, &destination, false, false)
            .is_err()
    );
    assert!(!fs.exists_impl(&destination.join("alias/secret")).unwrap());

    // SMB cannot create symlinks, so requesting preservation must report the
    // unsupported operation instead of silently copying through the link.
    let preserve_destination = root.join("copy-preserving-links");
    let error = fs
        .copy_tree_impl(&source, &preserve_destination, true, false)
        .expect_err("requested symlink preservation must not be ignored");
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);

    // Isolate a regular-file link: ignoring `vsymlink=true` would silently
    // create a regular destination file containing the link target's bytes.
    let file_source = root.join("file-source");
    let local_file_source = local_root.join("file-source");
    fs::create_dir_all(&local_file_source).unwrap();
    std::os::unix::fs::symlink("../outside/secret", local_file_source.join("alias")).unwrap();
    let file_destination = root.join("file-copy-preserving-links");
    let error = fs
        .copy_tree_impl(&file_source, &file_destination, true, false)
        .expect_err("file-symlink preservation must not copy through silently");
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    assert!(!fs.exists_impl(&file_destination.join("alias")).unwrap());
    cleanup_test_tree(&root);
}

#[test]
fn remove_reparse_entries_without_deleting_their_targets() {
    let Some(mut fs) = connect() else { return };
    let Some(local_root) = require_local_root() else {
        return;
    };
    let root = PathBuf::from(format!("/vfsi-smb-remove-reparse-{}", std::process::id()));
    cleanup_test_tree(&root);
    let local_root = Path::new(&local_root).join(root.strip_prefix("/").unwrap());
    fs::create_dir_all(&local_root).unwrap();
    // Allow the server's forced Unix user to unlink entries in this owned fixture.
    fs::set_permissions(&local_root, fs::Permissions::from_mode(0o777)).unwrap();

    let target_file = local_root.join("target-file");
    let file_link = local_root.join("file-link");
    let ordinary_file = local_root.join("ordinary-file");
    let ordinary_directory = local_root.join("ordinary-directory");
    fs::write(&target_file, b"keep target").unwrap();
    fs::write(&ordinary_file, b"remove file").unwrap();
    fs::create_dir(&ordinary_directory).unwrap();
    std::os::unix::fs::symlink("target-file", &file_link).unwrap();

    let target_directory = local_root.join("target-directory");
    let directory_link = local_root.join("directory-link");
    fs::create_dir(&target_directory).unwrap();
    fs::write(target_directory.join("keep"), b"keep target directory").unwrap();
    std::os::unix::fs::symlink("target-directory", &directory_link).unwrap();

    let dangling_link = local_root.join("dangling-link");
    std::os::unix::fs::symlink("missing-target", &dangling_link).unwrap();
    let paths = [
        PathBuf::from(format!("{}/file-link", root.display())),
        PathBuf::from(format!("{}/directory-link", root.display())),
        PathBuf::from(format!("{}/dangling-link", root.display())),
        PathBuf::from(format!("{}/ordinary-file", root.display())),
        PathBuf::from(format!("{}/ordinary-directory", root.display())),
    ];
    {
        let remove_files = &paths
            .iter()
            .map(|path| FileOperand::from_os_path(path.as_path()))
            .collect::<Vec<_>>();
        vfsi_core::internal::collect_vec_result(fs.vremove_impl(remove_files), remove_files.len())
            .map(|_| ())
    }
    .expect("remove only the final reparse entries");

    assert_eq!(fs::read(target_file).unwrap(), b"keep target");
    assert_eq!(
        fs::read(target_directory.join("keep")).unwrap(),
        b"keep target directory"
    );
    assert_eq!(
        fs::symlink_metadata(ordinary_file).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(
        fs::symlink_metadata(ordinary_directory).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    for link in [file_link, directory_link, dangling_link] {
        assert_eq!(
            fs::symlink_metadata(link).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }
    cleanup_test_tree(&root);
}

#[test]
fn copy_options_reject_unsupported_symlink_preservation_before_lookup() {
    let Some(mut fs) = connect() else {
        return;
    };
    let options = vfsi_sync::CopyOptions::new().with_follow_source_symlinks(false);
    {
        let copy_pairs = &[];
        vfsi_core::internal::collect_vec_result(
            fs.vcopy_impl(copy_pairs, options),
            copy_pairs.len(),
        )
        .map(|_| ())
    }
    .unwrap();
    let error = {
        let copy_pairs = &[ExtentPair::new(
            "/missing-source",
            0,
            "/unused-destination",
            0,
            None,
        )];
        vfsi_core::internal::collect_vec_result(
            fs.vcopy_impl(copy_pairs, options),
            copy_pairs.len(),
        )
        .map(|_| ())
    }
    .unwrap_err();
    assert_eq!(error.cause().kind(), std::io::ErrorKind::Unsupported);
    assert_eq!(error.index(), None);
}

#[test]
fn client_extent_copy_rejects_forward_aliases_before_mutation() {
    let Some(mut backend) = connect() else { return };
    let Some(local_root) = require_local_root() else {
        return;
    };
    let root = PathBuf::from(format!("/vfsi-copy-alias-{}", std::process::id()));
    let local = Path::new(&local_root).join(root.strip_prefix("/").unwrap());
    backend.ensure_dir_impl(&root, 0o777).unwrap();
    let source = root.join("source");
    let alias = root.join("alias");
    let data: Vec<u8> = (0..(2 * 1024 * 1024 + 257))
        .map(|i| (i % 251) as u8)
        .collect();
    fs::write(local.join("source"), &data).unwrap();
    // The CI runner creates this local fixture, but Samba maps access to a
    // different user. Grant writes explicitly so the copy reaches the alias
    // check rather than failing CREATE with EACCES under the runner's umask.
    #[cfg(unix)]
    fs::set_permissions(local.join("source"), fs::Permissions::from_mode(0o666)).unwrap();
    fs::hard_link(local.join("source"), local.join("alias")).unwrap();
    for destination in [&source, &alias] {
        for length in [Some(data.len() as u64 - 1), None] {
            let result = {
                let copy_pairs = &[ExtentPair::from_os_paths(
                    &source,
                    0,
                    destination,
                    1,
                    length,
                )];
                vfsi_core::internal::collect_vec_result(
                    backend.vcopy_data_impl(copy_pairs),
                    copy_pairs.len(),
                )
                .map(|_| ())
            };
            let unchanged = fs::read(local.join("source")).unwrap() == data;
            assert!(unchanged, "copy overwrote unread source bytes");
            let error =
                result.expect_err("forward alias copy must not overwrite unread source bytes");
            assert_eq!(error.cause().kind(), std::io::ErrorKind::InvalidInput);
            assert_eq!(error.index(), Some(0));
            assert!(unchanged, "rejected copies must leave the source unchanged");
        }
    }
    cleanup_test_tree(&root);
}

#[test]
fn buffered_copy_checks_the_original_source_identity_after_rename() {
    let Some(mut backend) = connect() else {
        eprintln!("skipping SMB integration test: VFSI_SMB_SERVER/SHARE not set");
        return;
    };
    let root = PathBuf::from(format!("/vfsi-copy-snapshot-{}", std::process::id()));
    backend.ensure_dir_impl(&root, 0o777).unwrap();
    let path = root.join("source");
    let destination = root.join("moved");
    let source = FileOperand::from_os_path(&path);
    let moved = FileOperand::from_os_path(&destination);
    let write = |backend: &mut SmbVecFs, file: FileOperand, data: &[u8]| {
        let op = WriteOp::at(file, 0, data).with_creation().with_truncate();
        assert_eq!(
            backend.vwrite_impl(&[op.borrowed()]).unwrap()[0]
                .as_ref()
                .unwrap()
                .bytes_written,
            data.len(),
        );
    };
    write(&mut backend, source.clone(), b"snapshot");
    let mut identities = [None, None];
    let mut reads = backend
        .read_copy_sources(
            &[
                FileOperand::from_os_path(&root.join("missing")),
                source.clone(),
            ],
            ReadAllOptions::default(),
            &mut identities,
        )
        .unwrap();
    assert!(identities[0].is_none());
    assert!(reads[0].is_err());
    let data = reads.pop().unwrap().unwrap();
    assert_eq!(data, b"snapshot");

    vfsi_core::internal::collect_vec_result(
        backend.vrename_impl(&[(source.clone(), moved.clone())]),
        1,
    )
    .unwrap();
    write(&mut backend, source, b"new source");
    write(&mut backend, moved.clone(), b"new content on original file");

    let snapshot = (&data[..], identities[1].take().unwrap());
    assert_eq!(
        backend
            .copy_whole_file(&path, &destination, Some(snapshot))
            .unwrap(),
        None,
    );
    assert_eq!(
        backend
            .copy_whole_file(&destination, &destination, None)
            .unwrap(),
        None,
    );
    let read = backend
        .vread_all_impl(&[moved])
        .unwrap()
        .pop()
        .unwrap()
        .unwrap();
    assert_eq!(read, b"new content on original file");
    backend.unlink_impl(&destination).unwrap();
    backend.unlink_impl(&path).unwrap();
    backend.unlink_impl(&root).unwrap();
}

#[test]
fn client_extent_copy_preserves_safe_shifted_ranges() {
    let Some(mut backend) = connect() else { return };
    let root = PathBuf::from(format!("/vfsi-copy-safe-{}", std::process::id()));
    backend.ensure_dir_impl(&root, 0o777).unwrap();
    let source = root.join("source");
    let other = root.join("other");
    for (src, dst, length, separate, expected) in [
        (4, 0, None, false, b"456789".as_slice()),
        (8, 10, Some(10), false, b"012345678989".as_slice()),
        (0, 2, Some(6), true, b"\x00\x00012345".as_slice()),
        (0, 0, None, false, b"0123456789".as_slice()),
    ] {
        backend
            .vwrite_impl(&borrow_writes(&[vfsi_sync::WriteOp::from_os_path(
                &source,
                VfOffset::At(0),
                b"0123456789".to_vec(),
            )
            .with_creation()
            .with_truncate()]))
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        let destination = if separate { &other } else { &source };
        {
            let copy_pairs = &[ExtentPair::from_os_paths(
                &source,
                src,
                destination,
                dst,
                length,
            )];
            vfsi_core::internal::collect_vec_result(
                backend.vcopy_data_impl(copy_pairs),
                copy_pairs.len(),
            )
            .map(|_| ())
        }
        .unwrap_or_else(|error| {
            panic!("copy {src} -> {dst}, {length:?}, separate={separate}: {error:?}")
        });
        assert_eq!(
            backend
                .vread_all_impl(&[FileOperand::from_os_path(destination)])
                .and_then(|outcomes| {
                    let count = outcomes.len();
                    vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                        .map_err(vfsi_core::IndexedError::into_cause)
                })
                .unwrap()[0],
            expected
        );
    }
    cleanup_test_tree(&root);
}

#[test]
fn shared_pruning_contract_on_smb() {
    if vfsi_sync::test_support::supervise_with_deadline("shared_pruning_contract_on_smb") {
        return;
    }
    let Some(backend) = connect() else { return };
    let base = format!("/pruning-contract-{}", std::process::id());
    let fs = FsClient::new(backend);
    common::run_pruning_suite(&fs, &fs, &base, false);
    cleanup_test_tree(Path::new(&base));
}

#[test]
fn positioned_descriptor_io_preserves_cursor_and_cursor_io_advances() {
    let Some(mut fs) = connect() else { return };
    let root = PathBuf::from(format!(
        "/vfsi-smb-positioned-cursor-{}",
        std::process::id()
    ));
    fs.create_dir_impl(&root, 0o777).unwrap();
    let path = root.join("file");
    let fd = fs
        .open_raw_impl(&path, libc::O_CREAT | libc::O_EXCL | libc::O_RDWR, 0o666)
        .unwrap();
    let operation = (|| -> IoResult<()> {
        fs.vwrite_impl(&[WriteOp::new(&fd, VfOffset::At(0), b"abcdef".as_slice())])
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })?;
        fs.seek_raw_impl(&fd, 1, SeekFrom::Set)?;
        let read = fs
            .vread_impl(&[ReadOp::at(fd.clone(), 4, 1)])
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })?;
        assert_eq!(read[0].data, b"e");
        assert_eq!(fs.seek_raw_impl(&fd, 0, SeekFrom::Cur)?, 1);
        fs.vwrite_impl(&[WriteOp::new(&fd, VfOffset::At(4), b"X".as_slice())])
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })?;
        assert_eq!(fs.seek_raw_impl(&fd, 0, SeekFrom::Cur)?, 1);
        let read = fs
            .vread_impl(&[ReadOp::new(fd.clone(), VfOffset::Cur, 1)])
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })?;
        assert_eq!(read[0].data, b"b");
        assert_eq!(fs.seek_raw_impl(&fd, 0, SeekFrom::Cur)?, 2);
        fs.vwrite_impl(&[WriteOp::new(&fd, VfOffset::Cur, b"Y".as_slice())])
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })?;
        assert_eq!(fs.seek_raw_impl(&fd, 0, SeekFrom::Cur)?, 3);
        let end = fs
            .vwrite_impl(&[WriteOp::new(&fd, VfOffset::End, b"!".as_slice())])?
            .pop()
            .unwrap()
            .unwrap();
        assert_eq!(end.offset, 6);
        assert_eq!(fs.seek_raw_impl(&fd, 0, SeekFrom::Cur)?, 3);
        let append = fs.open_raw_impl(&path, libc::O_RDWR | libc::O_APPEND, 0o666)?;
        fs.seek_raw_impl(&append, 1, SeekFrom::Set)?;
        let out = fs
            .vwrite_impl(&[WriteOp::at(&append, 0, b"?".as_slice())])?
            .pop()
            .unwrap()
            .unwrap();
        assert_eq!(out.offset, 7);
        assert_eq!(fs.seek_raw_impl(&append, 0, SeekFrom::Cur)?, 1);
        fs.close_impl(&append)?;
        Ok(())
    })();
    let close = fs.close_impl(&fd);
    cleanup_test_tree(&root);
    operation.unwrap();
    close.unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn ordinary_descriptor_writes_skip_size_queries_but_end_and_append_require_them() {
    let Some(mut fs) = connect() else { return };
    let root = PathBuf::from(format!("/vfsi-smb-lazy-size-{}", std::process::id()));
    fs.create_dir_impl(&root, 0o777).unwrap();
    let path = root.join("file");
    let fd = fs
        .open_raw_impl(&path, libc::O_CREAT | libc::O_EXCL | libc::O_RDWR, 0o666)
        .unwrap();
    let operation = (|| -> IoResult<()> {
        fs.vwrite_impl(&[WriteOp::new(&fd, VfOffset::At(0), b"abcdef".as_slice())])
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })?;
        fs.seek_raw_impl(&fd, 1, SeekFrom::Set)?;
        let query = Arc::new(FaultScript::one(
            OpenFaultPoint::BeforeSizeQuery,
            std::io::Error::from_raw_os_error(libc::EIO),
        ));
        fs.set_fault_injector(query.clone());
        fs.vwrite_impl(&[WriteOp::new(&fd, VfOffset::At(4), b"X".as_slice())])
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })?;
        assert_eq!(fs.seek_raw_impl(&fd, 0, SeekFrom::Cur)?, 1);
        fs.vwrite_impl(&[WriteOp::new(&fd, VfOffset::Cur, b"Y".as_slice())])
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })?;
        assert_eq!(fs.seek_raw_impl(&fd, 0, SeekFrom::Cur)?, 2);
        assert!(!query.is_consumed(), "ordinary writes issue no size query");
        let error = fs
            .vwrite_impl(&[WriteOp::new(&fd, VfOffset::End, b"!".as_slice())])
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap_err();
        assert_eq!(test_native_code(&(error)), libc::EIO as u32);
        assert!(
            query.is_consumed(),
            "EOF-relative writes still query fresh size"
        );
        let append = fs.open_raw_impl(&path, libc::O_RDWR | libc::O_APPEND, 0o666)?;
        let query = Arc::new(FaultScript::one(
            OpenFaultPoint::BeforeSizeQuery,
            std::io::Error::from_raw_os_error(libc::EIO),
        ));
        fs.set_fault_injector(query.clone());
        let error = fs
            .vwrite_impl(&[WriteOp::new(
                &append,
                VfOffset::At(u64::MAX),
                b"!".as_slice(),
            )])
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap_err();
        assert_eq!(test_native_code(&(error)), libc::EIO as u32);
        assert!(query.is_consumed(), "append writes still query fresh size");
        fs.vwrite_impl(&[WriteOp::new(
            &append,
            VfOffset::At(u64::MAX),
            b"Z".as_slice(),
        )])
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                .map_err(vfsi_core::IndexedError::into_cause)
        })?;
        // Positioned writes append data but preserve the descriptor cursor.
        assert_eq!(fs.seek_raw_impl(&append, 0, SeekFrom::Cur)?, 6);
        fs.close_impl(&append)?;
        let data = fs
            .vread_impl(&[ReadOp::at(fd.clone(), 0, 8)])
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })?;
        assert_eq!(data[0].data, b"aYcdXfZ");
        Ok(())
    })();
    let close = fs.close_impl(&fd);
    cleanup_test_tree(&root);
    operation.unwrap();
    close.unwrap();
}

#[cfg(unix)]
#[test]
fn public_directory_pages_distinguish_preflight_rejections_from_server_errors() {
    use std::num::NonZeroUsize;
    use std::os::unix::ffi::OsStrExt;
    use vfsi_core::FailureState;
    use vfsi_core::api::{ListDirOptions, Vfsi};

    let Some(mut backend) = connect() else { return };
    let root = PathBuf::from(format!("/vfsi-smb-page-admission-{}", std::process::id()));
    backend.ensure_dir_impl(&root, 0o777).unwrap();
    let fs = FsClient::new(backend);
    let one = NonZeroUsize::MIN;
    let strict = fs
        .vlist_pages_each(
            &[root.as_path()],
            vec![None],
            ListDirOptions::new()
                .with_allow_symlink_components(false)
                .with_page_size(one),
        )
        .unwrap();
    let strict_error = strict[0].as_ref().expect_err("strict SMB open rejected");
    let invalid = Path::new(std::ffi::OsStr::from_bytes(b"/invalid-\xff"));
    let missing = root.join("missing");
    let results = fs
        .vlist_pages_each(
            &[invalid, missing.as_path(), root.as_path()],
            vec![None, None, None],
            ListDirOptions::new().with_page_size(one),
        )
        .unwrap();
    assert_eq!(results.len(), 3);
    let invalid_error = results[0].as_ref().expect_err("invalid path rejected");
    let missing_error = results[1].as_ref().expect_err("missing directory");
    assert_eq!(strict_error.state(), FailureState::NotAttempted);
    assert_eq!(strict_error.cause().kind(), std::io::ErrorKind::Unsupported);
    assert_eq!(invalid_error.state(), FailureState::NotAttempted);
    assert_eq!(
        vfsi_core::native_status(invalid_error.cause()),
        Some(vfsi_core::StatusCode::Errno(libc::EILSEQ as u32))
    );
    assert_eq!(missing_error.state(), FailureState::Failed);
    assert_eq!(missing_error.cause().kind(), std::io::ErrorKind::NotFound);
    assert_eq!(results[2].as_ref().unwrap().listing.path, root);
    drop(results);
    cleanup_test_tree(&root);
}

#[test]
fn public_directory_pages_preserve_relative_paths_across_continuations() {
    use std::num::NonZeroUsize;
    use vfsi_core::api::{ListDirOptions, Vfsi};

    let Some(mut backend) = connect() else { return };
    let root = PathBuf::from(format!("/vfsi-smb-relative-pages-{}", std::process::id()));
    let source = root.join("source");
    backend.ensure_dir_impl(&source, 0o777).unwrap();
    backend.chdir(&root).unwrap();
    let fs = FsClient::new(backend);
    for name in ["a", "b", "c"] {
        fs.write(source.join(name), b"x").unwrap();
    }
    for parent in [Path::new("source"), Path::new("source/../source")] {
        let mut names = Vec::new();
        let mut next = None;
        loop {
            let page = fs
                .vlist_pages_each(
                    &[parent],
                    vec![next],
                    ListDirOptions::new().with_page_size(NonZeroUsize::new(1).unwrap()),
                )
                .unwrap()
                .pop()
                .unwrap()
                .unwrap();
            assert_eq!(page.listing.path, parent);
            assert!(page.listing.entries.len() <= 1);
            for entry in page.listing.entries {
                assert_eq!(entry.path().parent(), Some(parent));
                names.push(entry.file_name().unwrap().to_os_string());
            }
            next = page.continuation;
            if next.is_none() {
                break;
            }
        }
        names.sort();
        assert_eq!(names, ["a", "b", "c"]);
    }
    let mut backend = fs.into_inner().ok().unwrap();
    for name in ["a", "b", "c"] {
        backend.unlink_impl(&source.join(name)).unwrap();
    }
    backend.unlink_impl(&source).unwrap();
    backend.unlink_impl(&root).unwrap();
}

#[test]
fn directory_pages_remain_bounded_and_retain_the_opened_directory_after_rename() {
    let Some(mut backend) = connect() else { return };
    let Some(local_root) = require_local_root() else {
        return;
    };
    let root = PathBuf::from(format!("/vfsi-smb-directory-pages-{}", std::process::id()));
    let source = root.join("source");
    let moved = root.join("moved");
    let local = Path::new(&local_root).join(root.strip_prefix("/").unwrap());
    fs::create_dir_all(local.join("source")).unwrap();
    // Samba's forced user may differ from the local fixture creator.
    fs::set_permissions(&local, fs::Permissions::from_mode(0o777)).unwrap();
    for index in 0..600 {
        fs::write(
            local.join(format!("source/file-{index:04}-{}", "x".repeat(96))),
            b"x",
        )
        .unwrap();
    }
    let (first, mut cursor) = backend
        .listdir_page_impl(
            &source,
            AttrMask::MODE | AttrMask::SIZE,
            None,
            7,
            usize::MAX,
            true,
        )
        .unwrap();
    assert_eq!(first.len(), 7);
    assert!(cursor.is_some());
    {
        let rename_pairs = &[(
            FileOperand::from_os_path(&source),
            FileOperand::from_os_path(&moved),
        )];
        vfsi_core::internal::collect_vec_result(
            backend.vrename_impl(rename_pairs),
            rename_pairs.len(),
        )
        .map(|_| ())
    }
    .unwrap();
    let mut names = std::collections::HashSet::new();
    for entry in first {
        names.insert(
            entry
                .file
                .path()
                .unwrap()
                .file_name()
                .unwrap()
                .to_os_string(),
        );
    }
    while cursor.is_some() {
        let (page, next) = backend
            .listdir_page_impl(
                &source,
                AttrMask::MODE | AttrMask::SIZE,
                cursor,
                7,
                usize::MAX,
                true,
            )
            .unwrap();
        assert!(page.len() <= 7);
        for entry in page {
            assert_eq!(entry.file.path().unwrap().parent(), Some(source.as_path()));
            assert!(
                names.insert(
                    entry
                        .file
                        .path()
                        .unwrap()
                        .file_name()
                        .unwrap()
                        .to_os_string()
                ),
                "continuation repeated a name"
            );
        }
        cursor = next;
    }
    assert_eq!(names.len(), 600);
    cleanup_test_tree(&root);
}

#[test]
fn directory_continuations_classify_original_children_after_rename_and_replacement() {
    let Some(mut backend) = connect() else { return };
    let Some(local_root) = require_local_root() else {
        return;
    };
    let root = PathBuf::from(format!("/vfsi-smb-renamed-children-{}", std::process::id()));
    let local = Path::new(&local_root).join(root.strip_prefix("/").unwrap());
    for name in ["one", "two", "three"] {
        fs::create_dir_all(local.join("source").join(name)).unwrap();
    }
    for alias in ["alias", "other-alias"] {
        std::os::unix::fs::symlink("one", local.join("source").join(alias)).unwrap();
    }
    // Renaming source requires write permission on its parent for the SMB user.
    fs::set_permissions(&local, fs::Permissions::from_mode(0o777)).unwrap();
    let source = root.join("source");
    let (first, mut cursor) = backend
        .listdir_page_impl(&source, AttrMask::MODE, None, 1, usize::MAX, true)
        .unwrap();
    assert_eq!(first.len(), 1);
    assert!(cursor.is_some());
    // Rename on the server, then replace the old spelling with misleading
    // children. The original cursor must not inspect the replacement tree.
    {
        let rename_pairs = &[(
            FileOperand::from_os_path(&source),
            FileOperand::from_os_path(&root.join("moved")),
        )];
        vfsi_core::internal::collect_vec_result(
            backend.vrename_impl(rename_pairs),
            rename_pairs.len(),
        )
        .map(|_| ())
    }
    .unwrap();
    fs::create_dir(local.join("source")).unwrap();
    for name in ["one", "two", "three", "alias", "other-alias"] {
        fs::write(local.join("source").join(name), b"replacement").unwrap();
    }
    let mut entries = first;
    let result = (|| {
        while cursor.is_some() {
            let (page, next) = backend.listdir_page_impl(
                &source,
                AttrMask::MODE,
                cursor.take(),
                1,
                usize::MAX,
                true,
            )?;
            assert!(page.len() <= 1);
            entries.extend(page);
            cursor = next;
        }
        Ok::<_, std::io::Error>(())
    })();
    drop(cursor);
    cleanup_test_tree(&root);
    let observed: std::collections::BTreeMap<_, _> = entries
        .into_iter()
        .map(|entry| {
            assert_eq!(entry.file.path().unwrap().parent(), Some(source.as_path()));
            (
                entry
                    .file
                    .path()
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_os_string(),
                entry.ftype,
            )
        })
        .collect();
    let expected: std::collections::BTreeMap<_, _> = [
        ("one", VfType::Directory),
        ("two", VfType::Directory),
        ("three", VfType::Directory),
        ("alias", VfType::Symlink),
        ("other-alias", VfType::Symlink),
    ]
    .into_iter()
    .map(|(name, kind)| (std::ffi::OsString::from(name), kind))
    .collect();
    // Every delivered entry must describe the original tree, even when a
    // server cannot resolve the retained handle's current pathname.
    for (name, kind) in &observed {
        assert_eq!(Some(kind), expected.get(name), "unexpected child {name:?}");
    }
    match result {
        Ok(()) => assert_eq!(observed, expected),
        // A server may reject normalized-name queries or retain the old name
        // even after an SMB rename. The documented fallback is ESTALE, never
        // silently probing the replacement directory.
        Err(error) => assert_eq!(test_native_code(&(error)), libc::ESTALE as u32),
    }
}

#[test]
fn directory_continuation_rejects_a_stale_probe_path_after_external_rename() {
    let Some(mut backend) = connect() else { return };
    let Some(local_root) = require_local_root() else {
        return;
    };
    let root = PathBuf::from(format!("/vfsi-smb-stale-probes-{}", std::process::id()));
    let local = Path::new(&local_root).join(root.strip_prefix("/").unwrap());
    for child in ["one", "two", "three"] {
        fs::create_dir_all(local.join("source").join(child)).unwrap();
    }
    let source = root.join("source");
    let (_, cursor) = backend
        .listdir_page_impl(&source, AttrMask::MODE, None, 1, usize::MAX, true)
        .unwrap();
    assert!(cursor.is_some());
    fs::rename(local.join("source"), local.join("moved")).unwrap();
    fs::create_dir(local.join("source")).unwrap();
    for child in ["one", "two", "three"] {
        std::os::unix::fs::symlink("../moved/one", local.join("source").join(child)).unwrap();
    }
    let result = backend.listdir_page_impl(&source, AttrMask::MODE, cursor, 8, usize::MAX, true);
    cleanup_test_tree(&root);
    match result {
        // Servers that update handle names after an out-of-band rename can
        // continue correctly. Samba may retain the stale name instead.
        Ok((entries, _)) => {
            assert_eq!(entries.len(), 2);
            assert!(entries.iter().all(|entry| entry.ftype == VfType::Directory));
        }
        Err(error) => assert_eq!(test_native_code(&(error)), libc::ESTALE as u32),
    }
}

#[test]
fn metadata_outcomes_preserve_independent_siblings_and_no_follow_rejection() {
    let Some(mut backend) = connect() else { return };
    let root = PathBuf::from(format!(
        "/vfsi-smb-metadata-outcomes-{}",
        std::process::id()
    ));
    cleanup_test_tree(&root);
    backend.create_dir_impl(&root, 0o777).unwrap();
    let one = root.join("one");
    let two = root.join("two");
    let missing = root.join("missing");
    let writes = [
        WriteOp::from_os_path(&one, VfOffset::At(0), b"one".to_vec()).with_creation(),
        WriteOp::from_os_path(&two, VfOffset::At(0), b"second".to_vec()).with_creation(),
    ];
    backend
        .vwrite_impl(&borrow_writes(&writes))
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                .map_err(vfsi_core::IndexedError::into_cause)
        })
        .unwrap();
    let mut attrs = [&one, &missing, &two].map(|path| VfAttrs {
        file: FileOperand::from_os_path(path),
        masks: AttrMask::SIZE,
        ..Default::default()
    });
    let outcomes = backend.vgetattrs_impl(&mut attrs).unwrap();
    assert_eq!(outcomes.len(), 3);
    assert!(outcomes[0].is_ok());
    assert!(outcomes[2].is_ok());
    assert_eq!(attrs[0].size, 3);
    assert_eq!(attrs[2].size, 6);
    assert_eq!(
        outcomes[1].as_ref().unwrap_err().state(),
        vfsi_core::FailureState::Failed
    );
    assert_eq!(
        outcomes[1].as_ref().unwrap_err().cause().kind(),
        std::io::ErrorKind::NotFound
    );
    let fs = FsClient::new(backend);
    let options = vfsi_core::api::AttrsOptions::new().with_fields(AttrMask::SIZE);
    let outcomes = fs.vattrs_each(&[&one, &missing, &two], options).unwrap();
    assert_eq!(outcomes[0].as_ref().unwrap().len(), Some(3));
    assert_eq!(outcomes[2].as_ref().unwrap().len(), Some(6));
    assert!(outcomes[1].is_err());
    let outcomes = fs
        .vattrs_each(&[&one, &two], options.with_follow_final_symlink(false))
        .unwrap();
    for outcome in outcomes {
        let error = outcome.unwrap_err();
        assert_eq!(error.state(), vfsi_core::FailureState::NotAttempted);
        assert_eq!(error.cause().kind(), std::io::ErrorKind::Unsupported);
    }
    drop(fs);
    cleanup_test_tree(&root);
}

#[test]
fn public_mixed_read_outcomes_preserve_smb_siblings() {
    let Some(first) = connect() else { return };
    let Some(second) = connect() else { return };
    let client = FsClient::new(first);
    let other = FsClient::new(second);
    let root = PathBuf::from(format!("/vfsi-public-reads-{}", std::process::id()));
    cleanup_test_tree(&root);
    client.mkdir(&root).unwrap();
    common::public_read_outcomes(&client, &other, root.to_str().unwrap());
    cleanup_test_tree(&root);
}

#[test]
fn public_sync_outcomes_preserve_smb_siblings() {
    let Some(first) = connect() else { return };
    let Some(second) = connect() else { return };
    let client = FsClient::new(first);
    let other = FsClient::new(second);
    let root = PathBuf::from(format!("/vfsi-public-sync-{}", std::process::id()));
    cleanup_test_tree(&root);
    client.mkdir(&root).unwrap();
    common::public_sync_outcomes(&client, &other, root.to_str().unwrap());
    cleanup_test_tree(&root);
}

#[test]
fn public_close_outcomes_preserve_smb_siblings() {
    let Some(first) = connect() else { return };
    let Some(second) = connect() else { return };
    let client = FsClient::new(first);
    let other = FsClient::new(second);
    let root = PathBuf::from(format!("/vfsi-public-close-{}", std::process::id()));
    cleanup_test_tree(&root);
    client.mkdir(&root).unwrap();
    common::public_close_outcomes(&client, &other, root.to_str().unwrap());
    cleanup_test_tree(&root);
}

#[test]
fn native_write_hook_preserves_independent_smb_outcomes() {
    let Some(mut backend) = connect() else { return };
    let root = PathBuf::from(format!(
        "/vfsi-native-write-outcomes-{}",
        std::process::id()
    ));
    cleanup_test_tree(&root);
    let missing = vfsi_core::FileOperand::from_os_path(&root.join("missing"));
    let result = backend
        .vwrite_impl(&[vfsi_core::WriteOp::new(
            &missing,
            vfsi_core::VfOffset::End,
            b"x".as_slice(),
        )])
        .unwrap();
    assert_eq!(
        result[0].as_ref().unwrap_err().state(),
        vfsi_core::FailureState::Failed
    );
    common::write_vector_outcomes(&mut backend, &root, vfsi_sync::FailureState::NotAttempted);
    cleanup_test_tree(&root);
}

#[test]
fn public_write_outcomes_preserve_smb_siblings() {
    let Some(first) = connect() else { return };
    let Some(second) = connect() else { return };
    let fs = FsClient::new(first);
    let other = FsClient::new(second);
    let root = PathBuf::from(format!("/vfsi-public-writes-{}", std::process::id()));
    cleanup_test_tree(&root);
    fs.mkdir(&root).unwrap();
    common::public_write_outcomes(
        &fs,
        &other,
        root.to_str().unwrap(),
        vfsi_core::FailureState::NotAttempted,
    );
    cleanup_test_tree(&root);
}

#[test]
fn path_only_mutations_reject_open_descriptors_per_input() {
    let Some(mut fs) = connect() else { return };
    let root = PathBuf::from(format!("/vfsi-descriptor-mutations-{}", std::process::id()));
    fs.mkdir_raw_impl(&root, 0o777).unwrap();
    let original = root.join("original");
    let invalid_rename = root.join("invalid-rename");
    let ordinary = root.join("ordinary");
    let renamed = root.join("renamed");
    let directory = root.join("directory");
    let retained = fs
        .open_raw_impl(
            &original,
            libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
            0o666,
        )
        .unwrap();
    let sibling = fs
        .open_raw_impl(
            &ordinary,
            libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
            0o666,
        )
        .unwrap();
    fs.close_impl(&sibling).unwrap();

    let mkdir = fs
        .vmkdir_impl(
            &[retained.clone(), FileOperand::from_os_path(&directory)].map(|file| VfAttrs {
                file,
                masks: AttrMask::MODE,
                mode: 0o777,
                ..Default::default()
            }),
        )
        .unwrap();
    let rename = fs
        .vrename_impl(&[
            (retained.clone(), FileOperand::from_os_path(&invalid_rename)),
            (
                FileOperand::from_os_path(&ordinary),
                FileOperand::from_os_path(&renamed),
            ),
        ])
        .unwrap();
    let remove = fs
        .vremove_impl(&[retained.clone(), FileOperand::from_os_path(&renamed)])
        .unwrap();

    fs.close_impl(&retained).unwrap();
    let original_exists = fs.exists_impl(&original).unwrap();
    let invalid_rename_exists = fs.exists_impl(&invalid_rename).unwrap();
    let directory_exists = fs.exists_impl(&directory).unwrap();
    let sibling_removed = !fs.exists_impl(&ordinary).unwrap() && !fs.exists_impl(&renamed).unwrap();
    cleanup_test_tree(&root);

    for (operation, results) in [("mkdir", mkdir), ("rename", rename), ("remove", remove)] {
        assert_eq!(results.len(), 2);
        let error = results[0].as_ref().expect_err(operation);
        assert_eq!(error.state(), FailureState::NotAttempted, "{operation}");
        assert_eq!(
            error.cause().kind(),
            std::io::ErrorKind::InvalidInput,
            "{operation}"
        );
        assert!(results[1].is_ok(), "{operation}: {:?}", results[1]);
    }
    assert!(original_exists && !invalid_rename_exists);
    assert!(directory_exists && sibling_removed);
}

#[test]
fn directory_vector_preserves_healthy_inputs_around_mode_and_creation_failures() {
    let Some(mut fs) = connect() else { return };
    let root = PathBuf::from(format!("/vfsi-mkdir-results-{}", std::process::id()));
    fs.mkdir_raw_impl(&root, 0o777).unwrap();
    let paths: Vec<_> = ["first", "unsupported", "existing", "last"]
        .iter()
        .map(|name| root.join(name))
        .collect();
    fs.mkdir_raw_impl(&paths[2], 0o777).unwrap();
    let dirs: Vec<_> = paths
        .iter()
        .enumerate()
        .map(|(index, path)| VfAttrs {
            file: FileOperand::from_os_path(path),
            masks: AttrMask::MODE,
            mode: if index == 1 { 0o700 } else { 0o777 },
            ..Default::default()
        })
        .collect();
    let results = fs.vmkdir_impl(&dirs).unwrap();
    assert_eq!(results.len(), dirs.len());
    assert!(results[0].is_ok() && results[3].is_ok());
    let unsupported = results[1].as_ref().unwrap_err();
    assert_eq!(unsupported.state(), vfsi_sync::FailureState::NotAttempted);
    assert_eq!(unsupported.cause().kind(), std::io::ErrorKind::Unsupported);
    let _: &std::io::Error = unsupported.cause();
    let collision = results[2].as_ref().unwrap_err();
    assert_eq!(collision.state(), vfsi_sync::FailureState::Failed);
    assert_eq!(collision.cause().kind(), std::io::ErrorKind::AlreadyExists);
    let _: &std::io::Error = collision.cause();
    assert!(!fs.exists_impl(&paths[1]).unwrap());
    assert!(fs.exists_impl(&paths[0]).unwrap() && fs.exists_impl(&paths[3]).unwrap());
    cleanup_test_tree(&root);
}

#[test]
fn copy_results_keep_healthy_siblings_for_client_and_server_strategies() {
    let Some(mut backend) = connect() else {
        return;
    };
    let root = PathBuf::from(format!("/vfsi-copy-results-{}", std::process::id()));
    backend.ensure_dir_impl(&root, 0o777).unwrap();
    let first = root.join("first");
    let last = root.join("last");
    for (path, data) in [(&first, b"first".as_slice()), (&last, b"last".as_slice())] {
        let file = backend
            .open_raw_impl(path, libc::O_CREAT | libc::O_TRUNC | libc::O_RDWR, 0o666)
            .unwrap();
        backend.write_raw_impl(&file, 0, data).unwrap();
        backend.close_impl(&file).unwrap();
    }
    for server in [false, true] {
        let destinations: Vec<_> = (0..3)
            .map(|index| root.join(format!("dst-{server}-{index}")))
            .collect();
        let missing = root.join("missing");
        let pairs: Vec<_> = [&first, &missing, &last]
            .into_iter()
            .zip(&destinations)
            .map(|(source, destination)| ExtentPair::from_os_paths(source, 0, destination, 0, None))
            .collect();
        let results = if server {
            backend.vcopy_impl(&pairs, CopyOptions::new())
        } else {
            backend.vcopy_data_impl(&pairs)
        }
        .unwrap();
        assert_eq!(results.len(), 3);
        assert!(results[0].is_ok() && results[2].is_ok());
        let error = results[1].as_ref().unwrap_err();
        assert_eq!(error.state(), vfsi_core::FailureState::Failed);
        assert_eq!(error.cause().kind(), std::io::ErrorKind::NotFound);
        let _: &std::io::Error = error.cause();
        let read = backend
            .vread_all_impl(
                &destinations
                    .iter()
                    .map(|path| FileOperand::from_os_path(path))
                    .collect::<Vec<_>>(),
            )
            .unwrap();
        assert_eq!(read[0].as_ref().unwrap(), b"first");
        assert!(read[1].is_err());
        assert_eq!(read[2].as_ref().unwrap(), b"last");
    }
    cleanup_test_tree(&root);
}

#[test]
fn copy_range_overflow_leaves_missing_destination_and_keeps_healthy_sibling() {
    let Some(mut backend) = connect() else {
        return;
    };
    let root = PathBuf::from(format!("/vfsi-copy-overflow-{}", std::process::id()));
    backend.ensure_dir_impl(&root, 0o777).unwrap();
    let source = root.join("source");
    let file = backend
        .open_raw_impl(&source, libc::O_CREAT | libc::O_WRONLY, 0o666)
        .unwrap();
    backend.write_raw_impl(&file, 0, b"ab").unwrap();
    backend.close_impl(&file).unwrap();

    let mut observations = Vec::new();
    for server in [false, true] {
        let invalid = root.join(format!("invalid-{server}"));
        let signed_overflow = root.join(format!("signed-overflow-{server}"));
        let valid = root.join(format!("valid-{server}"));
        let pairs = [
            ExtentPair::from_os_paths(&source, 0, &invalid, u64::MAX, Some(1)),
            ExtentPair::from_os_paths(&source, 0, &signed_overflow, i64::MAX as u64 + 1, Some(0)),
            ExtentPair::from_os_paths(&source, 1, &valid, 1, Some(u64::MAX)),
        ];
        let results = if server {
            backend.vcopy_impl(&pairs, CopyOptions::new())
        } else {
            backend.vcopy_data_impl(&pairs)
        }
        .unwrap();
        let exists = backend.exists_impl(&invalid).unwrap()
            || backend.exists_impl(&signed_overflow).unwrap();
        let read = backend
            .vread_all_impl(&[FileOperand::from_os_path(&valid)])
            .unwrap()
            .remove(0);
        observations.push((results, exists, read));
    }
    cleanup_test_tree(&root);
    for (results, exists, read) in observations {
        for result in &results[..2] {
            assert_eq!(
                result.as_ref().unwrap_err().cause().raw_os_error(),
                Some(libc::EOVERFLOW)
            );
        }
        assert!(!exists, "overflow must not create the destination");
        assert!(results[2].is_ok(), "{:?}", results[2]);
        assert_eq!(read.unwrap(), b"\0b");
    }
}

#[test]
fn native_page_vectors_keep_siblings_and_pinned_directory_cursors() {
    let Some(mut backend) = connect() else {
        return;
    };
    let Some(local_root) = require_local_root() else {
        return;
    };
    let root = PathBuf::from(format!("/vfsi-smb-page-results-{}", std::process::id()));
    let local = Path::new(&local_root).join(root.strip_prefix("/").unwrap());
    fs::create_dir_all(&local).unwrap();
    fs::set_permissions(&local, fs::Permissions::from_mode(0o777)).unwrap();
    for name in ["first", "last"] {
        fs::create_dir(local.join(name)).unwrap();
        for index in 0..3 {
            fs::write(local.join(name).join(format!("f{index}")), b"data").unwrap();
        }
    }
    let first = root.join("first");
    let missing = root.join("missing");
    let last = root.join("last");
    let dirs = [first.as_path(), missing.as_path(), last.as_path()];
    let pages = backend
        .vlistdir_pages_impl(&dirs, AttrMask::MODE, vec![None, None, None], 1, 10, true)
        .unwrap();
    assert_eq!(pages.len(), 3);
    let mut pages = pages.into_iter();
    let (_, first_cursor, _) = pages.next().unwrap().unwrap();
    let error = pages.next().unwrap().err().expect("missing directory");
    assert_eq!(error.cause().kind(), std::io::ErrorKind::NotFound);
    let _: &std::io::Error = error.cause();
    let (_, last_cursor, _) = pages.next().unwrap().unwrap();
    let moved = root.join("moved");
    vfsi_core::internal::collect_vec_result(
        backend.vrename_impl(&[(
            FileOperand::from_os_path(&first),
            FileOperand::from_os_path(&moved),
        )]),
        1,
    )
    .unwrap();
    fs::create_dir(local.join("first")).unwrap();
    fs::write(local.join("first/keep"), b"replacement").unwrap();
    let pages = backend
        .vlistdir_pages_impl(
            &dirs,
            AttrMask::MODE,
            vec![first_cursor, Some(DirPageCursor::new(())), last_cursor],
            1,
            10,
            false,
        )
        .unwrap();
    assert_eq!(pages.len(), 3);
    for index in [0, 2] {
        let (entries, _, _) = pages[index].as_ref().unwrap();
        assert_eq!(entries.len(), 1);
        assert_ne!(entries[0].file.path().unwrap().file_name().unwrap(), "keep");
    }
    assert_eq!(
        pages[1]
            .as_ref()
            .err()
            .expect("invalid cursor")
            .cause()
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
    assert_eq!(fs::read(local.join("first/keep")).unwrap(), b"replacement");
    drop(pages);
    cleanup_test_tree(&root);
}

#[test]
fn public_directory_outcomes_keep_siblings_and_borrowed_cursors() {
    let Some(backend) = connect() else {
        return;
    };
    let Some(other) = connect() else {
        return;
    };
    let root = format!("/vfsi-smb-public-directory-results-{}", std::process::id());
    let fs = FsClient::new(backend);
    let other = FsClient::new(other);
    vfsi_sync::test_support::public_directory_results(&fs, &other, &root, false);
    cleanup_test_tree(Path::new(&root));
}

#[test]
fn public_stream_outcomes_keep_siblings_and_delivery_progress() {
    let Some(backend) = connect() else { return };
    let root = format!("/vfsi-smb-public-stream-results-{}", std::process::id());
    let fs = FsClient::new(backend);
    vfsi_sync::test_support::public_stream_results(&fs, &root);
    cleanup_test_tree(Path::new(&root));
}
