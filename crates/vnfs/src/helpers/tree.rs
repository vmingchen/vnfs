use crate::{VfsiExt, directory::TreeCreateMode};
use std::path::Path;
use std::sync::Arc;
use vfsi_core::internal::faults::{FaultScript, OpenFaultPoint};
use vfsi_sync::FsClient;

#[test]
fn owned_bytes_and_empty_files() {
    let root = tempfile::tempdir().unwrap();
    let client = crate::Posix::new(root.path()).unwrap();
    let contents = vec![0, 255, 17, 42];
    client
        .tree_builder("out")
        .with_mode(TreeCreateMode::Fresh)
        .add_file("data", contents)
        .add_empty_file("empty")
        .add_directory("directory")
        .build()
        .unwrap();
    assert_eq!(
        std::fs::read(root.path().join("out/data")).unwrap(),
        [0, 255, 17, 42]
    );
    assert_eq!(
        std::fs::metadata(root.path().join("out/empty"))
            .unwrap()
            .len(),
        0
    );
    assert!(root.path().join("out/directory").is_dir());
}

#[test]
fn failed_open_preserves_original_index_and_partial_tree_without_replay_or_leaks() {
    let root = tempfile::tempdir().unwrap();
    let mut backend = vfsi_posix::backend(root.path()).unwrap();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeRegister { index: 1 },
        vfsi_core::internal::errors::transport(
            crate::TransportKind::Timeout,
            "injected OPEN failure",
        ),
    ));
    backend.set_fault_injector(script.clone());
    let client = crate::Posix {
        inner: FsClient::new(backend),
    };
    // The second file is declaration 2 because a directory comes first.
    let error = client
        .tree_builder("/fixture")
        .with_mode(TreeCreateMode::Fresh)
        .add_directory("unused")
        .add_file("a", b"a")
        .add_file("b", b"b")
        .add_file("c", b"c")
        .build()
        .unwrap_err();
    assert_eq!(error.index(), Some(2));
    assert_eq!(
        vfsi_core::internal::errors::path(error.cause()),
        Some(Path::new("/fixture/b"))
    );
    assert_eq!(
        vfsi_core::transport_kind(error.cause()),
        Some(crate::TransportKind::Timeout)
    );
    assert!(script.is_consumed());
    assert_eq!(
        script
            .visited()
            .iter()
            .filter(|point| matches!(point, OpenFaultPoint::BeforeDispatch { .. }))
            .count(),
        1
    );
    assert_eq!(std::fs::read(root.path().join("fixture/a")).unwrap(), b"a");
    assert!(!root.path().join("fixture/b").exists());
    assert_eq!(std::fs::read(root.path().join("fixture/c")).unwrap(), b"c");
    let backend = client.inner.into_inner().unwrap();
    assert_eq!(backend.test_open_handle_count(), 0);
}

#[test]
fn failed_directory_batch_maps_inferred_parent_to_original_declaration() {
    let root = tempfile::tempdir().unwrap();
    let mut backend = vfsi_posix::backend(root.path()).unwrap();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeSetPermissions { index: 1 },
        std::io::Error::from_raw_os_error(libc::EACCES),
    ));
    backend.set_fault_injector(script.clone());
    let client = crate::Posix {
        inner: FsClient::new(backend),
    };
    let error = client
        .tree_builder("/fixture")
        .with_mode(TreeCreateMode::Fresh)
        .add_directory("unused")
        .add_file("b/file", b"b")
        .add_file("a/file", b"a")
        .build()
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(
        vfsi_core::internal::errors::path(error.cause()),
        Some(Path::new("/fixture/b"))
    );
    assert_eq!(error.cause().kind(), crate::ErrorKind::PermissionDenied);
    assert!(script.is_consumed());
    assert!(root.path().join("fixture/a").is_dir());
    assert!(root.path().join("fixture/b").is_dir());
    assert_eq!(
        std::fs::read(root.path().join("fixture/a/file")).unwrap(),
        b"a"
    );
    assert!(!root.path().join("fixture/b/file").exists());
}
