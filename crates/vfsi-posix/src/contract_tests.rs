use vfsi_sync::backend::DirectorySymlinkPolicy;
use vfsi_sync::test_support::test_native_code;

use std::path::{Path, PathBuf};
use vfsi_core::*;
use vfsi_sync::backend::{HandleBackend, VectorBackend};
use vfsi_sync::test_support::borrow_writes;
use vfsi_sync::*;

#[cfg(test)]
mod tests {
    use crate::checked_offset;

    use super::*;
    use proptest::prelude::*;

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
            index in 0usize..32,
        ) {
            match (base.checked_add(delta), checked_offset(base, delta, index)) {
                (Some(expected), Ok(actual)) => prop_assert_eq!(actual, expected),
                (None, Err(error)) => {
                    prop_assert_eq!(test_native_code(&(error)), libc::EOVERFLOW as u32);
                }
                (expected, actual) => prop_assert!(false, "expected {expected:?}, got {actual:?}"),
            }
        }
    }
    use crate::PosixBackend;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Keep both the backend root and its siblings private to this test.
    struct TempRoot(PathBuf, tempfile::TempDir);

    impl TempRoot {
        fn new(tag: &str) -> TempRoot {
            let parent = tempfile::Builder::new().prefix(tag).tempdir().unwrap();
            TempRoot(parent.path().join("root"), parent)
        }

        fn sibling(&self, name: &str) -> PathBuf {
            self.1.path().join(name)
        }
    }

    /// A fresh dummy backend rooted at a unique temp directory.
    fn fs(tag: &str) -> (TempRoot, PosixBackend) {
        let root = TempRoot::new(tag);
        std::fs::create_dir(&root.0).unwrap();
        let fs = crate::backend(&root.0).unwrap();
        (root, fs)
    }

    #[cfg(feature = "test-faults")]
    #[test]
    fn failed_close_receipts_survive_descriptor_wrap_and_deferred_cleanup() {
        use vfsi_core::internal::faults::{FaultScript, OpenFaultPoint};
        for deferred in [false, true] {
            let (root, mut backend) = fs("close-receipt");
            std::fs::write(root.0.join("file"), b"readable").unwrap();
            let script = std::sync::Arc::new(FaultScript::one(
                OpenFaultPoint::AfterCloseReply { index: 0 },
                std::io::Error::from_raw_os_error(libc::EIO),
            ));
            backend.set_fault_injector(script.clone());
            let file = backend
                .open_raw_impl(Path::new("/file"), libc::O_RDONLY, 0)
                .unwrap();
            if deferred {
                assert_eq!(
                    backend.close_deferred(&file).unwrap_err().raw_os_error(),
                    Some(libc::EIO)
                );
            } else {
                let error = backend
                    .vclose_impl(std::slice::from_ref(&file))
                    .unwrap()
                    .pop()
                    .unwrap()
                    .unwrap_err();
                assert_eq!(error.state(), FailureState::Failed);
                assert_eq!(error.cause().raw_os_error(), Some(libc::EIO));
            }
            assert!(script.is_consumed());
            assert!(backend.open_files.is_empty());
            backend.next_fd = i32::MAX;
            let other = backend
                .open_raw_impl(Path::new("/file"), libc::O_RDONLY, 0)
                .unwrap();
            assert_ne!(file.fd(), other.fd());
            backend.close_deferred(&file).unwrap();
            assert!(backend.closed_after_error.is_empty());
            backend.close_impl(&other).unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn copy_reports_prefix_at_file_size_limit() {
        const CHILD: &str = "VFSI_TEST_COPY_FSIZE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "contract_tests::tests::copy_reports_prefix_at_file_size_limit",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                child.status.success(),
                "{}
{}",
                String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr)
            );
            return;
        }
        let (root, mut backend) = fs("copy-file-size-limit");
        std::fs::write(root.0.join("source"), vec![0x35; 8192]).unwrap();
        let limit = libc::rlimit {
            rlim_cur: 4096,
            rlim_max: 4096,
        };
        // SAFETY: only the isolated test subprocess changes its signal disposition
        // and file-size limit. The kernel reads a live, initialized rlimit object.
        unsafe {
            assert_ne!(libc::signal(libc::SIGXFSZ, libc::SIG_IGN), libc::SIG_ERR);
            assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
        }
        let result = backend
            .copy_data_with_counts(&[ExtentPair::new("/source", 0, "/destination", 0, None)])
            .unwrap()
            .pop()
            .unwrap()
            .unwrap_err();
        assert_eq!(result.cause().raw_os_error(), Some(libc::EFBIG));
        assert_eq!(
            result.progress(),
            Some(&vfsi_core::IoProgress::Write {
                bytes_written: 4096
            })
        );
        assert_eq!(
            std::fs::read(root.0.join("destination")).unwrap(),
            vec![0x35; 4096]
        );
    }

    #[test]
    fn directory_pages_distinguish_ancestor_and_final_symlinks() {
        use DirectorySymlinkPolicy::{Follow, FollowParents, NoFollow};
        let (root, mut backend) = fs("page-symlink-policy");
        std::fs::create_dir_all(root.0.join("parent/child")).unwrap();
        std::os::unix::fs::symlink("parent", root.0.join("alias")).unwrap();
        std::os::unix::fs::symlink("parent/child", root.0.join("leaf")).unwrap();
        let paths = [
            Path::new("/alias/child"),
            Path::new("/leaf"),
            Path::new("/parent/child"),
        ];
        for (policy, expected) in [
            (Follow, [true, true, true]),
            (FollowParents, [true, false, true]),
            (NoFollow, [false, false, true]),
        ] {
            let pages = backend
                .vlistdir_pages_impl(
                    &paths,
                    AttrMask::MODE,
                    vec![None, None, None],
                    1,
                    10,
                    policy,
                )
                .unwrap();
            assert_eq!(
                pages.iter().map(Result::is_ok).collect::<Vec<_>>(),
                expected,
                "{policy:?}"
            );
        }
    }

    #[test]
    fn page_results_keep_valid_siblings_and_retained_directory_identity() {
        let (root, mut backend) = fs("page-results");
        for name in ["first", "last"] {
            std::fs::create_dir(root.0.join(name)).unwrap();
            for index in 0..3 {
                std::fs::write(root.0.join(name).join(format!("f{index}")), b"data").unwrap();
            }
        }
        let dirs = [
            Path::new("/first"),
            Path::new("/missing"),
            Path::new("/last"),
        ];
        let pages = backend
            .vlistdir_pages_impl(
                &dirs,
                AttrMask::MODE,
                vec![None, None, None],
                1,
                10,
                DirectorySymlinkPolicy::Follow,
            )
            .unwrap();
        assert_eq!(pages.len(), 3);
        let mut pages = pages.into_iter();
        let (_, first, _) = pages.next().unwrap().unwrap();
        let error = pages.next().unwrap().err().expect("missing page");
        assert_eq!(error.cause().kind(), std::io::ErrorKind::NotFound);
        let (_, last, _) = pages.next().unwrap().unwrap();
        std::fs::rename(root.0.join("first"), root.0.join("moved")).unwrap();
        std::fs::create_dir(root.0.join("first")).unwrap();
        std::fs::write(root.0.join("first/keep"), b"replacement").unwrap();
        let pages = backend
            .vlistdir_pages_impl(
                &dirs,
                AttrMask::MODE,
                vec![first, Some(DirPageCursor::new(())), last],
                1,
                10,
                DirectorySymlinkPolicy::NoFollow,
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
        assert_eq!(
            std::fs::read(root.0.join("first/keep")).unwrap(),
            b"replacement"
        );
        let calls = backend.directory_page_sizes.len();
        assert!(
            backend
                .vlistdir_pages_impl(
                    &[],
                    AttrMask::MODE,
                    vec![],
                    1,
                    0,
                    DirectorySymlinkPolicy::NoFollow
                )
                .unwrap()
                .is_empty()
        );
        assert!(
            backend
                .vlistdir_pages_impl(
                    &dirs,
                    AttrMask::MODE,
                    vec![None, None, None],
                    0,
                    10,
                    DirectorySymlinkPolicy::Follow
                )
                .is_err()
        );
        assert_eq!(
            backend.directory_page_sizes.len(),
            calls,
            "preflight and empty calls do no directory I/O"
        );
    }

    #[test]
    fn metadata_outcomes_keep_siblings_after_missing_paths_and_bad_handles() {
        let (root, mut backend) = fs("metadata-outcomes");
        std::fs::write(root.0.join("one"), b"one").unwrap();
        std::fs::write(root.0.join("two"), b"second").unwrap();
        for follow in [true, false] {
            let mut attrs: Vec<_> = [
                FileOperand::from_os_path(Path::new("/one")),
                FileOperand::from_os_path(Path::new("/missing")),
                FileOperand::Fd(-1),
                FileOperand::from_os_path(Path::new("/two")),
            ]
            .into_iter()
            .map(|file| VfAttrs {
                file,
                masks: AttrMask::MODE | AttrMask::SIZE,
                ..Default::default()
            })
            .collect();
            let outcomes: Vec<_> = backend.getattr_results(&mut attrs, follow).collect();
            assert_eq!(outcomes.len(), 4);
            assert!(outcomes[0].is_ok());
            assert!(outcomes[3].is_ok());
            assert_eq!(attrs[0].size, 3);
            assert_eq!(attrs[3].size, 6);
            for (i, errno) in [(1, libc::ENOENT), (2, libc::EBADF)] {
                let error = outcomes[i].as_ref().unwrap_err();
                assert_eq!(error.state(), FailureState::Failed);
                assert_eq!(test_native_code(error.cause()), errno as u32);
            }
        }
    }

    #[test]
    fn metadata_outcomes_preserve_final_symlink_policy() {
        let (root, mut backend) = fs("metadata-outcomes-links");
        std::fs::write(root.0.join("file"), b"hello").unwrap();
        std::os::unix::fs::symlink("missing", root.0.join("link")).unwrap();
        for follow in [true, false] {
            let mut attrs = [VfAttrs {
                file: FileOperand::from_os_path(Path::new("/link")),
                masks: AttrMask::MODE,
                ..Default::default()
            }];
            let results: Vec<_> = backend.getattr_results(&mut attrs, follow).collect();
            assert_eq!(results[0].is_err(), follow);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn statfs_outcomes_keep_successes_after_multiple_failures() {
        let (_root, backend) = fs("statfs-outcomes");
        let files = [
            FileOperand::from_os_path(Path::new("/")),
            FileOperand::from_os_path(Path::new("/missing")),
            FileOperand::Fd(-1),
            FileOperand::from_os_path(Path::new("/")),
        ];
        let outcomes: Vec<_> = backend.statfs_results(&files).collect();
        assert_eq!(outcomes.len(), files.len());
        assert!(outcomes[0].is_ok());
        assert!(outcomes[3].is_ok());
        assert_eq!(
            test_native_code(outcomes[1].as_ref().unwrap_err().cause()),
            libc::ENOENT as u32
        );
        assert_eq!(
            test_native_code(outcomes[2].as_ref().unwrap_err().cause()),
            libc::EBADF as u32
        );
        assert!(backend.statfs_results(&[]).next().is_none());
        let mut backend = backend;
        assert!(backend.getattr_results(&mut [], true).next().is_none());
    }

    #[test]
    fn metadata_all_success_collection_still_attributes_the_first_failure() {
        let (root, mut backend) = fs("metadata-legacy-outcomes");
        std::fs::write(root.0.join("file"), b"content").unwrap();
        let mut attrs: Vec<_> = ["/file", "/missing", "/file"]
            .into_iter()
            .map(|path| VfAttrs {
                file: FileOperand::from_os_path(Path::new(path)),
                masks: AttrMask::SIZE,
                ..Default::default()
            })
            .collect();
        let requested = attrs.len();
        let error =
            vfsi_core::internal::collect_vec_result(backend.vgetattrs_impl(&mut attrs), requested)
                .unwrap_err();
        assert_eq!(error.index(), Some(1));
        assert_eq!(attrs[0].size, 7);
        assert!(attrs[2].returned.contains(AttrMask::SIZE));
        #[cfg(target_os = "linux")]
        {
            let files = [
                FileOperand::from_os_path(Path::new("/missing")),
                FileOperand::Fd(-1),
            ];
            assert_eq!(
                backend.vstatfs_impl(&files).unwrap()[0]
                    .as_ref()
                    .unwrap_err()
                    .cause()
                    .kind(),
                std::io::ErrorKind::NotFound
            );
        }
    }

    #[test]
    fn file_review_ensure_dir_rejects_existing_non_directories() {
        let (root, mut backend) = fs("ensure-dir-types");
        std::fs::write(root.0.join("file"), b"preserved").unwrap();
        std::os::unix::fs::symlink("file", root.0.join("file-link")).unwrap();
        std::os::unix::fs::symlink("missing", root.0.join("dangling")).unwrap();
        for path in ["/file", "/file-link"] {
            let error = backend.ensure_dir_impl(Path::new(path), 0o700).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::NotADirectory);
        }
        assert!(
            backend
                .ensure_dir_impl(Path::new("/dangling"), 0o700)
                .is_err()
        );
        assert_eq!(std::fs::read(root.0.join("file")).unwrap(), b"preserved");
        backend
            .ensure_dir_impl(Path::new("/dir/child"), 0o750)
            .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root.0.join("dir"), std::fs::Permissions::from_mode(0o750))
            .unwrap();
        std::os::unix::fs::symlink("dir", root.0.join("dir-link")).unwrap();
        backend.ensure_dir_impl(Path::new("/dir"), 0o700).unwrap();
        backend
            .ensure_dir_impl(Path::new("/dir-link"), 0o700)
            .unwrap();
        assert!(root.0.join("dir/child").is_dir());
        assert_eq!(
            std::fs::metadata(root.0.join("dir"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o750
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn build_tree_copy_contracts() {
        use vfsi_sync::test_support;
        let (_sources, backend) = fs("tree-sources");
        test_support::public_tree_sources(&FsClient::new(backend));
        let (_atomic, backend) = fs("tree-atomic");
        test_support::public_atomic_trees(&FsClient::new(backend));
        let (_retry, backend) = fs("tree-retry");
        test_support::public_tree_retries(&FsClient::new(backend));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn build_tree_replace_uses_directory_exchange() {
        let (root, backend) = fs("replace-exchange");
        vfsi_sync::test_support::public_tree_exchange(&FsClient::new(backend), &root.0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn file_review_exchange_self_still_checks_existence_and_preserves_later_exchange() {
        let (root, backend) = fs("exchange-self-missing");
        let client = FsClient::new(backend);
        std::fs::write(root.0.join("existing"), b"first").unwrap();
        std::fs::write(root.0.join("left"), b"left").unwrap();
        std::fs::write(root.0.join("right"), b"right").unwrap();
        let error = client
            .vrename_with(
                &[
                    ("/existing", "/existing"),
                    ("/missing", "/missing"),
                    ("/left", "/right"),
                ],
                vfsi_core::api::RenameMode::Exchange,
            )
            .unwrap_err();
        assert_eq!(error.index(), Some(1));
        assert_eq!(error.cause().kind(), std::io::ErrorKind::NotFound);
        assert_eq!(std::fs::read(root.0.join("existing")).unwrap(), b"first");
        assert_eq!(std::fs::read(root.0.join("left")).unwrap(), b"right");
        assert_eq!(std::fs::read(root.0.join("right")).unwrap(), b"left");
    }

    #[cfg(feature = "test-faults")]
    #[test]
    fn file_review_path_truncate_never_waits_for_a_fifo_reader() {
        const CHILD: &str = "VFSI_LOCAL_FIFO_TRUNCATE_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            run_filtered_test_child(
                "contract_tests::tests::file_review_path_truncate_never_waits_for_a_fifo_reader",
                CHILD,
            );
            return;
        }
        use std::os::unix::fs::FileTypeExt;
        let (root, backend) = fs("truncate-fifo");
        let path = root.0.join("fifo");
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        std::fs::write(root.0.join("later"), b"unchanged").unwrap();
        let client = FsClient::new(backend);
        for follow in [true, false] {
            let error = client
                .vset_attrs_ops(&[
                    vfsi_core::SetAttrsOp::new("/fifo")
                        .len(0)
                        .with_follow_final_symlink(follow),
                    vfsi_core::SetAttrsOp::new("/later")
                        .len(0)
                        .with_follow_final_symlink(follow),
                ])
                .unwrap_err();
            assert_eq!(error.index(), Some(0));
            assert!(
                std::fs::symlink_metadata(&path)
                    .unwrap()
                    .file_type()
                    .is_fifo()
            );
            assert_eq!(std::fs::read(root.0.join("later")).unwrap(), b"");
        }
    }

    #[test]
    fn descriptor_identity_cache_stays_with_the_open_object_not_its_path() {
        let (root, mut backend) = fs("descriptor-identity");
        let path = root.0.join("file");
        std::fs::write(&path, b"old").unwrap();
        let handle = backend
            .open_raw_impl(Path::new("/file"), libc::O_RDONLY, 0)
            .unwrap();
        let open = backend.open_files.get(&handle.fd().unwrap()).unwrap();
        assert_eq!(open.identity.get(), None);
        let original = open.identity().unwrap();
        assert_eq!(open.identity.get(), Some(original));
        std::fs::rename(&path, root.0.join("old")).unwrap();
        std::fs::write(&path, b"replacement").unwrap();
        assert_eq!(open.identity().unwrap(), original);
        use std::os::unix::fs::MetadataExt;
        let replacement = std::fs::metadata(path).unwrap();
        assert_ne!(original, (replacement.dev(), replacement.ino()));
        assert_eq!(open.file.metadata().unwrap().len(), 3);
        backend.close_impl(&handle).unwrap();
    }

    #[test]
    fn vfsi_vsetattrs_batches_permissions_and_sizes() {
        let (root, backend) = fs("vsetattrs-many");
        let client = FsClient::new(backend);
        let paths: Vec<_> = (0..64).map(|i| format!("/file-{i}")).collect();
        for path in &paths {
            std::fs::write(root.0.join(path.trim_start_matches('/')), b"original").unwrap();
        }
        let updates: Vec<_> = paths
            .iter()
            .enumerate()
            .map(|(i, path)| {
                vfsi_core::SetAttrsOp::new(path)
                    .permissions(Permissions::from_mode(0o640))
                    .len(i as u64)
            })
            .collect();
        vfsi_core::Vfsi::vset_attrs_ops_each(&client, &updates).unwrap();
        use std::os::unix::fs::MetadataExt;
        for (i, path) in paths.iter().enumerate() {
            let metadata = std::fs::metadata(root.0.join(path.trim_start_matches('/'))).unwrap();
            assert_eq!(metadata.len(), i as u64);
            assert_eq!(metadata.mode() & 0o7777, 0o640);
        }
    }

    #[test]
    fn handle_attributes_survive_unlink_and_scalar_helpers_share_the_engine() {
        let (root, backend) = fs("unlinked-attrs");
        let client = FsClient::new(backend);
        std::fs::write(root.0.join("file"), b"original").unwrap();
        let file = client
            .open_with(
                "/file",
                vfsi_core::api::OpenOptions::new()
                    .with_read(true)
                    .with_write(true),
            )
            .unwrap();
        std::fs::remove_file(root.0.join("file")).unwrap();
        std::fs::write(root.0.join("file"), b"replacement").unwrap();
        let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_001);
        client
            .vset_attrs_ops(
                &[vfsi_core::SetAttrsOp::new(vfsi_core::Target::Opened(&file))
                    .len(3)
                    .permissions(Permissions::from_mode(0o640))
                    .modified(modified)
                    .with_follow_final_symlink(false)],
            )
            .unwrap();
        let attrs = client
            .attrs_with(
                vfsi_core::Target::opened(&file),
                vfsi_core::api::AttrsOptions::new().with_fields(
                    vfsi_core::AttrMask::MODE
                        | vfsi_core::AttrMask::SIZE
                        | vfsi_core::AttrMask::MTIME,
                ),
            )
            .unwrap();
        assert_eq!(attrs.len(), Some(3));
        assert_eq!(attrs.modified(), Some(modified));
        assert_eq!(attrs.permissions().unwrap().mode() & 0o7777, 0o640);
        client
            .truncate(vfsi_core::Target::opened(&file), 5)
            .unwrap();
        client
            .chmod(
                vfsi_core::Target::opened(&file),
                Permissions::from_mode(0o600),
            )
            .unwrap();
        assert_eq!(
            client
                .attrs(vfsi_core::Target::opened(&file))
                .unwrap()
                .len()
                .unwrap(),
            5
        );
        assert_eq!(
            client
                .attrs(vfsi_core::Target::opened(&file))
                .unwrap()
                .permissions()
                .unwrap()
                .mode()
                & 0o7777,
            0o600
        );
        assert_eq!(std::fs::read(root.0.join("file")).unwrap(), b"replacement");
        file.close().unwrap();
    }

    #[test]
    fn try_new_reports_setup_errors_instead_of_panicking() {
        let root = TempRoot::new("try-new-error");
        std::fs::create_dir(&root.0).unwrap();
        let not_a_directory = root.0.join("file");
        std::fs::write(&not_a_directory, b"not a directory").unwrap();
        let error = crate::backend(&not_a_directory).err().unwrap();
        assert_eq!(test_native_code(&(error)), libc::ENOTDIR as u32);
        assert_eq!(
            vfsi_core::internal::errors::path(&(error)),
            Some(not_a_directory.as_path())
        );
    }

    #[test]
    fn constructor_requires_an_existing_root_and_preserves_lookup_errors() {
        use std::os::unix::fs::PermissionsExt;
        let root = TempRoot::new("root-errors");
        std::fs::create_dir(&root.0).unwrap();
        let missing = root.0.join("missing/child");
        let error = crate::backend(&missing).err().unwrap();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(
            vfsi_core::internal::errors::path(&(error)),
            Some(missing.as_path())
        );
        assert!(!root.0.join("missing").exists());

        let blocked = root.0.join("blocked");
        std::fs::create_dir(&blocked).unwrap();
        std::fs::set_permissions(&root.0, std::fs::Permissions::from_mode(0o0)).unwrap();
        let result = crate::backend(&blocked);
        std::fs::set_permissions(&root.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        // Root bypasses directory permissions; unprivileged runs exercise EACCES.
        // SAFETY: geteuid has no arguments or preconditions.
        if unsafe { libc::geteuid() } != 0 {
            let error = result.err().unwrap();
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
            assert_eq!(
                vfsi_core::internal::errors::path(&(error)),
                Some(blocked.as_path())
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn constructor_allows_known_files_without_directory_read_permission() {
        use std::os::unix::fs::PermissionsExt;
        let root = TempRoot::new("search-only-root");
        std::fs::create_dir(&root.0).unwrap();
        std::fs::set_permissions(&root.0, std::fs::Permissions::from_mode(0o300)).unwrap();
        // Restore permissions before inspecting any result, including setup failures.
        let result = (|| -> IoResult<_> {
            let mut backend = crate::backend(&root.0)?;
            let file = FileOperand::from_path("/known");
            backend
                .vwrite_impl(&borrow_writes(&[WriteOp::at(
                    file.clone(),
                    0,
                    b"known data".to_vec(),
                )
                .with_creation()]))?
                .remove(0)
                .map_err(OpError::into_cause)?;
            let read = backend
                .vread_impl(&[ReadOp::new(file, VfOffset::At(0), 32)])?
                .remove(0)
                .map_err(OpError::into_cause)?;
            let stats = backend
                .vstatfs_impl(&[FileOperand::from_path("/")])?
                .remove(0)
                .map_err(OpError::into_cause)?;
            let listing = backend.listdir_impl(Path::new("/"), AttrMask::MODE, 0, false);
            Ok((read.data, stats, listing))
        })();
        std::fs::set_permissions(&root.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let (data, _stats, listing) = result.unwrap();
        assert_eq!(data, b"known data");
        // Root bypasses DAC; ordinary test users must still lack enumeration rights.
        // SAFETY: geteuid has no arguments or preconditions.
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(
                listing.unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
        }
    }

    #[test]
    fn followed_symlink_cycles_report_eloop_without_breaking_nofollow_operations() {
        use std::os::unix::fs::symlink;
        let (root, mut backend) = fs("symlink-cycle-errors");
        symlink("self", root.0.join("self")).unwrap();
        symlink("second", root.0.join("first")).unwrap();
        symlink("first", root.0.join("second")).unwrap();
        for path in ["/self", "/first", "/second"] {
            let path = Path::new(path);
            let stat_error = backend.stat_impl(path).unwrap_err();
            assert_eq!(stat_error.raw_os_error(), Some(libc::ELOOP));
            let open_error = backend.open_raw_impl(path, libc::O_RDONLY, 0).unwrap_err();
            assert_eq!(open_error.raw_os_error(), Some(libc::ELOOP));
            let read_error = backend
                .read_raw_impl(&FileOperand::from_os_path(path), 0, 1)
                .unwrap_err();
            assert_eq!(read_error.raw_os_error(), Some(libc::ELOOP));
            assert_eq!(backend.lstat_impl(path).unwrap().ftype, VfType::Symlink);
            assert!(
                !backend
                    .vreadlink_impl(&[path])
                    .unwrap()
                    .remove(0)
                    .unwrap()
                    .is_empty()
            );
            let create_error = backend
                .open_raw_impl(path, libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY, 0o600)
                .unwrap_err();
            assert_eq!(create_error.raw_os_error(), Some(libc::EEXIST));
        }
        #[cfg(target_os = "linux")]
        for path in [Path::new("/self/child"), Path::new("/first/child")] {
            let error = backend.stat_impl(path).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
            let error = backend.lstat_impl(path).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
        }
    }

    #[test]
    fn constructor_rejects_fifo_roots_without_waiting_for_a_writer() {
        use std::os::unix::ffi::OsStrExt;
        let root = TempRoot::new("fifo-root");
        std::fs::create_dir(&root.0).unwrap();
        let fifo = root.0.join("fifo");
        let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: path is a valid NUL-terminated filename in our temporary directory.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let (send, receive) = std::sync::mpsc::channel();
        let thread_path = fifo.clone();
        let worker = std::thread::spawn(move || {
            send.send(crate::backend(thread_path).err().unwrap())
                .unwrap();
        });
        let error = receive
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("opening a non-directory root must not block");
        worker.join().unwrap();
        assert_eq!(error.kind(), std::io::ErrorKind::NotADirectory);
        assert_eq!(
            vfsi_core::internal::errors::path(&(error)),
            Some(fifo.as_path())
        );
    }

    fn write(fs: &mut PosixBackend, path: &str, data: &[u8]) {
        fs.vwrite_impl(&borrow_writes(&[WriteOp::at(
            FileOperand::from_path(path),
            0,
            data.to_vec(),
        )
        .with_creation()]))
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .expect("write");
    }

    // ------------------------------------------------------------------
    // Offsets: no sentinel collision, Cur/End resolution, result offsets
    // ------------------------------------------------------------------

    struct PathReadExecutor {
        batch_size: Option<std::num::NonZeroUsize>,
        calls: std::sync::Arc<std::sync::Mutex<Vec<Vec<std::sync::Weak<std::fs::File>>>>>,
        replace: Option<PathBuf>,
        fail_after: Option<usize>,
        max_read: usize,
        owned_pointer: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
    }
    impl crate::io::DescriptorIo for PathReadExecutor {
        fn owned_read_window(&self) -> Option<usize> {
            self.owned_pointer.as_ref().map(|_| 1024 * 1024)
        }
        fn read_owned(
            &mut self,
            operations: Vec<crate::io::OwnedRead>,
        ) -> Vec<vfsi_core::OpResult<Vec<u8>>> {
            let results = crate::io::read_owned_via_borrowed(self, operations);
            if let Some(pointer) = &self.owned_pointer {
                for data in results
                    .iter()
                    .filter_map(|result| result.as_ref().ok())
                    .filter(|data| !data.is_empty())
                {
                    let _ = pointer.compare_exchange(
                        0,
                        data.as_ptr() as usize,
                        std::sync::atomic::Ordering::Relaxed,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
            }
            results
        }
        fn path_read_batch_size(&self) -> Option<std::num::NonZeroUsize> {
            self.batch_size
        }
        fn read(
            &mut self,
            operations: &mut [crate::io::Read<'_>],
        ) -> Vec<vfsi_core::OpResult<usize>> {
            use std::os::unix::fs::FileExt;
            let mut calls = self.calls.lock().unwrap();
            let call = calls.len();
            calls.push(
                operations
                    .iter()
                    .map(|op| std::sync::Arc::downgrade(op.file))
                    .collect(),
            );
            drop(calls);
            if let Some(path) = self.replace.take() {
                std::fs::rename(&path, path.with_extension("old")).unwrap();
                std::fs::write(path, b"replacement").unwrap();
            }
            operations
                .iter_mut()
                .map(|op| {
                    if self.fail_after.is_some_and(|after| call >= after) {
                        return Err(std::io::Error::from_raw_os_error(libc::EIO));
                    }
                    let length = op.buffer.len().min(self.max_read);
                    op.file.read_at(&mut op.buffer[..length], op.offset)
                })
                .map(|result| result.map_err(|error| vfsi_core::OpError::failed(error, None)))
                .collect()
        }
        fn write(&mut self, _: &[crate::io::Write<'_>]) -> Vec<vfsi_core::OpResult<usize>> {
            unreachable!()
        }
        fn sync(
            &mut self,
            _: &[&std::sync::Arc<std::fs::File>],
            _: bool,
        ) -> Vec<vfsi_core::OpResult<()>> {
            unreachable!()
        }
    }

    #[test]
    fn positional_whole_path_reads_keep_regular_siblings_of_fifos() {
        use std::os::unix::ffi::OsStrExt;

        if vfsi_sync::test_support::supervise_with_deadline(
            "contract_tests::tests::positional_whole_path_reads_keep_regular_siblings_of_fifos",
        ) {
            return;
        }
        let (root, standard) = fs("read-fifo");
        let fifo = std::ffi::CString::new(root.0.join("pipe").as_os_str().as_bytes()).unwrap();
        // SAFETY: fifo contains the NUL-terminated path of this test's pipe.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        std::fs::write(root.0.join("regular"), b"readable").unwrap();
        let executor = PathReadExecutor {
            batch_size: std::num::NonZeroUsize::new(2),
            calls: Default::default(),
            replace: None,
            fail_after: None,
            max_read: usize::MAX,
            owned_pointer: None,
        };
        let retained = PosixBackend::new(root.0.clone(), executor).unwrap();
        for mut backend in [standard, retained] {
            let paths = ["/pipe", "/regular"].map(FileOperand::from_path);
            let outcomes = backend
                .vread_all_with_options_impl(&paths, ReadAllOptions::default())
                .unwrap();
            let error = outcomes[0].as_ref().unwrap_err();
            assert_eq!(test_native_code(error.cause()), libc::ESPIPE as u32);
            assert_eq!(outcomes[1].as_ref().unwrap(), b"readable");
            assert!(backend.open_files.is_empty());

            let writes = backend
                .vwrite_impl(&[
                    WriteOp::at(&paths[0], 0, b"x".as_slice()),
                    WriteOp::at(&paths[1], 0, b"changed!".as_slice()),
                ])
                .unwrap();
            let error = writes[0].as_ref().unwrap_err();
            assert_eq!(test_native_code(error.cause()), libc::ENXIO as u32);
            assert_eq!(writes[1].as_ref().unwrap().bytes_written, 8);
            assert_eq!(std::fs::read(root.0.join("regular")).unwrap(), b"changed!");
            std::fs::write(root.0.join("regular"), b"readable").unwrap();
        }
    }

    #[test]
    fn whole_path_reads_use_bounded_pinned_cohorts_and_always_close_temporary_handles() {
        for scenario in [
            "success",
            "replace",
            "open-error",
            "read-error",
            "late-open-error",
            "late-read-error",
            "limit",
        ] {
            let root = TempRoot::new(scenario);
            std::fs::create_dir(&root.0).unwrap();
            for (name, contents) in [("a", b"abc"), ("b", b"def"), ("c", b"ghi")] {
                std::fs::write(root.0.join(name), contents).unwrap();
            }
            if scenario == "open-error" {
                std::fs::remove_file(root.0.join("b")).unwrap();
            }
            if scenario == "late-open-error" {
                std::fs::remove_file(root.0.join("c")).unwrap();
            }
            let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let mut fs = PosixBackend::new(
                root.0.clone(),
                PathReadExecutor {
                    batch_size: std::num::NonZeroUsize::new(2),
                    calls: std::sync::Arc::clone(&calls),
                    replace: (scenario == "replace").then(|| root.0.join("a")),
                    fail_after: match scenario {
                        "read-error" => Some(0),
                        "late-read-error" => Some(3),
                        _ => None,
                    },
                    max_read: 2,
                    owned_pointer: None,
                },
            )
            .unwrap();
            let retained = fs
                .open_raw_impl(Path::new("/a"), libc::O_RDONLY, 0)
                .unwrap();
            let options = if scenario == "limit" {
                ReadAllOptions::new().with_max_total_bytes(7)
            } else {
                ReadAllOptions::new()
            };
            let outcomes = fs
                .vread_all_with_options_impl(
                    &[
                        FileOperand::from_path("/a"),
                        FileOperand::from_path("/b"),
                        FileOperand::from_path("/c"),
                    ],
                    options,
                )
                .unwrap();
            if scenario == "open-error" {
                assert_eq!(outcomes[0].as_ref().unwrap(), b"abc");
                assert_eq!(outcomes[2].as_ref().unwrap(), b"ghi");
                assert!(outcomes[1].is_err());
            }
            let result = vfsi_sync::internal::collect_vec_result(Ok(outcomes), 3);
            match scenario {
                "success" | "replace" => assert_eq!(
                    result.unwrap(),
                    [b"abc".to_vec(), b"def".to_vec(), b"ghi".to_vec()]
                ),
                "open-error" => {
                    let error = result.unwrap_err();
                    assert_eq!(error.index(), Some(1));
                    assert_eq!(test_native_code(error.cause()), libc::ENOENT as u32);
                }
                "read-error" => {
                    let error = result.unwrap_err();
                    assert_eq!(error.index(), Some(0));
                    assert_eq!(test_native_code(error.cause()), libc::EIO as u32);
                }
                "late-open-error" | "late-read-error" => {
                    let error = result.unwrap_err();
                    assert_eq!(error.index(), Some(2));
                    assert_eq!(
                        test_native_code(error.cause()),
                        if scenario == "late-open-error" {
                            libc::ENOENT
                        } else {
                            libc::EIO
                        } as u32
                    );
                }
                "limit" => {
                    let error = result.unwrap_err();
                    assert_eq!(error.index(), Some(2));
                    assert_eq!(test_native_code(error.cause()), libc::EFBIG as u32);
                }
                _ => unreachable!(),
            }
            assert!(
                fs.open_files.len() == 1 && fs.open_files.contains_key(&retained.fd().unwrap()),
                "temporary handles leaked after {scenario}"
            );
            assert_eq!(fs.seek_raw_impl(&retained, 0, SeekFrom::Cur).unwrap(), 0);
            fs.close_impl(&retained).unwrap();
            let calls = calls.lock().unwrap();
            assert!(
                !calls.is_empty(),
                "valid siblings must still use the executor"
            );
            assert!(calls.iter().all(|wave| wave.len() <= 2));
            assert!(calls.iter().flatten().all(|file| file.upgrade().is_none()));
            if scenario == "success" {
                assert_eq!(calls[0].len(), 2, "siblings must share a vector call");
            }
            if scenario == "read-error" {
                assert_eq!(
                    calls.len(),
                    2,
                    "execute each independent cohort once without replay"
                );
            }
        }
    }

    #[test]
    fn serial_and_batched_whole_reads_pin_paths_with_borrowed_descriptors() {
        for batch_size in [None, std::num::NonZeroUsize::new(2)] {
            let root = TempRoot::new("mixed-whole-read-replacement");
            std::fs::create_dir(&root.0).unwrap();
            let path = root.0.join("a");
            std::fs::write(&path, b"original").unwrap();
            std::fs::write(root.0.join("b"), b"borrowed").unwrap();
            let mut backend = PosixBackend::new(
                root.0.clone(),
                PathReadExecutor {
                    batch_size,
                    calls: Default::default(),
                    replace: Some(path.clone()),
                    fail_after: None,
                    max_read: 2,
                    owned_pointer: None,
                },
            )
            .unwrap();
            let borrowed = backend
                .open_raw_impl(Path::new("/b"), libc::O_RDONLY, 0)
                .unwrap();
            let unused = FileOperand::from_fd(backend.next_fd + 1);
            let outcomes = backend
                .vread_all_with_options_impl(
                    &[FileOperand::from_path("/a"), unused, borrowed.clone()],
                    ReadAllOptions::default(),
                )
                .unwrap();

            assert_eq!(outcomes[0].as_ref().unwrap(), b"original");
            assert_eq!(std::fs::read(path).unwrap(), b"replacement");
            let error = outcomes[1].as_ref().unwrap_err();
            assert_eq!(error.state(), FailureState::NotAttempted);
            assert_eq!(test_native_code(error.cause()), libc::EBADF as u32);
            assert_eq!(outcomes[2].as_ref().unwrap(), b"borrowed");
            assert_eq!(backend.open_files.len(), 1);
            backend.close_impl(&borrowed).unwrap();
        }
    }

    #[test]
    fn native_stream_pins_its_path_and_closes_on_cancellation() {
        let root = TempRoot::new("native-stream-replacement");
        std::fs::create_dir(&root.0).unwrap();
        let path = root.0.join("a");
        std::fs::write(&path, b"original").unwrap();
        let mut backend = PosixBackend::new(
            root.0,
            PathReadExecutor {
                batch_size: None,
                calls: Default::default(),
                replace: Some(path.clone()),
                fail_after: None,
                max_read: 2,
                owned_pointer: None,
            },
        )
        .unwrap();
        let mut data = Vec::new();
        backend
            .vstream_impl(
                &[
                    FileOperand::from_path("/a"),
                    FileOperand::from_path("/missing"),
                ],
                2,
                4,
                &mut |index, offset, bytes, eof| {
                    assert_eq!((index, offset), (0, data.len() as u64));
                    assert!(!eof);
                    data.extend_from_slice(bytes);
                    data.len() < 6
                },
            )
            .unwrap();
        assert_eq!(data, b"origin");
        assert_eq!(std::fs::read(path).unwrap(), b"replacement");
        assert!(backend.open_files.is_empty());
    }

    #[test]
    fn native_stream_admits_only_the_current_wave_and_closes_on_unwind() {
        let root = TempRoot::new("native-stream-first-wave");
        std::fs::create_dir(&root.0).unwrap();
        std::fs::write(root.0.join("a"), b"content").unwrap();
        let mut backend = PosixBackend::new(
            root.0,
            PathReadExecutor {
                batch_size: std::num::NonZeroUsize::new(2),
                calls: Default::default(),
                replace: None,
                fail_after: None,
                max_read: 2,
                owned_pointer: None,
            },
        )
        .unwrap();

        let mut called = false;
        backend
            .vstream_impl(
                &[
                    FileOperand::from_path("/a"),
                    FileOperand::from_path("/missing"),
                ],
                2,
                2,
                &mut |index, _, data, _| {
                    assert_eq!(index, 0);
                    assert_eq!(data, b"co");
                    called = true;
                    false
                },
            )
            .unwrap();
        assert!(called);
        assert!(backend.open_files.is_empty());

        let write_only = backend
            .open_raw_impl(Path::new("/a"), libc::O_WRONLY, 0)
            .unwrap();
        let error = backend
            .vstream_impl(
                &[write_only.clone(), FileOperand::from_path("/missing")],
                2,
                4,
                &mut |_, _, _, _| panic!("failed wave must not deliver callbacks"),
            )
            .unwrap_err();
        assert_eq!(error.index(), Some(0));
        assert_eq!(test_native_code(error.cause()), libc::EBADF as u32);
        assert_eq!(backend.open_files.len(), 1);
        backend.close_impl(&write_only).unwrap();

        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ =
                backend.vstream_impl(&[FileOperand::from_path("/a")], 2, 4, &mut |_, _, _, _| {
                    panic!("application callback")
                });
        }));
        assert!(panic.is_err());
        assert!(backend.open_files.is_empty());
    }

    #[test]
    fn native_stream_bounds_open_paths_and_preserves_borrowed_handles() {
        for contents in [b"".as_slice(), b"x"] {
            let root = TempRoot::new("native-stream-eof-release");
            std::fs::create_dir(&root.0).unwrap();
            std::fs::write(root.0.join("file"), contents).unwrap();
            let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let mut backend = PosixBackend::new(
                root.0.clone(),
                PathReadExecutor {
                    batch_size: std::num::NonZeroUsize::new(4),
                    calls: calls.clone(),
                    replace: None,
                    fail_after: None,
                    max_read: usize::MAX,
                    owned_pointer: None,
                },
            )
            .unwrap();
            let borrowed = backend
                .open_raw_impl(Path::new("/file"), libc::O_RDONLY, 0)
                .unwrap();
            let files = [
                FileOperand::from_path("/file"),
                borrowed.clone(),
                FileOperand::from_path("/file"),
                FileOperand::from_path("/file"),
            ];
            let mut completed = 0;
            let mut next_offset = 0;
            let mut event = 0;
            backend
                .vstream_impl(&files, 1, 1, &mut |index, offset, bytes, eof| {
                    assert_eq!((index, offset), (completed, next_offset));
                    let calls = calls.lock().unwrap();
                    assert_eq!(calls.len(), event + 1);
                    assert_eq!(calls[event].len(), 1);
                    assert_eq!(
                        calls[event][0].strong_count(),
                        usize::from(index == 1 || !eof)
                    );
                    event += 1;
                    if eof {
                        assert!(bytes.is_empty());
                        assert_eq!(next_offset, contents.len() as u64);
                        completed += 1;
                        next_offset = 0;
                    } else {
                        assert_eq!(bytes, contents);
                        next_offset += bytes.len() as u64;
                    }
                    true
                })
                .unwrap();
            assert_eq!(completed, files.len());
            assert_eq!(backend.open_files.len(), 1);
            backend.close_impl(&borrowed).unwrap();
        }
    }

    #[test]
    fn whole_collection_reuses_full_chunks_without_retaining_oversized_buffers() {
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };
        const MIB: usize = 1024 * 1024;
        for length in [0, 3073, 4096, 65536, MIB, MIB + 17] {
            let root = TempRoot::new("owned-collection");
            std::fs::create_dir(&root.0).unwrap();
            let expected = vec![0x5a; length];
            std::fs::write(root.0.join("file"), &expected).unwrap();
            let pointer = Arc::new(AtomicUsize::new(0));
            let mut fs = PosixBackend::new(
                root.0.clone(),
                PathReadExecutor {
                    batch_size: std::num::NonZeroUsize::new(2),
                    calls: Arc::new(Mutex::new(Vec::new())),
                    replace: None,
                    fail_after: None,
                    max_read: usize::MAX,
                    owned_pointer: Some(pointer.clone()),
                },
            )
            .unwrap();
            let mut results = fs
                .vread_all_with_options_impl(
                    &[FileOperand::from_path("/file")],
                    if matches!(length, 4096 | 65536) {
                        ReadAllOptions::new().with_max_total_bytes(length)
                    } else {
                        ReadAllOptions::new()
                    },
                )
                .and_then(|outcomes| {
                    vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                        .map_err(vfsi_core::IndexedError::into_cause)
                })
                .unwrap();
            assert_eq!(results.len(), 1);
            let data = results.pop().unwrap();
            assert_eq!(data, expected);
            if matches!(length, 4096 | 65536) {
                assert_eq!(
                    data.as_ptr() as usize,
                    pointer.load(Ordering::Relaxed),
                    "reuse the full first chunk instead of copying it"
                );
            } else if length == MIB {
                assert_ne!(
                    data.as_ptr() as usize,
                    pointer.load(Ordering::Relaxed),
                    "preserve large-chunk allocation/copy layout: unrestricted adoption regressed large reads"
                );
            } else if length < MIB {
                assert_eq!(
                    data.capacity(),
                    length,
                    "do not retain a 1 MiB prefetch allocation for a small/empty file"
                );
            } else {
                assert!(data.capacity() <= 2 * length);
            }
            assert!(fs.open_files.is_empty());
        }
    }

    #[test]
    fn absolute_offset_at_u64_max_minus_one_is_not_cur() {
        let (_root, mut fs) = fs("huge-offset");
        write(&mut fs, "/f", b"abcdefgh");
        let fd = fs.open_raw_impl(Path::new("/f"), 0, 0).unwrap();
        fs.seek_raw_impl(&fd, 2, SeekFrom::Set).unwrap();

        // Previously u64::MAX - 1 collided with the VF_OFFSET_CUR sentinel and
        // would have read from the current position (2) instead. With the
        // typed offset it is an absolute offset: the platform may reject it
        // (pread beyond i64::MAX) or return an empty read, but never data
        // from the current position.
        match fs
            .vread_impl(&[ReadOp::new(fd.clone(), VfOffset::At(u64::MAX - 1), 8)])
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            }) {
            Err(e) => {
                assert!([ERR_INVAL, libc::EOVERFLOW as u32].contains(&test_native_code(&(e))))
            }
            Ok(r) => {
                assert!(r[0].data.is_empty());
                assert!(r[0].eof);
            }
        }
        fs.close_impl(&fd).unwrap();
    }

    #[test]
    fn cur_offset_reads_resolve_and_advance() {
        let (_root, mut fs) = fs("cur");
        write(&mut fs, "/f", b"hello world");
        let fd = fs.open_raw_impl(Path::new("/f"), libc::O_RDWR, 0).unwrap();
        assert_eq!(fs.seek_raw_impl(&fd, 0, SeekFrom::End).unwrap(), 11);

        let w = fs
            .vwrite_impl(&borrow_writes(&[WriteOp::new(
                fd.clone(),
                VfOffset::Cur,
                b"XY".to_vec(),
            )]))
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        assert_eq!(w[0].offset, 11); // resolved current position
        let w = fs
            .vwrite_impl(&borrow_writes(&[WriteOp::new(
                fd.clone(),
                VfOffset::Cur,
                b"Z".to_vec(),
            )]))
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        assert_eq!(w[0].offset, 13);

        let r = fs
            .vread_impl(&[ReadOp::new(fd.clone(), VfOffset::Cur, 100)])
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        assert_eq!(r[0].offset, 14); // resolved, not the Cur sentinel
        assert!(r[0].data.is_empty());
        assert!(r[0].eof);
        fs.close_impl(&fd).unwrap();
    }

    #[cfg(feature = "test-faults")]
    #[test]
    fn path_close_error_reports_confirmed_write_without_replaying_siblings() {
        use vfsi_core::internal::faults::{FaultScript, OpenFaultPoint};
        let (root, mut backend) = fs("path-close");
        let script = std::sync::Arc::new(FaultScript::one(
            OpenFaultPoint::BeforePathClose,
            std::io::Error::from_raw_os_error(libc::EIO),
        ));
        backend.set_fault_injector(script.clone());
        let paths = ["/a/", "/a", "/b", "/", "/child/.."].map(FileOperand::from_path);
        let writes = paths
            .each_ref()
            .map(|file| WriteOp::new(file, VfOffset::At(0), &b"data"[..]).with_creation());
        let outcomes = backend.vwrite_impl(&writes).unwrap();
        assert_eq!(
            outcomes[0].as_ref().unwrap_err().state(),
            FailureState::NotAttempted
        );
        let error = outcomes[1].as_ref().unwrap_err();
        assert_eq!(error.state(), FailureState::Failed);
        assert_eq!(error.cause().raw_os_error(), Some(libc::EIO));
        assert_eq!(
            error.progress(),
            Some(&IoProgress::Write { bytes_written: 4 })
        );
        assert!(outcomes[2].is_ok());
        for outcome in &outcomes[3..] {
            assert_eq!(
                outcome.as_ref().unwrap_err().cause().raw_os_error(),
                Some(libc::EISDIR)
            );
        }
        assert!(script.is_consumed());
        for path in ["a", "b"] {
            assert_eq!(std::fs::read(root.0.join(path)).unwrap(), b"data");
        }
    }

    #[test]
    fn borrowed_write_and_direct_read_into_preserve_offsets_and_eof() {
        let (_root, mut fs) = fs("borrowed-io");
        let file = FileOperand::from_path("/f");
        let write: WriteOp<&FileOperand, &[u8]> =
            WriteOp::new(&file, VfOffset::At(0), &b"hello"[..]).with_creation();
        let written = fs
            .vwrite_impl(&[write])
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        assert_eq!(written[0].bytes_written, 5);
        assert!(!written[0].stable, "path writes are buffered, not durable");

        let reads = [ReadOp::at(file.clone(), 0, 3), ReadOp::at(file, 3, 5)];
        let mut first = [0u8; 3];
        let mut second = [0u8; 5];
        let results = fs
            .vread_into_impl(&reads, &mut [&mut first, &mut second])
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), reads.len())
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        assert_eq!(
            (results[0].offset, results[0].bytes_read, results[0].eof),
            (0, 3, false)
        );
        assert_eq!(
            (results[1].offset, results[1].bytes_read, results[1].eof),
            (3, 2, false)
        );
        assert_eq!(&first, b"hel");
        assert_eq!(&second[..2], b"lo");
    }

    #[test]
    fn end_offset_writes_append_and_reads_at_end() {
        let (_root, mut fs) = fs("end");
        write(&mut fs, "/f", b"hello world");

        let fd = fs.open_raw_impl(Path::new("/f"), libc::O_RDWR, 0).unwrap();
        let w = fs
            .vwrite_impl(&borrow_writes(&[WriteOp::new(
                fd.clone(),
                VfOffset::End,
                b"!".to_vec(),
            )]))
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        assert_eq!(w[0].offset, 11);
        assert_eq!(fs.seek_raw_impl(&fd, 0, SeekFrom::Cur).unwrap(), 0);
        let next = fs
            .writev_one(WriteOp::new(&fd, VfOffset::Cur, b"H".as_slice()))
            .unwrap();
        assert_eq!(next.offset, 0);
        assert_eq!(fs.seek_raw_impl(&fd, 0, SeekFrom::Cur).unwrap(), 1);
        fs.close_impl(&fd).unwrap();

        // A read positioned at End starts at the file size, so it is at EOF.
        let r = fs
            .vread_impl(&[ReadOp::new(FileOperand::from_path("/f"), VfOffset::End, 5)])
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        assert_eq!(r[0].offset, 12); // the resolved start is the file size
        assert!(r[0].data.is_empty());
        assert!(r[0].eof);

        let r = fs
            .vread_impl(&[ReadOp::new(
                FileOperand::from_path("/f"),
                VfOffset::End,
                100,
            )])
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        assert!(r[0].eof);
        assert_eq!(fs.stat_impl(Path::new("/f")).unwrap().size, 12);
    }

    #[test]
    fn writev_truncate_removes_stale_tail() {
        let (_root, mut fs) = fs("writev-truncate");
        write(&mut fs, "/f", b"longer-than-needed");
        fs.vwrite_impl(&borrow_writes(&[WriteOp::at(
            FileOperand::from_path("/f"),
            0,
            b"hi".to_vec(),
        )
        .with_truncate()]))
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        // O_TRUNC semantics: the stale tail is gone.
        assert_eq!(
            fs.read_raw_impl(&FileOperand::from_path("/f"), 0, 100)
                .unwrap(),
            b"hi"
        );

        // A plain overwrite keeps the tail (pwrite semantics).
        write(&mut fs, "/g", b"abcdef");
        fs.vwrite_impl(&borrow_writes(&[WriteOp::at(
            FileOperand::from_path("/g"),
            0,
            b"xy".to_vec(),
        )]))
        .and_then(|outcomes| {
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                .map_err(vfsi_core::IndexedError::into_cause)
        })
        .unwrap();
        assert_eq!(
            fs.read_raw_impl(&FileOperand::from_path("/g"), 0, 100)
                .unwrap(),
            b"xycdef"
        );
    }

    #[test]
    fn eof_is_only_true_at_end() {
        let (_root, mut fs) = fs("eof");
        write(&mut fs, "/f", b"abc");

        let r = fs
            .vread_impl(&[ReadOp::at(FileOperand::from_path("/f"), 0, 3)])
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        assert_eq!(r[0].data, b"abc");
        assert!(!r[0].eof);

        let r = fs
            .vread_impl(&[ReadOp::at(FileOperand::from_path("/f"), 0, 4)])
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        assert_eq!(r[0].data, b"abc");
        assert!(!r[0].eof, "short progress alone does not establish EOF");

        let r = fs
            .vread_impl(&[ReadOp::at(FileOperand::from_path("/f"), 3, 1)])
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        assert!(r[0].data.is_empty());
        assert!(r[0].eof);

        // Zero-length reads never report EOF.
        for offset in [0, 3, 4] {
            let r = fs
                .vread_impl(&[ReadOp::at(FileOperand::from_path("/f"), offset, 0)])
                .and_then(|outcomes| {
                    vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                        .map_err(vfsi_core::IndexedError::into_cause)
                })
                .unwrap();
            assert!(r[0].data.is_empty());
            assert!(!r[0].eof);
        }
    }

    #[test]
    fn fseek_takes_shared_ref_and_works() {
        let (_root, mut fs) = fs("fseek");
        write(&mut fs, "/f", b"hello world");
        let fd = fs.open_raw_impl(Path::new("/f"), 0, 0).unwrap();

        assert_eq!(fs.seek_raw_impl(&fd, 6, SeekFrom::Set).unwrap(), 6);
        let r = fs
            .vread_impl(&[ReadOp::new(fd.clone(), VfOffset::Cur, 5)])
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        assert_eq!(r[0].data, b"world");

        assert_eq!(fs.seek_raw_impl(&fd, -5, SeekFrom::End).unwrap(), 6);
        assert_eq!(fs.seek_raw_impl(&fd, 0, SeekFrom::Cur).unwrap(), 6);
        assert_eq!(
            fs.seek_raw_impl(&fd, -100, SeekFrom::Set)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        fs.close_impl(&fd).unwrap();
    }

    #[test]
    fn offset_overflow_is_reported_without_io_or_cursor_wraparound() {
        let (root, mut fs) = fs("offset-overflow");
        write(&mut fs, "/f", b"x");
        let fd = fs.open_raw_impl(Path::new("/f"), libc::O_RDWR, 0).unwrap();
        fs.seek_raw_impl(&fd, 1, SeekFrom::Set).unwrap();

        let error = fs
            .vwrite_impl(&borrow_writes(&[WriteOp::at(
                fd.clone(),
                u64::MAX,
                b"xx".to_vec(),
            )]))
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap_err();
        assert_eq!(test_native_code(&(error)), libc::EOVERFLOW as u32);
        assert_eq!(fs.seek_raw_impl(&fd, 0, SeekFrom::Cur).unwrap(), 1);
        assert_eq!(std::fs::metadata(root.0.join("f")).unwrap().len(), 1);
        assert_eq!(std::fs::read(root.0.join("f")).unwrap(), b"x");

        fs.seek_raw_impl(&fd, i64::MAX, SeekFrom::Set).unwrap();
        let error = fs.seek_raw_impl(&fd, 1, SeekFrom::Cur).unwrap_err();
        assert_eq!(test_native_code(&(error)), libc::EOVERFLOW as u32);
        assert_eq!(fs.seek_raw_impl(&fd, 0, SeekFrom::Cur).unwrap(), i64::MAX);
        assert_eq!(std::fs::metadata(root.0.join("f")).unwrap().len(), 1);
        assert_eq!(std::fs::read(root.0.join("f")).unwrap(), b"x");
        fs.close_impl(&fd).unwrap();
    }

    #[test]
    fn typed_unlink_preserves_directory_qualified_files_and_links() {
        let (root, mut backend) = fs("typed-unlink");
        std::fs::write(root.0.join("victim"), b"keep").unwrap();
        std::os::unix::fs::symlink("victim", root.0.join("link")).unwrap();
        std::fs::write(root.0.join("valid"), b"remove").unwrap();
        let files = ["/victim/", "/link/", "/valid"].map(FileOperand::from_path);
        let results = backend.remove_entries(&files, Some(false)).unwrap();
        for result in &results[..2] {
            let error = result.as_ref().unwrap_err();
            assert_eq!(error.state(), vfsi_core::FailureState::NotAttempted);
            assert_eq!(error.cause().raw_os_error(), Some(libc::ENOTDIR));
        }
        assert!(results[2].is_ok());
        assert!(!root.0.join("valid").exists());
        assert!(root.0.join("link").is_symlink());
        assert_eq!(std::fs::read(root.0.join("victim")).unwrap(), b"keep");
    }

    #[test]
    fn raw_file_paths_require_regular_file_syntax() {
        let (_root, mut backend) = fs("raw-file-intent");
        vfsi_sync::test_support::raw_file_path_intent(&mut backend, Path::new("/"));
    }

    #[test]
    fn adb_layout_overflow_fails_before_creating_the_file() {
        let (_root, mut fs) = fs("adb-overflow");
        for (count, stride) in [(2, 2), (usize::MAX, 1)] {
            let pattern = Adb::blocknum_only("/overflow", u64::MAX, stride, count, 0, 0);
            let error = fs.vwrite_adb_impl(&[pattern]).unwrap_err();
            assert_eq!(test_native_code(&(error)), libc::EOVERFLOW as u32);
            assert!(!fs.exists_impl(Path::new("/overflow")).unwrap());
        }
    }

    #[test]
    fn adb_native_offset_preflight_checks_last_written_field_before_open() {
        let (root, mut backend) = fs("adb-native-offset");
        let max = i64::MAX as u64;
        let mut pattern = Adb::blocknum_only("/pattern", max, 2, 1, 0, 0);
        pattern.adb_reloff_blocknum = None;
        pattern.adb_reloff_pattern = Some(0);
        pattern.adb_pattern_data = vec![1];
        for request in [
            Adb::blocknum_only("/single", max, 2, 1, 0, 0),
            Adb::blocknum_only("/last", max - 16, 16, 2, 0, 0),
            pattern.clone(),
        ] {
            let path = root.0.join(request.path.strip_prefix("/").unwrap());
            let result = backend.vwrite_adb_impl(&[request]);
            assert!(result.is_err());
            assert!(!path.exists());
        }
        pattern.adb_offset = max + 1;
        pattern.adb_pattern_data.clear();
        assert_eq!(backend.vwrite_adb_impl(&[pattern]).unwrap(), [1]);
        assert_eq!(std::fs::read(root.0.join("pattern")).unwrap(), b"");
    }

    // ------------------------------------------------------------------
    // FileOperand base/cwd resolution is honored by every path-taking method
    // ------------------------------------------------------------------

    #[test]
    fn chdir_preserves_lookup_errors_and_keeps_the_previous_cwd() {
        let (root, mut fs) = fs("cwd-errors");
        fs.mkdir_raw_impl(Path::new("/sub"), 0o755).unwrap();
        write(&mut fs, "/sub/file", b"x");
        std::os::unix::fs::symlink("missing", root.0.join("sub/dangling")).unwrap();
        fs.chdir(Path::new("/sub")).unwrap();

        for (path, errno) in [
            ("missing", ERR_NOENT),
            ("dangling", ERR_NOENT),
            ("file", ERR_NOTDIR),
        ] {
            let error = fs.chdir(Path::new(path)).unwrap_err();
            assert_eq!(test_native_code(&error), errno);
            assert_eq!(fs.getcwd(), Path::new("/sub"));
        }
    }

    #[test]
    fn chdir_checks_search_permission_without_requiring_read_permission() {
        use std::os::unix::fs::PermissionsExt;

        let (root, mut fs) = fs("cwd-permission");
        let target = root.0.join("dir");
        std::fs::create_dir(&target).unwrap();
        for mode in [0, 0o100] {
            fs.chdir(Path::new("/")).unwrap();
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode)).unwrap();
            let expected = std::fs::metadata(target.join("."));
            let result = fs.chdir(Path::new("dir"));
            // Restore access even when the assertions fail.
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
            match expected {
                Ok(_) => {
                    result.unwrap();
                    assert_eq!(fs.getcwd(), Path::new("/dir"));
                }
                Err(error) => {
                    assert_eq!(error.raw_os_error(), Some(libc::EACCES));
                    assert_eq!(result.unwrap_err().raw_os_error(), error.raw_os_error());
                    assert_eq!(fs.getcwd(), Path::new("/"));
                }
            }
        }
    }

    #[test]
    fn cwd_relative_unlink_targets_cwd() {
        let (_root, mut fs) = fs("cwd-unlink");
        fs.mkdir_raw_impl(Path::new("/sub"), 0o755).unwrap();
        fs.chdir(Path::new("sub")).unwrap();

        write(&mut fs, "a", b"x"); // cwd-relative write
        fs.unlink_impl(Path::new("a")).unwrap();

        // The file was removed from sub/, not from the root.
        assert!(!fs.exists_impl(Path::new("a")).unwrap());
        assert_eq!(
            test_native_code(&(fs.lstat_impl(Path::new("/a")).unwrap_err())),
            ERR_NOENT
        );
    }

    #[test]
    fn renamev_honors_path_base() {
        let (_root, mut fs) = fs("rename-base");
        fs.mkdir_raw_impl(Path::new("/sub"), 0o755).unwrap();
        write(&mut fs, "/src", b"1");
        write(&mut fs, "/sub/src2", b"2");
        fs.chdir(Path::new("sub")).unwrap();

        // base Abs with a non-slash path is root-relative even after chdir.
        let abs_src = FileOperand::Path {
            base: VfPathBase::Abs,
            path: PathBuf::from("src"),
        };
        let abs_dst = FileOperand::Path {
            base: VfPathBase::Abs,
            path: PathBuf::from("dst"),
        };
        {
            let rename_pairs = &[(abs_src, abs_dst)];
            vfsi_core::internal::collect_vec_result(
                fs.vrename_impl(rename_pairs),
                rename_pairs.len(),
            )
            .map(|_| ())
        }
        .unwrap();
        assert!(!fs.exists_impl(Path::new("/src")).unwrap());
        assert!(fs.exists_impl(Path::new("/dst")).unwrap());

        // base Cwd resolves against the cwd.
        let cwd_src = FileOperand::Path {
            base: VfPathBase::Cwd,
            path: PathBuf::from("src2"),
        };
        let cwd_dst = FileOperand::Path {
            base: VfPathBase::Cwd,
            path: PathBuf::from("dst2"),
        };
        {
            let rename_pairs = &[(cwd_src, cwd_dst)];
            vfsi_core::internal::collect_vec_result(
                fs.vrename_impl(rename_pairs),
                rename_pairs.len(),
            )
            .map(|_| ())
        }
        .unwrap();
        assert!(!fs.exists_impl(Path::new("/sub/src2")).unwrap());
        assert!(fs.exists_impl(Path::new("/sub/dst2")).unwrap());
    }

    #[test]
    fn no_replace_empty_vector_is_a_noop() {
        let (_root, mut fs) = fs("rename-noreplace-empty");
        assert!(
            fs.vrename_with_options_impl(&[], vfsi_core::api::RenameMode::NoReplace)
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unsupported_rename_flags_are_distinguished_from_invalid_directory_moves() {
        use std::io::ErrorKind as K;
        for (code, source_dir, dest_dir, source, destination, expected) in [
            (
                libc::ENOSYS,
                false,
                false,
                "/source",
                "/target",
                K::Unsupported,
            ),
            (
                libc::EOPNOTSUPP,
                false,
                false,
                "/source",
                "/target",
                K::Unsupported,
            ),
            (
                libc::EINVAL,
                false,
                false,
                "/source",
                "/target",
                K::Unsupported,
            ),
            (
                libc::EINVAL,
                true,
                false,
                "/source",
                "/source/child",
                K::InvalidInput,
            ),
            (
                libc::EINVAL,
                false,
                true,
                "/target/child",
                "/target",
                K::InvalidInput,
            ),
            (
                libc::EACCES,
                false,
                false,
                "/source",
                "/target",
                K::PermissionDenied,
            ),
        ] {
            let error = crate::rename_error(
                std::io::Error::from_raw_os_error(code),
                3,
                source_dir,
                dest_dir,
                Path::new(source),
                Path::new(destination),
            );
            assert_eq!(error.kind(), expected, "errno {code}");
            if expected == K::Unsupported {
                assert_eq!(vfsi_core::native_status(&(error)), None);
                assert_eq!(
                    vfsi_core::internal::errors::to_errno(&(error)),
                    libc::EOPNOTSUPP
                );
            } else {
                assert_eq!(
                    vfsi_core::native_status(&(error)),
                    Some(vfsi_core::StatusCode::Errno(code as u32))
                );
                assert_eq!(error.raw_os_error(), Some(code));
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn no_replace_preserves_invalid_self_directory_rename() {
        let (_root, mut fs) = fs("rename-noreplace-self");
        fs.mkdir_raw_impl(Path::new("/source"), 0o755).unwrap();
        fs.mkdir_raw_impl(Path::new("/source/child"), 0o755)
            .unwrap();
        let error = {
            let rename_pairs = &[(
                FileOperand::from_path("/source"),
                FileOperand::from_path("/source/child/moved"),
            )];
            vfsi_core::internal::collect_vec_result(
                fs.vrename_with_options_impl(rename_pairs, vfsi_core::api::RenameMode::NoReplace),
                rename_pairs.len(),
            )
            .map(|_| ())
        }
        .unwrap_err();
        assert_eq!(test_native_code(error.cause()), libc::EINVAL as u32);
    }

    #[test]
    fn vf_path_rejects_descriptors() {
        let (_root, mut fs) = fs("vf-path");
        write(&mut fs, "/f", b"x");
        let fd = fs.open_raw_impl(Path::new("/f"), 0, 0).unwrap();
        assert_eq!(
            fs.vf_path(&fd).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        fs.close_impl(&fd).unwrap();
    }

    #[test]
    fn vf_file_cwd_and_cwd_path_resolution() {
        let (_root, mut fs) = fs("cwd-variants");
        fs.mkdir_raw_impl(Path::new("/sub"), 0o755).unwrap();
        write(&mut fs, "/sub/f", b"x");

        // `cwd()` is the cwd itself; `cwd_path` is relative to it.
        assert_eq!(fs.vf_path(&FileOperand::cwd()).unwrap(), Path::new(""));
        assert_eq!(
            FileOperand::cwd_path("f").path(),
            Some(std::path::Path::new("f"))
        );
        fs.chdir(Path::new("/sub")).unwrap();
        assert_eq!(fs.vf_path(&FileOperand::cwd()).unwrap(), Path::new("sub"));
        assert_eq!(
            fs.vf_path(&FileOperand::cwd_path("f")).unwrap(),
            Path::new("sub/f")
        );

        // The cwd is a stat target but not a file for read/write.
        let mut a = VfAttrs {
            file: FileOperand::cwd(),
            masks: AttrMask::stat(),
            ..VfAttrs::default()
        };
        fs.vgetattrs_impl(std::slice::from_mut(&mut a)).unwrap();
        assert_eq!(a.ftype, VfType::Directory);
        assert_eq!(
            test_native_code(
                &(fs.vread_impl(&[ReadOp::new(FileOperand::cwd(), VfOffset::At(0), 1)])
                    .and_then(|outcomes| {
                        vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                            .map_err(vfsi_core::IndexedError::into_cause)
                    })
                    .unwrap_err())
            ),
            ERR_ISDIR
        );
    }

    // ------------------------------------------------------------------
    // Dummy root sandbox: `..` and symlinks cannot escape the root
    // ------------------------------------------------------------------

    #[test]
    fn dummy_root_clamps_dotdot() {
        let (root, mut fs) = fs("sandbox-dotdot");

        // Writing through ".." lands inside the root, not in its parent.
        fs.vwrite_impl(&borrow_writes(&[WriteOp::at(
            FileOperand::from_path("/../escape"),
            0,
            b"x".to_vec(),
        )
        .with_creation()]))
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        assert!(fs.exists_impl(Path::new("/escape")).unwrap());
        assert!(!root.sibling("escape").exists());

        // "/.." and "/../../x" stay under the root.
        let st = fs.stat_impl(Path::new("/..")).unwrap();
        assert_eq!(st.ftype, VfType::Directory);
        fs.vwrite_impl(&borrow_writes(&[WriteOp::at(
            FileOperand::from_path("/../sub1/../../sub2"),
            0,
            b"y".to_vec(),
        )
        .with_creation()]))
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        assert!(fs.exists_impl(Path::new("/sub2")).unwrap());
        assert!(!root.sibling("sub2").exists());

        // A lexical "a/../b" path resolves to b.
        write(&mut fs, "/a", b"");
        {
            let rename_pairs = &[(
                FileOperand::from_path("/a"),
                FileOperand::from_path("/x/../b"),
            )];
            vfsi_core::internal::collect_vec_result(
                fs.vrename_impl(rename_pairs),
                rename_pairs.len(),
            )
            .map(|_| ())
        }
        .unwrap();
        assert!(fs.exists_impl(Path::new("/b")).unwrap());
        assert!(!fs.exists_impl(Path::new("/x")).unwrap());
    }

    #[test]
    fn dummy_root_resolves_absolute_symlink_targets_inside_root() {
        let (root, mut fs) = fs("sandbox-symlink");
        write(&mut fs, "/target", b"inside");

        // An absolute target is chroot-relative: "/target" is the root's
        // "target", so reads through the link work.
        fs.symlink_raw_impl(Path::new("/target"), Path::new("/abs-link"))
            .unwrap();
        assert_eq!(
            fs.read_raw_impl(&FileOperand::from_path("/abs-link"), 0, 6)
                .unwrap(),
            b"inside"
        );
        // ".." components in an absolute target are clamped at the root.
        fs.symlink_raw_impl(Path::new("/../target"), Path::new("/dotdot-link"))
            .unwrap();
        assert_eq!(
            fs.read_raw_impl(&FileOperand::from_path("/dotdot-link"), 0, 6)
                .unwrap(),
            b"inside"
        );

        // An OS-absolute path (e.g. the root's parent) is treated as a
        // root-relative path: it cannot escape or touch the outside file.
        let outside = root.sibling("outside-target");
        std::fs::write(&outside, b"outside").unwrap();
        let inside_target = root.0.join(
            outside
                .strip_prefix("/")
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        );
        fs.symlink_raw_impl(Path::new(&outside), Path::new("/evil"))
            .unwrap();
        assert_eq!(
            test_native_code(
                &(fs.vread_impl(&[ReadOp::at(FileOperand::from_path("/evil"), 0, 8)])
                    .and_then(|outcomes| {
                        vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                            .map_err(vfsi_core::IndexedError::into_cause)
                    })
                    .unwrap_err())
            ),
            ERR_NOENT,
            "resolves inside the root where nothing exists yet"
        );
        assert_eq!(std::fs::read(&outside).unwrap(), b"outside");

        // Creating through a chroot-relative absolute target lands inside the
        // root.
        fs.mkdir_raw_impl(Path::new("/subdir"), 0o755).unwrap();
        fs.symlink_raw_impl(Path::new("/subdir/created-inside"), Path::new("/evil3"))
            .unwrap();
        fs.vwrite_impl(&borrow_writes(&[WriteOp::at(
            FileOperand::from_path("/evil3"),
            0,
            b"x".to_vec(),
        )
        .with_creation()]))
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        assert_eq!(
            fs.read_raw_impl(&FileOperand::from_path("/subdir/created-inside"), 0, 1)
                .unwrap(),
            b"x"
        );

        // The link itself can still be inspected and removed (no-follow).
        assert_eq!(
            fs.lstat_impl(Path::new("/abs-link")).unwrap().ftype,
            VfType::Symlink
        );
        fs.readlink_raw_impl(Path::new("/abs-link")).unwrap();
        fs.unlink_impl(Path::new("/abs-link")).unwrap();

        // A dangling symlink to an absolute path still cannot touch the
        // outside of the root when creating through it.
        let dangling = root.sibling("never-created");
        fs.symlink_raw_impl(Path::new(&dangling), Path::new("/evil2"))
            .unwrap();
        assert_eq!(
            test_native_code(
                &(fs.vwrite_impl(&borrow_writes(&[WriteOp::at(
                    FileOperand::from_path("/evil2"),
                    0,
                    b"x".to_vec()
                )
                .with_creation()]))
                    .and_then(|outcomes| {
                        vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                            .map_err(vfsi_core::IndexedError::into_cause)
                    })
                    .unwrap_err())
            ),
            ERR_NOENT,
            "the chroot-relative target's parent does not exist"
        );
        assert!(!dangling.exists());
        assert!(!inside_target.exists(), "nothing was created inside either");

        // A dangling relative symlink whose target is inside the root is
        // created through (POSIX O_CREAT semantics).
        fs.symlink_raw_impl(Path::new("internal-target"), Path::new("/ok-link"))
            .unwrap();
        fs.vwrite_impl(&borrow_writes(&[WriteOp::at(
            FileOperand::from_path("/ok-link"),
            0,
            b"z".to_vec(),
        )
        .with_creation()]))
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        assert_eq!(
            fs.read_raw_impl(&FileOperand::from_path("/internal-target"), 0, 1)
                .unwrap(),
            b"z"
        );
    }

    #[test]
    fn no_follow_operations_reject_symlinked_parent_escape() {
        let (root, mut fs) = fs("sandbox-parent-link");
        let outside = TempRoot::new("sandbox-outside");
        std::fs::create_dir_all(&outside.0).unwrap();
        std::fs::write(outside.0.join("victim"), b"outside").unwrap();
        std::os::unix::fs::symlink("victim", outside.0.join("link")).unwrap();
        std::os::unix::fs::symlink(&outside.0, root.0.join("pivot")).unwrap();

        for error in [
            {
                let remove_files = &[FileOperand::from_path("/pivot/victim")];
                vfsi_core::internal::collect_vec_result(
                    fs.vremove_impl(remove_files),
                    remove_files.len(),
                )
                .map(|_| ())
            }
            .unwrap_err()
            .into_cause(),
            {
                let rename_pairs = &[(
                    FileOperand::from_path("/pivot/victim"),
                    FileOperand::from_path("/renamed"),
                )];
                vfsi_core::internal::collect_vec_result(
                    fs.vrename_impl(rename_pairs),
                    rename_pairs.len(),
                )
                .map(|_| ())
            }
            .unwrap_err()
            .into_cause(),
            fs.listdir_impl(Path::new("/pivot"), AttrMask::stat(), 0, false)
                .unwrap_err(),
            fs.vreadlink_impl(&[Path::new("/pivot/link")])
                .unwrap()
                .remove(0)
                .unwrap_err()
                .into_cause(),
            fs.vhardlink_impl(&[Path::new("/pivot/victim")], &[Path::new("/hard")])
                .and_then(|outcomes| {
                    vfsi_core::internal::collect_vec_result(Ok(outcomes), 1)
                        .map(|_| ())
                        .map_err(vfsi_core::IndexedError::into_cause)
                })
                .unwrap_err(),
            fs.lstat_impl(Path::new("/pivot/victim")).unwrap_err(),
        ] {
            assert!([ERR_ACCES, ERR_NOENT].contains(&test_native_code(&error)));
        }
        assert_eq!(std::fs::read(outside.0.join("victim")).unwrap(), b"outside");
        assert!(!root.0.join("renamed").exists());
        assert!(!root.0.join("hard").exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn anchored_no_follow_path_survives_parent_replacement() {
        let (root, fs) = fs("sandbox-parent-race");
        let outside = TempRoot::new("sandbox-race-outside");
        std::fs::create_dir_all(root.0.join("inside")).unwrap();
        std::fs::create_dir_all(&outside.0).unwrap();
        std::fs::write(root.0.join("inside/victim"), b"inside").unwrap();
        std::fs::write(outside.0.join("victim"), b"outside").unwrap();

        let anchored = fs.no_follow_path(&root.0.join("inside/victim")).unwrap();
        std::fs::rename(root.0.join("inside"), root.0.join("moved")).unwrap();
        std::os::unix::fs::symlink(&outside.0, root.0.join("inside")).unwrap();

        std::fs::remove_file(&anchored).unwrap();
        assert!(!root.0.join("moved/victim").exists());
        assert_eq!(std::fs::read(outside.0.join("victim")).unwrap(), b"outside");
    }

    #[test]
    fn portable_fallback_create_keeps_parent_directory_anchored() {
        let (root, backend) = fs("sandbox-portable-parent-race");
        let outside = TempRoot::new("sandbox-portable-race-outside");
        std::fs::create_dir_all(root.0.join("inside")).unwrap();
        std::fs::create_dir_all(&outside.0).unwrap();

        let anchored = backend
            .no_follow_path_fallback(&root.0.join("inside/new"))
            .unwrap();
        std::fs::rename(root.0.join("inside"), root.0.join("moved")).unwrap();
        std::os::unix::fs::symlink(&outside.0, root.0.join("inside")).unwrap();

        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        PosixBackend::set_positioned_write_flags(&anchored, &mut options);
        options.open(&anchored).unwrap();

        assert!(root.0.join("moved/new").exists());
        assert!(!outside.0.join("new").exists());
    }

    #[test]
    fn directory_listing_pins_final_directory_before_enumeration() {
        let (root, backend) = fs("sandbox-directory-final-race");
        let outside = TempRoot::new("sandbox-directory-final-outside");
        std::fs::create_dir_all(root.0.join("inside")).unwrap();
        std::fs::create_dir_all(&outside.0).unwrap();
        std::fs::write(root.0.join("inside/internal-entry"), b"in").unwrap();
        std::fs::write(outside.0.join("outside-entry"), b"out").unwrap();

        let anchored = backend
            .open_listing_directory(&root.0.join("inside"), false)
            .unwrap();
        std::fs::rename(root.0.join("inside"), root.0.join("moved")).unwrap();
        std::os::unix::fs::symlink(&outside.0, root.0.join("inside")).unwrap();

        let names: Vec<_> = std::fs::read_dir(&anchored)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from("internal-entry")]);
        assert!(
            backend
                .open_listing_directory(&root.0.join("inside"), false)
                .is_err(),
            "a symlink in the final directory component must be rejected"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn following_chown_rejects_a_missing_leaf_replaced_by_an_escaping_symlink() {
        use std::os::unix::fs::MetadataExt;
        let (root, fs) = fs("chown-missing-leaf-race");
        let outside = TempRoot::new("chown-outside");
        std::fs::create_dir_all(&outside.0).unwrap();
        let victim = outside.0.join("victim");
        std::fs::write(&victim, b"outside").unwrap();
        let before = std::fs::metadata(&victim).unwrap();
        let uid = if unsafe { libc::geteuid() } == 0 {
            10001
        } else {
            before.uid()
        };
        let update = VfAttrs {
            masks: AttrMask::UID,
            uid,
            ..VfAttrs::default()
        };
        let missing = root.0.join("missing");
        let anchored = fs.real_path(&missing).unwrap();
        assert!(anchored.nofollow_on_open);
        // Insert the leaf after resolution; the host kernel would follow this
        // absolute target outside the configured client root.
        std::os::unix::fs::symlink(&victim, &missing).unwrap();
        let error = PosixBackend::chown_path(&update, &anchored, true, 3).unwrap_err();
        assert_eq!(test_native_code(&(error)), ERR_NOENT);
        let after = std::fs::metadata(&victim).unwrap();
        assert_eq!((after.uid(), after.gid()), (before.uid(), before.gid()));
        assert_eq!(std::fs::read(&victim).unwrap(), b"outside");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn following_chown_keeps_an_existing_target_pinned_after_replacement() {
        use std::os::unix::fs::MetadataExt;
        let (root, fs) = fs("chown-existing-leaf-race");
        let outside = TempRoot::new("chown-existing-outside");
        std::fs::create_dir_all(&outside.0).unwrap();
        let victim = outside.0.join("victim");
        std::fs::write(&victim, b"outside").unwrap();
        let before = std::fs::metadata(&victim).unwrap();
        let uid = if unsafe { libc::geteuid() } == 0 {
            10001
        } else {
            before.uid()
        };
        let update = VfAttrs {
            masks: AttrMask::UID,
            uid,
            ..VfAttrs::default()
        };
        let original = root.0.join("file");
        let moved = root.0.join("moved");
        std::fs::write(&original, b"inside").unwrap();
        let anchored = fs.real_path(&original).unwrap();
        assert!(!anchored.nofollow_on_open);
        std::fs::rename(&original, &moved).unwrap();
        std::os::unix::fs::symlink(&victim, &original).unwrap();
        PosixBackend::chown_path(&update, &anchored, true, 0).unwrap();
        assert_eq!(std::fs::metadata(&moved).unwrap().uid(), uid);
        let after = std::fs::metadata(&victim).unwrap();
        assert_eq!((after.uid(), after.gid()), (before.uid(), before.gid()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn anchored_create_cannot_be_redirected_after_resolution() {
        let (root, fs) = fs("sandbox-create-race");
        let outside = TempRoot::new("sandbox-create-outside");
        std::fs::create_dir_all(root.0.join("inside")).unwrap();
        std::fs::create_dir_all(&outside.0).unwrap();
        std::fs::write(outside.0.join("new"), b"outside").unwrap();

        let anchored = fs.real_path(root.0.join("inside/new")).unwrap();
        std::fs::rename(root.0.join("inside"), root.0.join("moved")).unwrap();
        std::os::unix::fs::symlink(&outside.0, root.0.join("inside")).unwrap();
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        PosixBackend::set_positioned_write_flags(&anchored, &mut options);
        options.open(&anchored).unwrap();

        assert!(root.0.join("moved/new").exists());
        assert_eq!(std::fs::read(outside.0.join("new")).unwrap(), b"outside");
    }

    #[test]
    fn dummy_open_by_path_abs_is_root_relative() {
        let (_root, mut fs) = fs("open-abs");
        let fd = fs
            .open_path_impl(
                VfPathBase::Abs,
                Path::new("rel"),
                libc::O_CREAT | libc::O_RDWR,
                0o644,
            )
            .unwrap();
        fs.vwrite_impl(&borrow_writes(&[WriteOp::new(
            fd.clone(),
            VfOffset::At(0),
            b"x".to_vec(),
        )]))
        .and_then(|outcomes| {
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                .map_err(vfsi_core::IndexedError::into_cause)
        })
        .unwrap();
        fs.close_impl(&fd).unwrap();
        assert!(fs.exists_impl(Path::new("/rel")).unwrap());
    }

    #[test]
    fn dummy_reports_special_file_types() {
        let (root, mut fs) = fs("special-types");
        let real = root.0.join("fifo");
        let c = std::ffi::CString::new(real.to_str().unwrap()).unwrap();
        unsafe { libc::mkfifo(c.as_ptr(), 0o644) };

        let sock_path = root.0.join("sock");
        let sock_c = std::ffi::CString::new(sock_path.to_str().unwrap()).unwrap();
        let fd = unsafe {
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
            let mut addr: libc::sockaddr_un = std::mem::zeroed();
            addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
            let bytes = sock_c.as_bytes();
            for (i, b) in bytes.iter().take(107).enumerate() {
                addr.sun_path[i] = *b as libc::c_char;
            }
            libc::bind(
                fd,
                &addr as *const libc::sockaddr_un as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            );
            fd
        };
        assert!(fd >= 0);

        assert_eq!(
            fs.stat_impl(Path::new("/fifo")).unwrap().ftype,
            VfType::Fifo
        );
        assert_eq!(
            fs.lstat_impl(Path::new("/fifo")).unwrap().ftype,
            VfType::Fifo
        );
        assert_eq!(
            fs.stat_impl(Path::new("/sock")).unwrap().ftype,
            VfType::Socket
        );
        let listed = fs
            .listdir_impl(Path::new("/"), AttrMask::default(), 0, false)
            .unwrap();
        assert!(listed.iter().any(|e| e.ftype == VfType::Fifo));
        assert!(listed.iter().any(|e| e.ftype == VfType::Socket));

        unsafe { libc::close(fd) };
    }

    #[test]
    fn dummy_descriptor_sees_external_truncation() {
        let (root, mut fs) = fs("ext-trunc");
        write(&mut fs, "/f", b"0123456789");
        let fd = fs.open_raw_impl(Path::new("/f"), libc::O_RDWR, 0).unwrap();
        let real = root.0.join("f");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&real)
            .unwrap()
            .set_len(3)
            .unwrap();
        let r = fs
            .vread_impl(&[ReadOp::new(fd.clone(), VfOffset::At(0), 10)])
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        assert_eq!(r[0].data, b"012", "descriptor sees the new size");
        fs.close_impl(&fd).unwrap();
    }

    #[test]
    fn dummy_cwd_dotdot_stays_in_root() {
        let (root, mut fs) = fs("cwd-dotdot");
        fs.mkdir_raw_impl(Path::new("/a"), 0o755).unwrap();
        fs.chdir(Path::new("/a")).unwrap();

        fs.vwrite_impl(&borrow_writes(&[WriteOp::at(
            FileOperand::from_path("../x"),
            0,
            b"1".to_vec(),
        )
        .with_creation()]))
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        fs.vwrite_impl(&borrow_writes(&[WriteOp::at(
            FileOperand::from_path("a/../y"),
            0,
            b"2".to_vec(),
        )
        .with_creation()]))
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        assert!(fs.exists_impl(Path::new("/x")).unwrap());
        // From cwd /a, "a/../y" resolves to /a/y (the ".." cancels the "a").
        assert!(fs.exists_impl(Path::new("/a/y")).unwrap());
        assert!(!fs.exists_impl(Path::new("/y")).unwrap());
        assert!(!root.sibling("x").exists());
        assert!(!root.sibling("y").exists());

        // ".." from the root clamps at the root instead of escaping.
        fs.chdir(Path::new("/")).unwrap();
        fs.vwrite_impl(&borrow_writes(&[WriteOp::at(
            FileOperand::from_path("../z"),
            0,
            b"3".to_vec(),
        )
        .with_creation()]))
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();
        assert!(fs.exists_impl(Path::new("/z")).unwrap());
        assert!(!root.sibling("z").exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn to_eof_copy_between_hardlink_aliases_is_rejected_without_growth() {
        const CHILD: &str = "VFSI_LOCAL_TO_EOF_SELF_COPY_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let (root, mut fs) = fs("self-copy-child");
            write(&mut fs, "/source", b"bounded-source");
            std::fs::hard_link(root.0.join("source"), root.0.join("alias")).unwrap();

            // Keep a regression to the old unbounded loop from filling the
            // test filesystem. The child exits on EFBIG/SIGXFSZ if it regresses.
            let limit = libc::rlimit {
                rlim_cur: 8 * 1024,
                rlim_max: 8 * 1024,
            };
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &limit) }, 0);
            let error = {
                let copy_pairs = &[ExtentPair::new("/source", 0, "/alias", 1, None)];
                vfsi_core::internal::collect_vec_result(
                    fs.vcopy_impl(copy_pairs, CopyOptions::new()),
                    copy_pairs.len(),
                )
                .map(|_| ())
            }
            .unwrap_err();
            assert_eq!(error.cause().kind(), std::io::ErrorKind::InvalidInput);
            assert_eq!(
                std::fs::read(root.0.join("source")).unwrap(),
                b"bounded-source"
            );
            assert_eq!(
                std::fs::metadata(root.0.join("source")).unwrap().len(),
                b"bounded-source".len() as u64
            );
            return;
        }

        let test_name = std::thread::current().name().unwrap().to_owned();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(test_name)
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("running 1 test"),
            "child did not select exactly this test: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            output.status.success(),
            "bounded self-copy child failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn finite_overlapping_copy_between_hardlink_aliases_is_rejected_before_mutation() {
        const CHUNK: usize = 1 << 20;
        let (root, mut fs) = fs("finite-self-copy");
        let original: Vec<u8> = (0..CHUNK * 2 + 16)
            .map(|index| (index % 251) as u8)
            .collect();
        std::fs::write(root.0.join("source"), &original).unwrap();
        std::fs::hard_link(root.0.join("source"), root.0.join("alias")).unwrap();

        let error = {
            let copy_pairs = &[ExtentPair::new(
                "/source",
                0,
                "/alias",
                1,
                Some((CHUNK + 16) as u64),
            )];
            vfsi_core::internal::collect_vec_result(
                fs.vcopy_data_impl(copy_pairs),
                copy_pairs.len(),
            )
            .map(|_| ())
        }
        .unwrap_err();
        assert_eq!(error.index(), Some(0));
        assert_eq!(error.cause().kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(std::fs::read(root.0.join("source")).unwrap(), original);
    }

    #[test]
    fn open_create_new_rejects_dangling_final_symlink() {
        let (root, mut fs) = fs("exclusive-dangling-symlink");
        fs.symlink_raw_impl(Path::new("missing-target"), Path::new("/dangling"))
            .unwrap();

        let error = fs
            .open_raw_impl(
                Path::new("/dangling"),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
                0o600,
            )
            .unwrap_err();

        assert_eq!(test_native_code(&(error)), libc::EEXIST as u32);
        assert!(std::fs::symlink_metadata(root.0.join("dangling")).is_ok());
        assert!(!root.0.join("missing-target").exists());
    }

    #[test]
    fn named_attr_syscalls_only_run_when_requested() {
        let (_root, mut fs) = fs("xattr-query-mask");
        write(&mut fs, "/f", b"x");

        crate::XATTR_QUERY_COUNT.with(|count| count.set(0));
        let mut attrs = VfAttrs {
            file: FileOperand::from_path("/f"),
            masks: AttrMask::MODE,
            ..VfAttrs::default()
        };
        fs.vgetattrs_impl(std::slice::from_mut(&mut attrs)).unwrap();
        assert_eq!(crate::XATTR_QUERY_COUNT.with(|count| count.get()), 0);
        assert!(!attrs.returned.contains(AttrMask::NAMED_ATTR));

        attrs.masks = AttrMask::NAMED_ATTR;
        fs.vgetattrs_impl(std::slice::from_mut(&mut attrs)).unwrap();
        assert_eq!(crate::XATTR_QUERY_COUNT.with(|count| count.get()), 1);
        assert!(attrs.returned.contains(AttrMask::NAMED_ATTR));
    }

    #[test]
    fn named_attr_query_errors_propagate_for_paths_and_handles() {
        let (_root, mut fs) = fs("xattr-query-error");
        write(&mut fs, "/f", b"x");
        let handle = fs
            .open_raw_impl(Path::new("/f"), libc::O_RDONLY, 0)
            .unwrap();

        for file in [FileOperand::from_path("/f"), handle.clone()] {
            let mut attrs = VfAttrs {
                file,
                masks: AttrMask::NAMED_ATTR,
                ..VfAttrs::default()
            };
            crate::XATTR_QUERY_ERROR.with(|error| error.set(Some(libc::EACCES)));
            let outcomes = fs.vgetattrs_impl(std::slice::from_mut(&mut attrs)).unwrap();
            let error = outcomes[0].as_ref().unwrap_err();
            assert_eq!(test_native_code(error.cause()), libc::EACCES as u32);
            assert_eq!(error.state(), FailureState::Failed);
            assert!(!attrs.returned.contains(AttrMask::NAMED_ATTR));
        }

        fs.close_impl(&handle).unwrap();
    }

    #[test]
    fn dummy_named_attr_detection() {
        use std::ffi::CString;
        let (root, mut fs) = fs("xattr");
        write(&mut fs, "/f", b"x");
        let fd = fs
            .open_raw_impl(Path::new("/f"), libc::O_RDONLY, 0)
            .unwrap();
        let mut descriptor = VfAttrs {
            file: fd.clone(),
            masks: AttrMask::NAMED_ATTR,
            ..VfAttrs::default()
        };
        fs.vgetattrs_impl(std::slice::from_mut(&mut descriptor))
            .unwrap();
        assert!(!descriptor.has_named_attr);
        assert!(descriptor.returned.contains(AttrMask::NAMED_ATTR));
        let real = root.0.join("f");
        let real = real.to_string_lossy().into_owned();
        let c = CString::new(real).unwrap();
        let name = CString::new("user.test").unwrap();
        let val = b"v";
        let rc = unsafe {
            libc::setxattr(
                c.as_ptr(),
                name.as_ptr(),
                val.as_ptr() as *const libc::c_void,
                val.len(),
                0,
            )
        };
        assert_eq!(rc, 0, "setxattr");

        let mut a = VfAttrs {
            file: FileOperand::from_path("/f"),
            masks: AttrMask::NAMED_ATTR,
            ..VfAttrs::default()
        };
        fs.vgetattrs_impl(std::slice::from_mut(&mut a)).unwrap();
        assert!(a.has_named_attr);
        assert!(a.returned.contains(AttrMask::NAMED_ATTR));
        for unlink in [false, true] {
            if unlink {
                std::fs::remove_file(root.0.join("moved")).unwrap();
            } else {
                std::fs::rename(root.0.join("f"), root.0.join("moved")).unwrap();
                std::fs::write(root.0.join("f"), b"replacement").unwrap();
            }
            // Both metadata variants must inspect the opened object, including
            // after unlink, rather than the replacement at its diagnostic path.
            for follow in [true, false] {
                descriptor.has_named_attr = false;
                descriptor.returned = AttrMask::empty();
                if follow {
                    fs.vgetattrs_impl(std::slice::from_mut(&mut descriptor))
                        .unwrap();
                } else {
                    fs.vgetattrs_nofollow_impl(std::slice::from_mut(&mut descriptor))
                        .unwrap();
                }
                assert!(descriptor.has_named_attr);
                assert!(descriptor.returned.contains(AttrMask::NAMED_ATTR));
            }
            fs.vgetattrs_impl(std::slice::from_mut(&mut a)).unwrap();
            assert!(!a.has_named_attr);
            assert!(a.returned.contains(AttrMask::NAMED_ATTR));
        }
        fs.close_impl(&fd).unwrap();
    }

    // ------------------------------------------------------------------
    // Attributes: returned tracking, strict setattrsv, lsetattrsv
    // ------------------------------------------------------------------

    #[test]
    fn getattrsv_reports_returned_mask() {
        let (_root, mut fs) = fs("returned");
        write(&mut fs, "/f", b"x");

        let a = fs.stat_impl(Path::new("/f")).unwrap();
        assert_eq!(a.returned, AttrMask::stat());
        assert!(a.returned.contains(AttrMask::MODE));

        let mut a = VfAttrs {
            file: FileOperand::from_path("/f"),
            masks: AttrMask::MODE | AttrMask::SIZE | AttrMask::MTIME,
            ..VfAttrs::default()
        };
        fs.vgetattrs_impl(std::slice::from_mut(&mut a)).unwrap();
        assert_eq!(
            a.returned,
            AttrMask::MODE | AttrMask::SIZE | AttrMask::MTIME
        );
    }

    #[test]
    fn setattrsv_rejects_unsupported_bits() {
        use std::os::unix::fs::PermissionsExt;
        let (root, mut fs) = fs("setattr-strict");
        write(&mut fs, "/f", b"x");
        let path = root.0.join("f");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let mut a = VfAttrs {
            file: FileOperand::from_path("/f"),
            masks: AttrMask::BLOCKS,
            mode: 0o640,
            size: 0,
            ..VfAttrs::default()
        };
        for masks in [
            AttrMask::BLOCKS,
            AttrMask::MODE | AttrMask::SIZE | AttrMask::BLOCKS,
        ] {
            a.masks = masks;
            let updates = std::slice::from_ref(&a);
            for follow in [false, true] {
                let results = if follow {
                    fs.vsetattrs_raw_impl(updates)
                } else {
                    fs.vsetattrs_raw_nofollow_impl(updates)
                }
                .unwrap();
                let [Err(error)] = results.as_slice() else {
                    panic!("expected a single rejected update");
                };
                assert_eq!(error.state(), vfsi_core::FailureState::NotAttempted);
                assert_eq!(error.cause().kind(), std::io::ErrorKind::Unsupported);
                let metadata = std::fs::metadata(&path).unwrap();
                assert_eq!(metadata.permissions().mode() & 0o7777, 0o600);
                assert_eq!(metadata.len(), 1);
                assert_eq!(std::fs::read(&path).unwrap(), b"x");
            }
        }

        // MODE-only still works.
        a.masks = AttrMask::MODE;
        a.mode = 0o640;
        {
            let batch_updates = std::slice::from_ref(&a);
            vfsi_core::internal::collect_vec_result(
                fs.vsetattrs_raw_impl(batch_updates),
                batch_updates.len(),
            )
            .map(|_| ())
        }
        .unwrap();
        assert_eq!(fs.lstat_impl(Path::new("/f")).unwrap().mode & 0o7777, 0o640);
    }

    #[test]
    fn setattrsv_updates_access_and_modify_times() {
        let (_root, mut fs) = fs("setattr-times");
        write(&mut fs, "/f", b"contents");

        let update = VfAttrs {
            file: FileOperand::from_path("/f"),
            masks: AttrMask::ATIME | AttrMask::MTIME,
            atime_sec: 1_700_000_001,
            atime_nsec: 123_456_789,
            mtime_sec: 1_700_000_002,
            mtime_nsec: 987_654_321,
            ..VfAttrs::default()
        };
        {
            let batch_updates = std::slice::from_ref(&update);
            vfsi_core::internal::collect_vec_result(
                fs.vsetattrs_raw_impl(batch_updates),
                batch_updates.len(),
            )
            .map(|_| ())
        }
        .unwrap();

        let mut actual = VfAttrs {
            file: FileOperand::from_path("/f"),
            masks: AttrMask::ATIME | AttrMask::MTIME | AttrMask::SIZE,
            ..VfAttrs::default()
        };
        fs.vgetattrs_impl(std::slice::from_mut(&mut actual))
            .unwrap();
        assert_eq!(
            (actual.atime_sec, actual.atime_nsec),
            (1_700_000_001, 123_456_789)
        );
        assert_eq!(
            (actual.mtime_sec, actual.mtime_nsec),
            (1_700_000_002, 987_654_321)
        );
        assert_eq!(actual.size, 8);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn setattr_times_do_not_require_read_permission() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let (root, mut backend) = fs("setattr-times-permissions");
        let path = root.0.join("file");
        std::fs::write(&path, b"contents").unwrap();
        for follow in [true, false] {
            for mode in [0o000, 0o200, 0o600] {
                for masks in [
                    AttrMask::ATIME,
                    AttrMask::MTIME,
                    AttrMask::ATIME | AttrMask::MTIME,
                    AttrMask::MODE | AttrMask::ATIME | AttrMask::MTIME,
                ] {
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
                    let before = std::fs::metadata(&path).unwrap();
                    let attrs = VfAttrs {
                        file: FileOperand::from_path("/file"),
                        masks,
                        mode: 0,
                        atime_sec: before.atime() - 1,
                        atime_nsec: 123_456_789,
                        mtime_sec: before.mtime() - 1,
                        mtime_nsec: 987_654_321,
                        ..VfAttrs::default()
                    };
                    if follow {
                        {
                            let batch_updates = std::slice::from_ref(&attrs);
                            vfsi_core::internal::collect_vec_result(
                                backend.vsetattrs_raw_impl(batch_updates),
                                batch_updates.len(),
                            )
                            .map(|_| ())
                        }
                    } else {
                        {
                            let batch_updates = std::slice::from_ref(&attrs);
                            vfsi_core::internal::collect_vec_result(
                                backend.vsetattrs_raw_nofollow_impl(batch_updates),
                                batch_updates.len(),
                            )
                            .map(|_| ())
                        }
                    }
                    .unwrap();
                    let actual = std::fs::metadata(&path).unwrap();
                    assert_eq!(
                        (actual.atime(), actual.atime_nsec()),
                        if masks.contains(AttrMask::ATIME) {
                            (attrs.atime_sec, i64::from(attrs.atime_nsec))
                        } else {
                            (before.atime(), before.atime_nsec())
                        }
                    );
                    assert_eq!(
                        (actual.mtime(), actual.mtime_nsec()),
                        if masks.contains(AttrMask::MTIME) {
                            (attrs.mtime_sec, i64::from(attrs.mtime_nsec))
                        } else {
                            (before.mtime(), before.mtime_nsec())
                        }
                    );
                    assert_eq!(
                        actual.mode() & 0o7777,
                        if masks.contains(AttrMask::MODE) {
                            0
                        } else {
                            mode
                        }
                    );
                    assert_eq!(actual.len(), 8);
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn setattr_times_stay_with_the_pinned_target_after_replacement() {
        use std::os::unix::fs::MetadataExt;

        let (root, mut backend) = fs("setattr-times-pinned-target");
        let path = root.0.join("file");
        std::fs::write(&path, b"original").unwrap();
        let anchored = backend.real_path(&path).unwrap();
        let original = root.0.join("original");
        std::fs::rename(&path, &original).unwrap();
        std::fs::write(&path, b"replacement").unwrap();
        let before = std::fs::metadata(&path).unwrap();
        let attrs = VfAttrs {
            file: FileOperand::from_path("/file"),
            masks: AttrMask::ATIME | AttrMask::MTIME,
            atime_sec: -10,
            atime_nsec: 123_456_789,
            mtime_sec: 1_700_000_002,
            mtime_nsec: 987_654_321,
            ..VfAttrs::default()
        };
        backend.setattr_path(&attrs, 0, &anchored, true).unwrap();
        let actual = std::fs::metadata(&original).unwrap();
        assert_eq!((actual.atime(), actual.atime_nsec()), (-10, 123_456_789));
        assert_eq!(
            (actual.mtime(), actual.mtime_nsec()),
            (1_700_000_002, 987_654_321)
        );
        let replacement = std::fs::metadata(&path).unwrap();
        assert_eq!(
            (replacement.atime(), replacement.atime_nsec()),
            (before.atime(), before.atime_nsec())
        );
        assert_eq!(
            (replacement.mtime(), replacement.mtime_nsec()),
            (before.mtime(), before.mtime_nsec())
        );
    }

    #[cfg(feature = "test-faults")]
    #[test]
    fn setattr_times_do_not_block_on_a_fifo_without_a_writer() {
        const CHILD: &str = "VFSI_LOCAL_FIFO_TIMES_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            run_filtered_test_child(
                "contract_tests::tests::setattr_times_do_not_block_on_a_fifo_without_a_writer",
                CHILD,
            );
            return;
        }

        use std::os::unix::fs::{FileTypeExt, MetadataExt};

        let (root, mut backend) = fs("setattr-times-fifo");
        let path = root.0.join("fifo");
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: name is a live NUL-terminated path for this synchronous syscall.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        for follow in [true, false] {
            let attrs = VfAttrs {
                file: FileOperand::from_path("/fifo"),
                masks: AttrMask::ATIME | AttrMask::MTIME,
                atime_sec: 1_700_000_001,
                atime_nsec: 123_456_789,
                mtime_sec: 1_700_000_002 + i64::from(follow),
                mtime_nsec: 987_654_321,
                ..VfAttrs::default()
            };
            if follow {
                {
                    let batch_updates = std::slice::from_ref(&attrs);
                    vfsi_core::internal::collect_vec_result(
                        backend.vsetattrs_raw_impl(batch_updates),
                        batch_updates.len(),
                    )
                    .map(|_| ())
                }
            } else {
                {
                    let batch_updates = std::slice::from_ref(&attrs);
                    vfsi_core::internal::collect_vec_result(
                        backend.vsetattrs_raw_nofollow_impl(batch_updates),
                        batch_updates.len(),
                    )
                    .map(|_| ())
                }
            }
            .unwrap();
            let metadata = std::fs::symlink_metadata(&path).unwrap();
            assert!(metadata.file_type().is_fifo());
            assert_eq!(
                (metadata.atime(), metadata.atime_nsec()),
                (attrs.atime_sec, i64::from(attrs.atime_nsec))
            );
            assert_eq!(
                (metadata.mtime(), metadata.mtime_nsec()),
                (attrs.mtime_sec, i64::from(attrs.mtime_nsec))
            );
        }
    }

    #[test]
    fn lsetattrsv_does_not_follow_final_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let (root, mut fs) = fs("lsetattr");
        write(&mut fs, "/target", b"x");
        let target = root.0.join("target");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        fs.symlink_raw_impl(Path::new("/target"), Path::new("/link"))
            .unwrap();

        // No portable lchmod: the dummy backend refuses symlinks instead of
        // silently following them.
        let a = VfAttrs {
            file: FileOperand::from_path("/link"),
            masks: AttrMask::MODE,
            mode: 0o600,
            ..VfAttrs::default()
        };
        assert_eq!(
            {
                let batch_updates = std::slice::from_ref(&a);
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
        let metadata = std::fs::metadata(&target).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o7777, 0o640);
        assert_eq!(metadata.len(), 1);
        assert_eq!(std::fs::read(&target).unwrap(), b"x");
        assert!(
            std::fs::symlink_metadata(root.0.join("link"))
                .unwrap()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_link(root.0.join("link")).unwrap(),
            Path::new("/target")
        );

        // Regular files are set normally.
        let a = VfAttrs {
            file: FileOperand::from_path("/target"),
            masks: AttrMask::MODE,
            mode: 0o600,
            ..VfAttrs::default()
        };
        {
            let batch_updates = std::slice::from_ref(&a);
            vfsi_core::internal::collect_vec_result(
                fs.vsetattrs_raw_nofollow_impl(batch_updates),
                batch_updates.len(),
            )
            .map(|_| ())
        }
        .unwrap();
        assert_eq!(
            fs.lstat_impl(Path::new("/target")).unwrap().mode & 0o7777,
            0o600
        );
    }

    // ------------------------------------------------------------------
    // exists / file_type use lstat semantics
    // ------------------------------------------------------------------

    #[test]
    fn exists_and_file_type_use_lstat_semantics() {
        let (_root, mut fs) = fs("lstat");
        write(&mut fs, "/f", b"x");
        fs.symlink_raw_impl(Path::new("missing-target"), Path::new("/dangling"))
            .unwrap();

        assert!(fs.exists_impl(Path::new("/dangling")).unwrap());
        assert_eq!(
            fs.file_type_impl(Path::new("/dangling")).unwrap(),
            VfType::Symlink
        );
        assert_eq!(fs.file_type_impl(Path::new("/f")).unwrap(), VfType::Regular);
    }

    // ------------------------------------------------------------------
    // openv length contract, listdir limits, walk via dyn VectorBackend
    // ------------------------------------------------------------------

    #[test]
    fn openv_rejects_mismatched_lengths() {
        let (_root, mut fs) = fs("openv");
        use libc::O_CREAT;
        let e = vfsi_sync::backend::helpers::open_raw_batch(
            &mut fs,
            &[Path::new("/a"), Path::new("/b")],
            &[O_CREAT],
            &[0o644],
        )
        .unwrap_err();
        assert_eq!(e.index(), None);
        assert_eq!(e.cause().kind(), std::io::ErrorKind::InvalidInput);
        let e = fs
            .vopen_raw_impl(&[Path::new("/a"), Path::new("/b")], &[O_CREAT; 2], &[0o644])
            .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
        assert!(fs.open_files.is_empty());
        assert!(!fs.exists_impl(Path::new("/a")).unwrap());
        assert!(!fs.exists_impl(Path::new("/b")).unwrap());
    }

    #[test]
    fn listdir_zero_max_count_is_unlimited() {
        let (_root, mut fs) = fs("listdir");
        fs.mkdir_raw_impl(Path::new("/d"), 0o755).unwrap();
        write(&mut fs, "/d/a", b"1");
        write(&mut fs, "/d/b", b"2");

        let all = fs
            .listdir_impl(Path::new("/d"), AttrMask::default(), 0, false)
            .unwrap();
        assert_eq!(all.len(), 2);
        let one = fs
            .listdir_impl(Path::new("/d"), AttrMask::default(), 1, false)
            .unwrap();
        assert_eq!(one.len(), 1);
    }

    #[test]
    fn walk_works_through_dyn_vecfs() {
        let (_root, mut fs) = fs("walk-dyn");
        fs.mkdir_raw_impl(Path::new("/sub"), 0o755).unwrap();
        write(&mut fs, "/sub/a", b"1");

        let mut dyn_fs: Box<dyn VectorBackend> = Box::new(fs);
        let mut visited: Vec<String> = Vec::new();
        let entries = dyn_fs
            .walk_impl(Path::new(""), AttrMask::stat(), &mut |dir, _| {
                visited.push(dir.display().to_string())
            })
            .unwrap();
        assert_eq!(visited.len(), 2); // root + /sub
        assert_eq!(entries.len(), 2);
        let sub = entries.iter().find(|w| w.path.ends_with("sub")).unwrap();
        assert_eq!(sub.entries.len(), 1);
        assert_eq!(sub.entries[0].ftype, VfType::Regular);
    }

    #[test]
    fn copy_options_preserve_source_symlinks() {
        let (_root, mut fs) = fs("copy-options");
        write(&mut fs, "/target", b"data");
        fs.symlink_raw_impl(Path::new("target"), Path::new("/link"))
            .unwrap();

        let pair = ExtentPair::new("/link", 0, "/link-copy", 0, None);
        {
            let copy_pairs = std::slice::from_ref(&pair);
            vfsi_core::internal::collect_vec_result(
                fs.vcopy_impl(
                    copy_pairs,
                    vfsi_core::CopyOptions::new().with_follow_source_symlinks(false),
                ),
                copy_pairs.len(),
            )
            .map(|_| ())
        }
        .unwrap();
        assert_eq!(
            fs.file_type_impl(Path::new("/link-copy")).unwrap(),
            VfType::Symlink
        );
        assert_eq!(
            fs.readlink_raw_impl(Path::new("/link-copy")).unwrap(),
            fs.readlink_raw_impl(Path::new("/link")).unwrap()
        );

        // The default option on the same entry point copies the target's data.
        let pair = ExtentPair::new("/link", 0, "/link-dup", 0, None);
        {
            let copy_pairs = std::slice::from_ref(&pair);
            vfsi_core::internal::collect_vec_result(
                fs.vcopy_impl(copy_pairs, CopyOptions::new()),
                copy_pairs.len(),
            )
            .map(|_| ())
        }
        .unwrap();
        assert_eq!(
            fs.file_type_impl(Path::new("/link-dup")).unwrap(),
            VfType::Regular
        );
        assert_eq!(
            fs.read_raw_impl(&FileOperand::from_path("/link-dup"), 0, 4)
                .unwrap(),
            b"data"
        );
    }

    #[cfg(feature = "test-faults")]
    #[test]
    fn nofollow_copy_rejects_a_source_replaced_by_a_symlink_after_stat() {
        use vfsi_core::internal::faults::{FaultInjector, OpenFaultPoint};

        struct ReplaceSource(PathBuf);
        impl FaultInjector for ReplaceSource {
            fn check(&self, point: &OpenFaultPoint) -> IoResult<()> {
                if matches!(point, OpenFaultPoint::AfterCopySourceAttrs { index: 0 }) {
                    std::fs::remove_file(&self.0)?;
                    std::os::unix::fs::symlink("target", &self.0)?;
                }
                Ok(())
            }
        }

        let (root, mut backend) = fs("nofollow-copy-replaced-source");
        write(&mut backend, "/source", b"original");
        write(&mut backend, "/target", b"replacement");
        write(&mut backend, "/destination", b"unchanged");
        backend.set_fault_injector(std::sync::Arc::new(ReplaceSource(root.0.join("source"))));

        let outcomes = backend
            .vcopy_impl(
                &[ExtentPair::new("/source", 0, "/destination", 0, None)],
                CopyOptions::new().with_follow_source_symlinks(false),
            )
            .unwrap();
        assert_eq!(
            outcomes[0].as_ref().unwrap_err().cause().raw_os_error(),
            Some(libc::ELOOP),
        );
        assert_eq!(
            std::fs::read(root.0.join("destination")).unwrap(),
            b"unchanged"
        );
    }

    #[test]
    fn copy_options_handle_mixed_dangling_links_and_original_error_indices() {
        let (_root, mut fs) = fs("copy-options-mixed");
        write(&mut fs, "/source", b"0123456789");
        fs.symlink_raw_impl(Path::new("missing-target"), Path::new("/dangling"))
            .unwrap();
        let options = CopyOptions::new().with_follow_source_symlinks(false);
        let pairs = [
            ExtentPair::new("/source", 2, "/data-copy", 0, Some(4)),
            ExtentPair::new("/dangling", 99, "/dangling-copy", 100, Some(0)),
        ];
        {
            let copy_pairs = &pairs;
            vfsi_core::internal::collect_vec_result(
                fs.vcopy_impl(copy_pairs, options),
                copy_pairs.len(),
            )
            .map(|_| ())
        }
        .unwrap();
        assert_eq!(
            fs.read_raw_impl(&FileOperand::from_path("/data-copy"), 0, 4)
                .unwrap(),
            b"2345"
        );
        assert_eq!(
            fs.readlink_raw_impl(Path::new("/dangling-copy")).unwrap(),
            b"missing-target"
        );
        let error = {
            let copy_pairs = &[
                ExtentPair::new("/source", 0, "/prefix", 0, None),
                pairs[1].clone(),
            ];
            vfsi_core::internal::collect_vec_result(
                fs.vcopy_impl(copy_pairs, options),
                copy_pairs.len(),
            )
            .map(|_| ())
        }
        .unwrap_err();
        assert_eq!(error.index(), Some(1));
        assert_eq!(test_native_code(error.cause()), libc::EEXIST as u32);
        // Following a dangling link fails, while preserving it succeeds above.
        let error = {
            let copy_pairs = &[ExtentPair::new("/dangling", 0, "/followed", 0, None)];
            vfsi_core::internal::collect_vec_result(
                fs.vcopy_impl(copy_pairs, CopyOptions::new()),
                copy_pairs.len(),
            )
            .map(|_| ())
        }
        .unwrap_err();
        assert_eq!(test_native_code(error.cause()), libc::ENOENT as u32);
        {
            let copy_pairs = &[];
            vfsi_core::internal::collect_vec_result(
                fs.vcopy_impl(copy_pairs, options),
                copy_pairs.len(),
            )
            .map(|_| ())
        }
        .unwrap();
    }

    #[test]
    fn exclusive_copy_prototype_preserves_extents_empty_files_and_closes_handles() {
        let (root, mut backend) = fs("new-copy-waves");
        std::fs::create_dir(root.0.join("source")).unwrap();
        std::fs::create_dir(root.0.join("destination")).unwrap();
        let pairs: Vec<_> = (0..19)
            .map(|index| {
                std::fs::write(
                    root.0.join(format!("source/file-{index}")),
                    b"0123456789abcdef",
                )
                .unwrap();
                ExtentPair::from_os_paths(
                    Path::new(&format!("/source/file-{index}")),
                    2,
                    Path::new(&format!("/destination/file-{index}")),
                    3,
                    Some(if index == 0 { 0 } else { 7 }),
                )
            })
            .collect();
        vfsi_sync::test_support::copy_new_files_batched(&mut backend, &pairs, 0o644, None).unwrap();
        assert_eq!(
            std::fs::read(root.0.join("destination/file-0")).unwrap(),
            b"\0\0\0"
        );
        assert_eq!(
            std::fs::read(root.0.join("destination/file-18")).unwrap(),
            b"\0\0\x002345678"
        );
        assert!(backend.open_files.is_empty());

        std::fs::write(root.0.join("destination/existing"), b"keep").unwrap();
        let conflict = ExtentPair::from_os_paths(
            Path::new("/source/file-1"),
            0,
            Path::new("/destination/existing"),
            0,
            None,
        );
        let error =
            vfsi_sync::test_support::copy_new_files_batched(&mut backend, &[conflict], 0o644, None)
                .unwrap_err();
        assert_eq!(error.cause().kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read(root.0.join("destination/existing")).unwrap(),
            b"keep"
        );
        assert!(
            backend.open_files.is_empty(),
            "source open must close after destination conflict"
        );
    }

    #[test]
    fn recursive_copy_preflights_root_type_and_source_overlap() {
        let (root, mut backend) = fs("copy-root-preflight");
        std::fs::create_dir(root.0.join("source")).unwrap();
        std::fs::write(root.0.join("file"), b"keep").unwrap();
        assert!(
            backend
                .copy_tree_impl(Path::new("/source"), Path::new("/file"), false, false)
                .is_err(),
            "an empty directory must not be reported copied over a regular file"
        );
        assert_eq!(std::fs::read(root.0.join("file")).unwrap(), b"keep");
        let error = backend
            .copy_tree_impl(Path::new("/file"), Path::new("/new"), false, false)
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotADirectory);
        assert!(!root.0.join("new").exists());
        for target in ["/source", "/source/inside"] {
            assert!(
                backend
                    .copy_tree_impl(Path::new("/source"), Path::new(target), false, false)
                    .is_err(),
                "overlapping roots must fail before creating recursive output"
            );
        }
        assert!(
            std::fs::read_dir(root.0.join("source"))
                .unwrap()
                .next()
                .is_none()
        );
    }

    #[test]
    fn recursive_copy_rejects_aliases_into_any_source_depth_without_consuming_output() {
        for (alias_target, destination) in [
            ("source", "/alias"),
            ("source", "/alias/new"),
            ("source/sub", "/alias/new"),
        ] {
            let (root, mut backend) = fs("copy-alias-loop");
            std::fs::create_dir_all(root.0.join("source/sub")).unwrap();
            std::os::unix::fs::symlink(alias_target, root.0.join("alias")).unwrap();
            let mut pages = 0;
            let result = vfsi_sync::backend::helpers::copy_tree_batches_with_pages(
                &mut backend,
                Path::new("/source"),
                Path::new(destination),
                false,
                AttrMask::MODE,
                |backend, path, masks, cursor| {
                    pages += 1;
                    // Bound the reproducer even if the alias guard regresses.
                    if pages > 4 {
                        return Err(std::io::Error::from_raw_os_error(libc::ELOOP));
                    }
                    let mut results = vfsi_core::internal::collect_vec_result(
                        backend.vlistdir_pages_impl(
                            &[path],
                            masks,
                            vec![cursor],
                            256,
                            usize::MAX,
                            DirectorySymlinkPolicy::Follow,
                        ),
                        1,
                    )
                    .map_err(vfsi_core::IndexedError::into_cause)?;
                    Ok(results.pop().unwrap())
                },
                |_, _| panic!("empty source directories contain no files"),
                std::convert::identity,
            );
            assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
            assert!(pages <= 2, "the traversal must never enumerate its output");
        }
    }

    #[test]
    fn recursive_copy_rejects_destination_child_alias_into_source() {
        let (root, mut backend) = fs("copy-child-alias-loop");
        std::fs::create_dir_all(root.0.join("source/sub/deeper")).unwrap();
        std::fs::create_dir(root.0.join("destination")).unwrap();
        std::os::unix::fs::symlink("../source/sub/deeper", root.0.join("destination/sub")).unwrap();
        let result = backend.copy_tree_impl(
            Path::new("/source"),
            Path::new("/destination"),
            false,
            false,
        );
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(
            std::fs::read_dir(root.0.join("source/sub/deeper"))
                .unwrap()
                .count(),
            0,
        );
    }

    #[test]
    fn recursive_copy_rechecks_destination_alias_after_rename() {
        let (root, mut backend) = fs("copy-alias-rename");
        std::fs::create_dir_all(root.0.join("source/a")).unwrap();
        std::fs::create_dir(root.0.join("source/c")).unwrap();
        std::fs::write(root.0.join("source/b-trigger"), b"trigger").unwrap();
        std::fs::write(root.0.join("source/c/payload"), b"payload").unwrap();
        std::fs::create_dir(root.0.join("external")).unwrap();
        std::fs::create_dir(root.0.join("destination")).unwrap();
        std::os::unix::fs::symlink("../external", root.0.join("destination/a")).unwrap();
        std::os::unix::fs::symlink("../source/relocated", root.0.join("destination/c")).unwrap();

        let mut moved = false;
        let result = vfsi_sync::backend::helpers::copy_tree_batches_with_pages(
            &mut backend,
            Path::new("/source"),
            Path::new("/destination"),
            false,
            AttrMask::MODE,
            |backend, path, masks, cursor| {
                let (mut entries, next) = backend.listdir_page_impl(
                    path,
                    masks,
                    cursor,
                    256,
                    usize::MAX,
                    DirectorySymlinkPolicy::Follow,
                )?;
                entries.sort_by(|a, b| a.file.path().cmp(&b.file.path()));
                let seeds = (0..entries.len()).map(|_| None).collect();
                Ok((entries, next, seeds))
            },
            |backend, pairs| {
                // The file between the two directory entries makes the
                // rename deterministic after checking a and before checking c.
                if pairs
                    .iter()
                    .any(|pair| pair.src_path == Path::new("/source/b-trigger"))
                {
                    std::fs::rename(root.0.join("external"), root.0.join("source/relocated"))?;
                    std::fs::create_dir(root.0.join("external"))?;
                    moved = true;
                }
                vfsi_core::internal::collect_vec_result(backend.vcopy_data_impl(pairs), pairs.len())
                    .map(|_| ())
                    .map_err(vfsi_core::IndexedError::into_cause)
            },
            std::convert::identity,
        );

        assert!(moved);
        assert_eq!(
            (
                result.map_err(|error| error.kind()),
                root.0.join("source/relocated/payload").exists(),
            ),
            (Err(std::io::ErrorKind::InvalidInput), false)
        );
    }

    #[test]
    fn recursive_copy_preserves_unrelated_destination_aliases() {
        let (root, mut backend) = fs("copy-benign-alias");
        std::fs::create_dir_all(root.0.join("source/sub")).unwrap();
        std::fs::write(root.0.join("source/sub/file"), b"payload").unwrap();
        std::fs::create_dir(root.0.join("external")).unwrap();
        std::os::unix::fs::symlink("external", root.0.join("alias")).unwrap();
        backend
            .copy_tree_impl(Path::new("/source"), Path::new("/alias/new"), false, false)
            .unwrap();
        assert_eq!(
            std::fs::read(root.0.join("external/new/sub/file")).unwrap(),
            b"payload"
        );

        std::fs::create_dir(root.0.join("existing")).unwrap();
        std::fs::create_dir(root.0.join("source/other")).unwrap();
        std::fs::write(root.0.join("source/other/second"), b"other payload").unwrap();
        for child in ["sub", "other"] {
            std::os::unix::fs::symlink("../external", root.0.join("existing").join(child)).unwrap();
        }
        backend
            .copy_tree_impl(Path::new("/source"), Path::new("/existing"), false, false)
            .unwrap();
        assert_eq!(
            std::fs::read(root.0.join("external/file")).unwrap(),
            b"payload"
        );
        assert_eq!(
            std::fs::read(root.0.join("external/second")).unwrap(),
            b"other payload"
        );
    }

    #[test]
    fn recursive_copy_allows_existing_ancestor_destinations() {
        for destination in ["/parent", "/"] {
            let (root, mut backend) = fs("copy-ancestor");
            std::fs::create_dir_all(root.0.join("parent/source/empty")).unwrap();
            std::fs::write(root.0.join("parent/source/file"), b"payload").unwrap();
            backend
                .copy_tree_impl(
                    Path::new("/parent/source"),
                    Path::new(destination),
                    false,
                    false,
                )
                .unwrap();
            let output = root.0.join(destination.trim_start_matches('/'));
            assert_eq!(std::fs::read(output.join("file")).unwrap(), b"payload");
            assert!(output.join("empty").is_dir());
            assert_eq!(
                std::fs::read(root.0.join("parent/source/file")).unwrap(),
                b"payload"
            );
        }
    }

    #[test]
    fn recursive_copy_rejects_ancestor_merge_back_into_source() {
        let (root, mut backend) = fs("copy-overlapping-ancestor");
        let source = root.0.join("parent/source");
        std::fs::create_dir_all(source.join("source")).unwrap();
        std::fs::write(source.join("file"), b"original").unwrap();
        std::fs::write(source.join("source/file"), b"nested").unwrap();
        std::os::unix::fs::symlink("parent", root.0.join("alias")).unwrap();
        for destination in ["/parent", "/alias"] {
            let error = backend
                .copy_tree_impl(
                    Path::new("/parent/source"),
                    Path::new(destination),
                    false,
                    false,
                )
                .unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
            assert_eq!(std::fs::read(source.join("file")).unwrap(), b"original");
        }
    }

    #[test]
    fn recursive_copy_uses_bounded_directory_pages_and_native_file_batches() {
        let (root, mut backend) = fs("copy-paged-batches");
        std::fs::create_dir_all(root.0.join("source/empty")).unwrap();
        for index in 0..700 {
            std::fs::write(
                root.0.join(format!("source/f-{index:04}")),
                index.to_string(),
            )
            .unwrap();
        }
        let mut sizes = Vec::new();
        vfsi_sync::backend::helpers::copy_tree_batches_with(
            &mut backend,
            Path::new("/source"),
            Path::new("/copy"),
            false,
            AttrMask::MODE | AttrMask::SIZE,
            |backend, pairs| {
                sizes.push(pairs.len());
                {
                    let copy_pairs = pairs;
                    vfsi_core::internal::collect_vec_result(
                        backend.vcopy_data_impl(copy_pairs),
                        copy_pairs.len(),
                    )
                    .map(|_| ())
                    .map_err(vfsi_core::IndexedError::into_cause)
                }
            },
            std::convert::identity,
        )
        .unwrap();
        assert_eq!(sizes.iter().sum::<usize>(), 700);
        assert!(
            sizes.contains(&32),
            "ordinary siblings must reach native vectors"
        );
        assert!(sizes.iter().all(|&size| size <= 32));
        assert!(
            backend.directory_page_sizes.len() >= 4,
            "must not collect the entire directory first"
        );
        assert!(backend.directory_page_sizes.iter().all(|&size| size <= 256));
        assert!(root.0.join("copy/empty").is_dir());
        assert_eq!(std::fs::read(root.0.join("copy/f-0699")).unwrap(), b"699");

        let mut calls = 0;
        let error = vfsi_sync::backend::helpers::copy_tree_batches_with(
            &mut backend,
            Path::new("/source"),
            Path::new("/failed-copy"),
            false,
            AttrMask::MODE,
            |_, pairs| {
                calls += 1;
                assert!(pairs.len() > 1);
                Err(vfsi_core::internal::errors::transport(
                    vfsi_core::TransportKind::Other,
                    "lost copy reply",
                ))
            },
            std::convert::identity,
        )
        .unwrap_err();
        assert!(vfsi_core::transport_kind(&(error)).is_some());
        assert_eq!(calls, 1, "a failed vector must never be replayed");
    }

    #[test]
    fn shared_tree_copy_preserves_symlinks_and_uses_the_copy_strategy() {
        use std::os::unix::fs::PermissionsExt;

        let (root, mut backend) = fs("shared-tree-copy");
        std::fs::create_dir_all(root.0.join("source/sub")).unwrap();
        std::fs::write(root.0.join("source/file"), b"root").unwrap();
        std::fs::write(root.0.join("source/sub/leaf"), b"child").unwrap();
        std::os::unix::fs::symlink("file", root.0.join("source/link")).unwrap();
        let mut copied = Vec::new();
        vfsi_sync::backend::helpers::copy_tree_batches_with(
            &mut backend,
            Path::new("/source"),
            Path::new("/copy"),
            true,
            AttrMask::MODE | AttrMask::SIZE,
            |backend, pairs| {
                copied.extend(pairs.iter().map(|pair| pair.src_path.clone()));
                vfsi_core::internal::collect_vec_result(backend.vcopy_data_impl(pairs), pairs.len())
                    .map(|_| ())
                    .map_err(vfsi_core::IndexedError::into_cause)
            },
            std::convert::identity,
        )
        .unwrap();
        for directory in ["copy", "copy/sub"] {
            assert_eq!(
                std::fs::metadata(root.0.join(directory))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o755,
                "POSIX recursive-copy defaults must not change"
            );
        }
        assert_eq!(
            copied,
            [Path::new("/source/file"), Path::new("/source/sub/leaf")]
        );
        assert_eq!(
            std::fs::read(root.0.join("copy/sub/leaf")).unwrap(),
            b"child"
        );
        assert_eq!(
            std::fs::read_link(root.0.join("copy/link")).unwrap(),
            Path::new("file")
        );
        for (destination, add_context) in [("/failed", false), ("/context", true)] {
            let mut calls = 0;
            let error = vfsi_sync::backend::helpers::copy_tree_batches_with(
                &mut backend,
                Path::new("/source"),
                Path::new(destination),
                true,
                AttrMask::MODE,
                |_, _| {
                    calls += 1;
                    Err(vfsi_core::internal::errors::transport(
                        vfsi_core::TransportKind::Other,
                        "lost reply",
                    ))
                },
                |error| {
                    if add_context {
                        vfsi_core::internal::errors::with_context(
                            error,
                            "copy",
                            Path::new("/source"),
                        )
                    } else {
                        error
                    }
                },
            )
            .unwrap_err();
            assert_eq!(calls, 1, "never replay a failed copy strategy");
            assert!(vfsi_core::transport_kind(&(error)).is_some());
            assert_eq!(
                vfsi_core::internal::errors::operation(&error),
                add_context.then_some("copy")
            );
        }
    }

    #[test]
    fn deep_recursive_operations_use_bounded_call_stack() {
        const DEPTH: usize = 384;
        let (_root, mut fs) = fs("deep-iterative");
        fs.mkdir_raw_impl(Path::new("/source"), 0o755).unwrap();
        let mut directory = PathBuf::from("/source");
        for _ in 0..DEPTH {
            directory.push("d");
            fs.mkdir_raw_impl(&directory, 0o755).unwrap();
        }
        let leaf = directory.join("leaf");
        fs.vwrite_impl(&borrow_writes(&[WriteOp::from_os_path(
            &leaf,
            VfOffset::At(0),
            b"deep".to_vec(),
        )
        .with_creation()]))
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap();

        let listed = fs
            .listdir_impl(Path::new("/source"), AttrMask::MODE, 0, true)
            .unwrap();
        assert_eq!(listed.len(), DEPTH + 1);
        fs.copy_tree_impl(Path::new("/source"), Path::new("/copy"), false, false)
            .unwrap();
        let copied_leaf = Path::new("/copy").join(
            leaf.strip_prefix("/source")
                .expect("leaf remains below source"),
        );
        assert_eq!(
            fs.read_raw_impl(&FileOperand::from_os_path(&copied_leaf), 0, 4)
                .unwrap(),
            b"deep"
        );
        {
            let remove_roots: &[&std::path::Path] = &[Path::new("/source"), Path::new("/copy")];
            vfsi_core::internal::collect_vec_result(
                fs.remove_paths_impl(remove_roots, true),
                remove_roots.len(),
            )
            .map(|_| ())
        }
        .unwrap();
        assert!(!fs.exists_impl(Path::new("/source")).unwrap());
        assert!(!fs.exists_impl(Path::new("/copy")).unwrap());
    }
    #[test]
    fn native_scalar_adapters_preserve_application_error_context() {
        let (_root, backend) = fs("native-error-context");
        let client = vfsi_sync::FsClient::new(backend);
        let error = client.open("/missing").unwrap_err();
        assert_eq!(
            vfsi_core::internal::errors::operation(&(error)),
            Some("open")
        );
        assert_eq!(
            vfsi_core::internal::errors::path(&(error)),
            Some(Path::new("/missing"))
        );
        let error = client.attrs("/missing").unwrap_err();
        assert_eq!(
            vfsi_core::internal::errors::operation(&(error)),
            Some("attrs")
        );
        assert_eq!(
            vfsi_core::internal::errors::path(&(error)),
            Some(Path::new("/missing"))
        );
    }
    #[cfg(feature = "test-faults")]
    struct ReplaceLeafWithSymlink {
        leaf: PathBuf,
        target: PathBuf,
    }

    #[cfg(feature = "test-faults")]
    impl vfsi_core::internal::faults::FaultInjector for ReplaceLeafWithSymlink {
        fn check(&self, point: &vfsi_core::internal::faults::OpenFaultPoint) -> IoResult<()> {
            if matches!(
                point,
                vfsi_core::internal::faults::OpenFaultPoint::BeforeSetPermissions { index: 0 }
            ) {
                if let Ok(metadata) = std::fs::symlink_metadata(&self.leaf) {
                    if metadata.file_type().is_dir() {
                        std::fs::remove_dir(&self.leaf).unwrap();
                    } else {
                        std::fs::remove_file(&self.leaf).unwrap();
                    }
                }
                std::os::unix::fs::symlink(&self.target, &self.leaf).unwrap();
            }
            Ok(())
        }
    }

    #[cfg(feature = "test-faults")]
    struct ReplaceLeafWithSymlinkAfterNoFollowCheck {
        leaf: PathBuf,
        target: PathBuf,
    }

    #[cfg(feature = "test-faults")]
    impl vfsi_core::internal::faults::FaultInjector for ReplaceLeafWithSymlinkAfterNoFollowCheck {
        fn check(&self, point: &vfsi_core::internal::faults::OpenFaultPoint) -> IoResult<()> {
            if matches!(
                point,
                vfsi_core::internal::faults::OpenFaultPoint::AfterNoFollowSetattrTypeCheck {
                    index: 0
                }
            ) {
                std::fs::remove_file(&self.leaf).unwrap();
                std::os::unix::fs::symlink(&self.target, &self.leaf).unwrap();
            }
            Ok(())
        }
    }

    #[cfg(all(feature = "test-faults", unix))]
    #[test]
    fn nofollow_setattrs_do_not_mutate_a_leaf_symlink_swap_target() {
        use std::os::unix::fs::PermissionsExt;

        let (root, mut backend) = fs("nofollow-setattr-symlink-swap");
        write(&mut backend, "/target", b"protected");
        std::fs::set_permissions(
            root.0.join("target"),
            std::fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        let target = root.0.join("target");
        let original_mtime = std::fs::metadata(&target).unwrap().modified().unwrap();

        for (index, (mask, mode, size, mtime_sec)) in [
            (AttrMask::MODE, 0o600, 0, 0),
            (AttrMask::SIZE, 0, 1, 0),
            (AttrMask::MTIME, 0, 0, 1_700_000_000),
        ]
        .into_iter()
        .enumerate()
        {
            let leaf_name = format!("leaf-{index}");
            write(&mut backend, &format!("/{leaf_name}"), b"original");
            let leaf = root.0.join(&leaf_name);
            backend.set_fault_injector(std::sync::Arc::new(
                ReplaceLeafWithSymlinkAfterNoFollowCheck {
                    leaf: leaf.clone(),
                    target: PathBuf::from("target"),
                },
            ));

            let virtual_path = format!("/{leaf_name}");
            let attrs = VfAttrs {
                file: FileOperand::from_path(&virtual_path),
                masks: mask,
                mode,
                size,
                mtime_sec,
                ..VfAttrs::default()
            };
            assert!(
                {
                    let batch_updates = std::slice::from_ref(&attrs);
                    vfsi_core::internal::collect_vec_result(
                        backend.vsetattrs_raw_nofollow_impl(batch_updates),
                        batch_updates.len(),
                    )
                    .map(|_| ())
                }
                .is_err(),
                "nofollow update {mask:?} should reject the replaced symlink"
            );
            assert_eq!(std::fs::read(&target).unwrap(), b"protected");
            let metadata = std::fs::metadata(&target).unwrap();
            assert_eq!(metadata.permissions().mode() & 0o7777, 0o640);
            assert_eq!(metadata.modified().unwrap(), original_mtime);
            assert!(
                std::fs::symlink_metadata(leaf)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }
    }

    #[cfg(all(feature = "test-faults", unix))]
    #[test]
    fn mkdir_mode_does_not_follow_a_leaf_symlink_swap() {
        use std::os::unix::fs::PermissionsExt;

        let (root, mut backend) = fs("mkdir-mode-symlink-swap");
        let outside = TempRoot::new("mkdir-mode-symlink-target");
        std::fs::create_dir_all(&outside.0).unwrap();
        let target = outside.0.join("target-dir");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        let leaf = root.0.join("new-dir");
        backend.set_fault_injector(std::sync::Arc::new(ReplaceLeafWithSymlink {
            leaf: leaf.clone(),
            target: target.clone(),
        }));

        let attrs = VfAttrs {
            file: FileOperand::from_path("/new-dir"),
            masks: AttrMask::MODE,
            mode: 0o700,
            ..VfAttrs::default()
        };
        assert!(
            backend
                .vmkdir_impl(std::slice::from_ref(&attrs))
                .and_then(|outcomes| {
                    vfsi_core::internal::collect_vec_result(Ok(outcomes), 1)
                        .map(|_| ())
                        .map_err(vfsi_core::IndexedError::into_cause)
                })
                .is_err()
        );
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
            0o640
        );
        assert!(
            std::fs::symlink_metadata(leaf)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(all(feature = "test-faults", unix))]
    #[test]
    fn setattr_mode_does_not_follow_a_leaf_symlink_swap() {
        use std::os::unix::fs::PermissionsExt;

        let (root, mut backend) = fs("setattr-mode-symlink-swap");
        let outside = TempRoot::new("setattr-mode-symlink-target");
        std::fs::create_dir_all(&outside.0).unwrap();
        let target = outside.0.join("target");
        std::fs::write(&target, b"outside").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        let leaf = root.0.join("new-file");
        backend.set_fault_injector(std::sync::Arc::new(ReplaceLeafWithSymlink {
            leaf: leaf.clone(),
            target: target.clone(),
        }));

        let attrs = VfAttrs {
            file: FileOperand::from_path("/new-file"),
            masks: AttrMask::MODE,
            mode: 0o600,
            ..VfAttrs::default()
        };
        assert!(
            {
                let batch_updates = std::slice::from_ref(&attrs);
                vfsi_core::internal::collect_vec_result(
                    backend.vsetattrs_raw_impl(batch_updates),
                    batch_updates.len(),
                )
                .map(|_| ())
            }
            .is_err()
        );
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
            0o640
        );
        assert!(
            std::fs::symlink_metadata(leaf)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn open_create_honors_umask_and_does_not_chmod_existing_file() {
        const CHILD: &str = "VFSI_LOCAL_OPEN_UMASK_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let test_name = std::thread::current().name().unwrap().to_owned();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg(test_name)
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("running 1 test"),
                "child did not select exactly this test: {}",
                String::from_utf8_lossy(&output.stdout)
            );
            assert!(
                output.status.success(),
                "open umask child failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        use std::os::unix::fs::PermissionsExt;

        let (root, mut fs) = fs("open-create-umask");
        std::fs::write(root.0.join("existing"), b"old").unwrap();
        std::fs::set_permissions(
            root.0.join("existing"),
            std::fs::Permissions::from_mode(0o640),
        )
        .unwrap();

        let previous = unsafe { libc::umask(0o077) };
        let result = (|| {
            let created =
                fs.open_raw_impl(Path::new("/created"), libc::O_WRONLY | libc::O_CREAT, 0o666)?;
            fs.close_impl(&created)?;
            let existing =
                fs.open_raw_impl(Path::new("/existing"), libc::O_RDWR | libc::O_CREAT, 0o777)?;
            fs.close_impl(&existing)
        })();
        unsafe { libc::umask(previous) };
        result.unwrap();

        assert_eq!(
            std::fs::metadata(root.0.join("created"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(root.0.join("existing"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o640
        );
    }

    fn run_filtered_test_child(test_name: &str, marker: &str) {
        use std::process::Command;
        use std::time::{Duration, Instant};

        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test_name])
            .env(marker, "1")
            .spawn()
            .unwrap();
        let started = Instant::now();
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "isolated test child failed: {status}");
                return;
            }
            if started.elapsed() >= Duration::from_secs(5) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("isolated test child timed out: {test_name}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(all(feature = "test-faults", target_os = "linux"))]
    #[test]
    fn mkdir_mode_overrides_restrictive_umask() {
        const CHILD: &str = "VFSI_LOCAL_UMASK_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            run_filtered_test_child(
                "contract_tests::tests::mkdir_mode_overrides_restrictive_umask",
                CHILD,
            );
            return;
        }

        use std::os::unix::fs::PermissionsExt;

        let (root, mut backend) = fs("mkdir-restrictive-umask");
        let previous = unsafe { libc::umask(0o700) };
        let attrs = VfAttrs {
            file: FileOperand::from_path("/restricted"),
            masks: AttrMask::MODE,
            mode: 0o700,
            ..VfAttrs::default()
        };
        let result = backend
            .vmkdir_impl(std::slice::from_ref(&attrs))
            .and_then(|outcomes| {
                vfsi_core::internal::collect_vec_result(Ok(outcomes), 1)
                    .map(|_| ())
                    .map_err(vfsi_core::IndexedError::into_cause)
            });
        unsafe { libc::umask(previous) };
        result.unwrap();
        assert_eq!(
            std::fs::metadata(root.0.join("restricted"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o700
        );
    }

    #[cfg(feature = "test-faults")]
    struct ReplaceLeafWithFifo {
        leaf: PathBuf,
    }

    #[cfg(feature = "test-faults")]
    impl vfsi_core::internal::faults::FaultInjector for ReplaceLeafWithFifo {
        fn check(&self, point: &vfsi_core::internal::faults::OpenFaultPoint) -> IoResult<()> {
            if matches!(
                point,
                vfsi_core::internal::faults::OpenFaultPoint::BeforeSetPermissions { index: 0 }
            ) {
                use std::ffi::CString;
                use std::os::unix::ffi::OsStrExt;

                let path = CString::new(self.leaf.as_os_str().as_bytes())
                    .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
                if unsafe { libc::mkfifo(path.as_ptr(), 0o600) } != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        }
    }

    #[cfg(all(feature = "test-faults", unix))]
    #[test]
    fn setattr_mode_does_not_block_on_a_raced_fifo() {
        const CHILD: &str = "VFSI_LOCAL_FIFO_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            run_filtered_test_child(
                "contract_tests::tests::setattr_mode_does_not_block_on_a_raced_fifo",
                CHILD,
            );
            return;
        }

        use std::os::unix::fs::FileTypeExt;

        let (root, mut backend) = fs("setattr-mode-fifo-swap");
        let leaf = root.0.join("new-file");
        backend.set_fault_injector(std::sync::Arc::new(ReplaceLeafWithFifo {
            leaf: leaf.clone(),
        }));
        let attrs = VfAttrs {
            file: FileOperand::from_path("/new-file"),
            masks: AttrMask::MODE,
            mode: 0o600,
            ..VfAttrs::default()
        };
        {
            let batch_updates = std::slice::from_ref(&attrs);
            vfsi_core::internal::collect_vec_result(
                backend.vsetattrs_raw_impl(batch_updates),
                batch_updates.len(),
            )
            .map(|_| ())
        }
        .unwrap();
        assert!(
            std::fs::symlink_metadata(leaf)
                .unwrap()
                .file_type()
                .is_fifo()
        );
    }
    #[test]
    fn directory_page_limit_does_not_reserve_unused_entries() {
        let (root, mut backend) = fs("oversize-page");
        // The initial reservation must not cap the number of entries returned.
        for i in 0..257 {
            std::fs::write(root.0.join(i.to_string()), b"").unwrap();
        }
        let (entries, next) = backend
            .listdir_page_impl(
                Path::new("/"),
                AttrMask::MODE,
                None,
                usize::MAX,
                usize::MAX,
                DirectorySymlinkPolicy::Follow,
            )
            .unwrap();
        assert_eq!(entries.len(), 257);
        assert!(next.is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn directory_cursor_metadata_stays_with_renamed_directory() {
        use std::os::unix::fs::MetadataExt;
        for replace in [true, false] {
            let (root, mut backend) = fs("cursor-metadata-identity");
            std::fs::create_dir(root.0.join("tree")).unwrap();
            let mut expected = std::collections::HashMap::new();
            for name in ["a", "b", "c"] {
                let path = root.0.join("tree").join(name);
                std::fs::write(&path, b"original").unwrap();
                expected.insert(name.to_owned(), std::fs::metadata(&path).unwrap().ino());
                let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
                // SAFETY: the path/name and one-byte value remain valid during
                // this synchronous syscall and contain the required terminators.
                let result = unsafe {
                    libc::setxattr(
                        path.as_ptr(),
                        c"user.prr_cursor".as_ptr(),
                        b"x".as_ptr().cast(),
                        1,
                        0,
                    )
                };
                assert_eq!(result, 0);
            }
            let fields = AttrMask::FILEID | AttrMask::NAMED_ATTR;
            let (first, cursor) = backend
                .listdir_page_impl(
                    Path::new("/tree"),
                    fields,
                    None,
                    1,
                    10,
                    DirectorySymlinkPolicy::Follow,
                )
                .unwrap();
            assert_eq!(first.len(), 1);
            assert!(first[0].has_named_attr);
            let cursor = cursor.expect("more entries remain");
            std::fs::rename(root.0.join("tree"), root.0.join("moved")).unwrap();
            if replace {
                std::fs::create_dir(root.0.join("tree")).unwrap();
                for name in ["a", "b", "c"] {
                    std::fs::write(root.0.join("tree").join(name), b"replacement").unwrap();
                }
            }
            let (rest, _) = backend
                .listdir_page_impl(
                    Path::new("/tree"),
                    fields,
                    Some(cursor),
                    128,
                    10,
                    DirectorySymlinkPolicy::Follow,
                )
                .unwrap();
            assert_eq!(rest.len(), 2);
            for entry in rest {
                let name = entry
                    .file
                    .path()
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap();
                assert_eq!(entry.fileid, expected[name]);
                assert!(
                    entry.has_named_attr,
                    "xattrs must describe the retained original entry"
                );
                assert!(entry.returned.contains(AttrMask::NAMED_ATTR));
            }
        }
    }
    #[test]
    fn extent_copy_preserves_multi_chunk_ranges_and_final_size() {
        const CHUNK: usize = 1 << 20;
        let (root, mut backend) = fs("multi-chunk-copy");
        let data: Vec<u8> = (0..CHUNK * 2 + 37).map(|i| (i % 251) as u8).collect();
        std::fs::write(root.0.join("source"), &data).unwrap();
        for (offset, length) in [
            (0, None),
            (7, Some((CHUNK + 13) as u64)),
            (3, Some(0)),
            ((data.len() + 1) as u64, None),
        ] {
            let destination = root.0.join("destination");
            std::fs::write(&destination, vec![0xff; data.len() + 100]).unwrap();
            {
                let copy_pairs = &[ExtentPair::new(
                    "/source",
                    offset,
                    "/destination",
                    5,
                    length,
                )];
                vfsi_core::internal::collect_vec_result(
                    backend.vcopy_data_impl(copy_pairs),
                    copy_pairs.len(),
                )
                .map(|_| ())
            }
            .unwrap();
            let start = (offset as usize).min(data.len());
            let wanted =
                length.map_or(data.len() - start, |n| (n as usize).min(data.len() - start));
            let copied = std::fs::read(&destination).unwrap();
            assert_eq!(copied.len(), 5 + wanted);
            assert_eq!(&copied[..5], &[0xff; 5]);
            assert_eq!(&copied[5..], &data[start..start + wanted]);
            assert_eq!(std::fs::read(root.0.join("source")).unwrap(), data);
        }
    }

    #[cfg(feature = "test-faults")]
    #[test]
    fn mkdir_mode_adjustment_failure_keeps_later_independent_directories() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;
        use vfsi_core::internal::faults::{FaultScript, OpenFaultPoint};
        let (root, mut backend) = fs("mkdir-mode-siblings");
        let fault = Arc::new(FaultScript::one(
            OpenFaultPoint::BeforeSetPermissions { index: 1 },
            std::io::Error::from_raw_os_error(libc::EACCES),
        ));
        backend.set_fault_injector(fault.clone());
        let dirs: Vec<_> = [0o700, 0o750, 0o710]
            .iter()
            .enumerate()
            .map(|(index, mode)| VfAttrs {
                file: FileOperand::from_path(&format!("/dir-{index}")),
                masks: AttrMask::MODE,
                mode: *mode,
                ..Default::default()
            })
            .collect();
        let results = backend.vmkdir_impl(&dirs).unwrap();
        assert!(fault.is_consumed());
        assert!(results[0].is_ok() && results[2].is_ok());
        let error = results[1].as_ref().unwrap_err();
        assert_eq!(error.state(), vfsi_core::FailureState::Failed);
        assert_eq!(test_native_code(error.cause()), libc::EACCES as u32);
        assert!(
            root.0.join("dir-1").is_dir(),
            "CREATE ran before mode adjustment failed"
        );
        assert_eq!(
            std::fs::metadata(root.0.join("dir-2"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o710
        );
    }

    #[cfg(feature = "test-faults")]
    #[test]
    fn setattr_keeps_combined_updates_on_the_same_file() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        use std::sync::Arc;
        use vfsi_core::internal::faults::{FaultInjector, OpenFaultPoint};

        struct ReplaceFile {
            path: PathBuf,
            saved: PathBuf,
            point: OpenFaultPoint,
        }

        impl FaultInjector for ReplaceFile {
            fn check(&self, point: &OpenFaultPoint) -> IoResult<()> {
                if point == &self.point {
                    std::fs::rename(&self.path, &self.saved)?;
                    std::fs::write(&self.path, b"replacement")?;
                    std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o640))?;
                }
                Ok(())
            }
        }

        for (process, mask, point, expected_data) in [
            (
                false,
                AttrMask::SIZE,
                OpenFaultPoint::BeforeSetPermissions { index: 0 },
                b"or".as_slice(),
            ),
            #[cfg(target_os = "linux")]
            (
                false,
                AttrMask::empty(),
                OpenFaultPoint::AfterSetPermissions { index: 0 },
                b"original".as_slice(),
            ),
            #[cfg(target_os = "linux")]
            (
                true,
                AttrMask::empty(),
                OpenFaultPoint::AfterSetPermissions { index: 0 },
                b"original".as_slice(),
            ),
        ] {
            let (root, mut backend) = fs("setattr-keep-file-identity");
            if process {
                backend = PosixBackend::process(crate::PosixIo);
            }
            let path = root.0.join("file");
            let saved = root.0.join("saved");
            std::fs::write(&path, b"original").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
            backend.set_fault_injector(Arc::new(ReplaceFile {
                path: path.clone(),
                saved: saved.clone(),
                point,
            }));
            let mtime = 1_650_000_000;
            let attrs = [VfAttrs {
                file: if process {
                    FileOperand::from_os_path(&path)
                } else {
                    FileOperand::from_path("/file")
                },
                masks: mask | AttrMask::MODE | AttrMask::MTIME,
                size: 2,
                mode: 0o600,
                mtime_sec: mtime,
                ..VfAttrs::default()
            }];
            let results = if process {
                backend.vsetattrs_raw_impl(&attrs)
            } else {
                backend.vsetattrs_raw_nofollow_impl(&attrs)
            };
            assert!(results.unwrap()[0].is_ok());

            assert_eq!(std::fs::read(&saved).unwrap(), expected_data);
            let original = std::fs::metadata(&saved).unwrap();
            assert_eq!(original.mode() & 0o7777, 0o600);
            assert_eq!(original.mtime(), mtime);
            assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
            let replacement = std::fs::metadata(&path).unwrap();
            assert_eq!(replacement.mode() & 0o7777, 0o640);
            assert_ne!(replacement.mtime(), mtime);
        }
    }

    #[cfg(feature = "test-faults")]
    #[test]
    fn setattr_unsupported_after_truncate_is_failed_in_both_follow_modes() {
        use std::sync::Arc;
        use vfsi_core::internal::faults::{FaultScript, OpenFaultPoint};
        for follow in [false, true] {
            let (root, mut backend) = fs("setattr-partial-unsupported");
            std::fs::write(root.0.join("file"), b"original").unwrap();
            let fault = Arc::new(FaultScript::one(
                OpenFaultPoint::BeforeSetPermissions { index: 0 },
                std::io::Error::from(std::io::ErrorKind::Unsupported),
            ));
            backend.set_fault_injector(fault.clone());
            let attrs = [VfAttrs {
                file: FileOperand::from_path("/file"),
                masks: AttrMask::SIZE | AttrMask::MODE,
                size: 2,
                mode: 0o600,
                ..VfAttrs::default()
            }];
            let outcomes = if follow {
                backend.vsetattrs_raw_impl(&attrs)
            } else {
                backend.vsetattrs_raw_nofollow_impl(&attrs)
            }
            .unwrap();
            assert!(fault.is_consumed());
            assert_eq!(std::fs::read(root.0.join("file")).unwrap(), b"or");
            let error = outcomes[0].as_ref().unwrap_err();
            assert_eq!(error.state(), vfsi_core::FailureState::Failed);
            assert_eq!(error.cause().kind(), std::io::ErrorKind::Unsupported);
        }
    }

    #[cfg(all(feature = "test-faults", target_os = "linux"))]
    #[test]
    fn mkdir_initial_mode_never_exposes_unrequested_permissions() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;
        use vfsi_core::internal::faults::{FaultScript, OpenFaultPoint};
        const CHILD: &str = "VFSI_LOCAL_MKDIR_INITIAL_MODE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            run_filtered_test_child(
                "contract_tests::tests::mkdir_initial_mode_never_exposes_unrequested_permissions",
                CHILD,
            );
            return;
        }
        let (root, mut backend) = fs("mkdir-initial-mode");
        for mode in [0o700, 0o750] {
            let path = format!("/dir-{mode:o}");
            let script = Arc::new(FaultScript::one(
                OpenFaultPoint::BeforeSetPermissions { index: 0 },
                std::io::Error::from_raw_os_error(libc::EIO),
            ));
            backend.set_fault_injector(script.clone());
            let attrs = VfAttrs {
                file: FileOperand::from_path(&path),
                masks: AttrMask::MODE,
                mode,
                ..VfAttrs::default()
            };
            // SAFETY: this isolated child runs only this test; restore its
            // process-wide umask immediately after the mkdir operation.
            let previous = unsafe { libc::umask(0) };
            let result = backend.vmkdir_impl(&[attrs]).and_then(|outcomes| {
                vfsi_core::internal::collect_vec_result(Ok(outcomes), 1)
                    .map(|_| ())
                    .map_err(vfsi_core::IndexedError::into_cause)
            });
            unsafe { libc::umask(previous) };
            assert_eq!(test_native_code(&(result.unwrap_err())), libc::EIO as u32);
            assert!(script.is_consumed());
            assert_eq!(
                std::fs::metadata(root.0.join(path.trim_start_matches('/')))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o7777,
                mode,
                "the directory must be private even before post-creation chmod"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn raw_open_honors_directory_and_nofollow_flags() {
        let (root, mut backend) = fs("raw-open-flags");
        std::fs::write(root.0.join("file"), b"preserved").unwrap();
        std::fs::create_dir(root.0.join("directory")).unwrap();
        std::os::unix::fs::symlink("file", root.0.join("link")).unwrap();
        for (path, flags, expected) in [
            ("/file", libc::O_RDONLY | libc::O_DIRECTORY, libc::ENOTDIR),
            (
                "/link",
                libc::O_WRONLY | libc::O_TRUNC | libc::O_NOFOLLOW,
                libc::ELOOP,
            ),
        ] {
            let result = backend.open_raw_impl(Path::new(path), flags, 0);
            if let Ok(file) = &result {
                backend.close_impl(file).unwrap();
            }
            assert_eq!(test_native_code(&(result.unwrap_err())), expected as u32);
            assert_eq!(std::fs::read(root.0.join("file")).unwrap(), b"preserved");
        }
        // Directory flags still permit directories, and no-follow constrains
        // only the final component, preserving ordinary ancestor resolution.
        std::os::unix::fs::symlink(".", root.0.join("ancestor")).unwrap();
        for (path, flags) in [
            ("/directory", libc::O_RDONLY | libc::O_DIRECTORY),
            ("/ancestor/file", libc::O_RDONLY | libc::O_NOFOLLOW),
        ] {
            let file = backend.open_raw_impl(Path::new(path), flags, 0).unwrap();
            backend.close_impl(&file).unwrap();
        }
    }

    #[test]
    fn raw_read_only_append_keeps_the_descriptor_read_only() {
        use std::os::fd::AsRawFd;

        let (root, mut backend) = fs("raw-readonly-append");
        std::fs::write(root.0.join("file"), b"preserved").unwrap();
        let file = backend
            .open_raw_impl(Path::new("/file"), libc::O_RDONLY | libc::O_APPEND, 0)
            .unwrap();
        let descriptor = backend.open_files[&file.fd().unwrap()].file.as_raw_fd();
        // SAFETY: the backend retains this descriptor; F_GETFL reads its flags
        // without taking ownership or changing the descriptor.
        let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(flags & libc::O_ACCMODE, libc::O_RDONLY);
        assert_ne!(flags & libc::O_APPEND, 0);
        assert_eq!(backend.read_raw_impl(&file, 0, 9).unwrap(), b"preserved");
        let error = backend
            .vwrite_impl(&[WriteOp::new(&file, VfOffset::Cur, b"bad".as_slice())])
            .and_then(|outcomes| {
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                    .map_err(vfsi_core::IndexedError::into_cause)
            })
            .unwrap_err();
        assert_eq!(test_native_code(&(error)), libc::EBADF as u32);
        backend.close_impl(&file).unwrap();
        assert_eq!(std::fs::read(root.0.join("file")).unwrap(), b"preserved");
    }

    #[test]
    fn typed_append_and_truncate_open_an_existing_file() {
        let (root, mut backend) = fs("typed-append-truncate");
        for readable in [false, true] {
            std::fs::write(root.0.join("file"), b"stale").unwrap();
            let mut flags = OpenFlags::WRITE | OpenFlags::APPEND | OpenFlags::TRUNCATE;
            flags.set(OpenFlags::READ, readable);
            let file = backend.open_impl(&OpenOp::new("/file", flags)).unwrap();
            assert!(std::fs::read(root.0.join("file")).unwrap().is_empty());
            for (offset, data) in [(0, b"new".as_slice()), (3, b" tail".as_slice())] {
                let result = backend
                    .vwrite_impl(&[WriteOp::new(&file, VfOffset::Cur, data)])
                    .and_then(|outcomes| {
                        vfsi_sync::internal::collect_vec_result(Ok(outcomes), 1)
                            .map_err(vfsi_core::IndexedError::into_cause)
                    })
                    .unwrap();
                assert_eq!(result[0].offset, offset);
                assert_eq!(result[0].bytes_written, data.len());
            }
            backend.close_impl(&file).unwrap();
            assert_eq!(std::fs::read(root.0.join("file")).unwrap(), b"new tail");
        }
    }

    #[test]
    fn raw_read_only_creation_keeps_access_and_existing_contents() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::PermissionsExt;

        let (root, mut backend) = fs("raw-readonly-create");
        for append in [0, libc::O_APPEND] {
            let path = format!("/file-{append}");
            let native_path = root.0.join(path.trim_start_matches('/'));
            let flags = libc::O_RDONLY | libc::O_CREAT | append;
            let file = backend
                .open_raw_impl(Path::new(&path), flags, 0o600)
                .unwrap();
            let descriptor = backend.open_files[&file.fd().unwrap()].file.as_raw_fd();
            // SAFETY: the backend keeps this descriptor live; F_GETFL only reads flags.
            let actual = unsafe { libc::fcntl(descriptor, libc::F_GETFL) };
            assert!(actual >= 0);
            assert_eq!(actual & libc::O_ACCMODE, libc::O_RDONLY);
            assert_eq!(actual & libc::O_APPEND, append);
            backend.close_impl(&file).unwrap();

            std::fs::write(&native_path, b"preserved").unwrap();
            let mode = std::fs::metadata(&native_path)
                .unwrap()
                .permissions()
                .mode();
            let file = backend.open_raw_impl(Path::new(&path), flags, 0).unwrap();
            assert_eq!(backend.read_raw_impl(&file, 0, 9).unwrap(), b"preserved");
            backend.close_impl(&file).unwrap();
            assert_eq!(
                std::fs::metadata(&native_path)
                    .unwrap()
                    .permissions()
                    .mode(),
                mode
            );
        }
    }
    #[test]
    fn syscall_reads_keep_successes_after_bad_descriptor_access() {
        use crate::io::{Read, read_ordered};
        use std::{fs::File, sync::Arc};
        let root = TempRoot::new("independent-descriptor-read");
        std::fs::create_dir(&root.0).unwrap();
        let path = root.0.join("file");
        std::fs::write(&path, b"abc").unwrap();
        let good = Arc::new(File::open(&path).unwrap());
        let bad = Arc::new(File::options().write(true).open(&path).unwrap());
        let mut first = [99; 3];
        let mut invalid = [99; 3];
        let mut last = [99; 3];
        let result = read_ordered(&mut [
            Read {
                file: &good,
                offset: 0,
                buffer: &mut first,
            },
            Read {
                file: &bad,
                offset: 0,
                buffer: &mut invalid,
            },
            Read {
                file: &good,
                offset: 0,
                buffer: &mut last,
            },
        ]);
        assert_eq!(*result[0].as_ref().unwrap(), 3);
        assert_eq!(*result[2].as_ref().unwrap(), 3);
        assert_eq!(
            result[1].as_ref().unwrap_err().state(),
            FailureState::Failed
        );
        assert_eq!((first, invalid, last), (*b"abc", [99; 3], *b"abc"));
    }
    struct OutcomeReadExecutor {
        owned: bool,
        calls: std::sync::Arc<AtomicUsize>,
        prefix_failure: std::sync::Arc<std::sync::atomic::AtomicBool>,
        malformed_progress: bool,
    }
    impl crate::io::DescriptorIo for OutcomeReadExecutor {
        fn owned_read_window(&self) -> Option<usize> {
            self.owned.then_some(1024)
        }
        fn read(&mut self, operations: &mut [crate::io::Read<'_>]) -> Vec<OpResult<usize>> {
            use std::os::unix::fs::FileExt;
            self.calls.fetch_add(1, Ordering::Relaxed);
            if self.prefix_failure.swap(false, Ordering::Relaxed) {
                assert_eq!(operations.len(), 1);
                let op = &mut operations[0];
                let count = op.file.read_at(&mut op.buffer[..2], op.offset).unwrap();
                return vec![Err(OpError::unknown(
                    std::io::Error::from_raw_os_error(libc::EIO),
                    Some(IoProgress::Read(vfsi_core::api::ReadOutput::buffered(
                        if self.malformed_progress {
                            999
                        } else {
                            op.offset
                        },
                        count,
                        false,
                    ))),
                ))];
            }
            crate::io::read_ordered(operations)
        }
        fn write(&mut self, _: &[crate::io::Write<'_>]) -> Vec<vfsi_core::OpResult<usize>> {
            unreachable!()
        }
        fn sync(
            &mut self,
            _: &[&std::sync::Arc<std::fs::File>],
            _: bool,
        ) -> Vec<vfsi_core::OpResult<()>> {
            unreachable!()
        }
    }

    #[test]
    fn native_read_outcomes_isolate_invalid_handles_and_keep_one_valid_batch() {
        for owned in [false, true] {
            let root = TempRoot::new("read-outcome-handles");
            std::fs::create_dir(&root.0).unwrap();
            std::fs::write(root.0.join("file"), b"abcd").unwrap();
            let calls = std::sync::Arc::new(AtomicUsize::new(0));
            let mut fs = PosixBackend::new(
                root.0.clone(),
                OutcomeReadExecutor {
                    owned,
                    calls: calls.clone(),
                    prefix_failure: Default::default(),
                    malformed_progress: false,
                },
            )
            .unwrap();
            let good = fs
                .open_raw_impl(Path::new("/file"), libc::O_RDONLY, 0)
                .unwrap();
            let bad = fs
                .open_raw_impl(Path::new("/file"), libc::O_WRONLY, 0)
                .unwrap();
            let reads = [
                ReadOp::at(good.clone(), 0, 2),
                ReadOp::at(FileOperand::from_fd(i32::MAX), 0, 2),
                ReadOp::at(bad.clone(), 0, 2),
                ReadOp::at(good.clone(), 2, 2),
            ];
            let outcomes = fs.read_results(&reads).unwrap();
            assert_eq!(outcomes[0].as_ref().unwrap().data, b"ab");
            assert_eq!(outcomes[3].as_ref().unwrap().data, b"cd");
            assert_eq!(
                outcomes[1].as_ref().unwrap_err().state(),
                FailureState::NotAttempted
            );
            assert_eq!(
                outcomes[2].as_ref().unwrap_err().state(),
                FailureState::Failed
            );
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            let mut storage = [[99; 2]; 4];
            let mut buffers: Vec<_> = storage.iter_mut().map(|buffer| &mut buffer[..]).collect();
            let outcomes = fs.read_into_results(&reads, &mut buffers).unwrap();
            assert_eq!(outcomes[0].as_ref().unwrap().bytes_read, 2);
            assert_eq!(outcomes[3].as_ref().unwrap().bytes_read, 2);
            assert_eq!(storage, [*b"ab", [99; 2], [99; 2], *b"cd"]);
            assert_eq!(calls.load(Ordering::Relaxed), 2);
            assert!(fs.read_results(&[]).unwrap().is_empty());
            assert!(fs.read_into_results(&[], &mut []).unwrap().is_empty());
            let invalid = [ReadOp::at(FileOperand::from_fd(i32::MAX), 0, 2)];
            assert_eq!(
                fs.read_results(&invalid).unwrap()[0]
                    .as_ref()
                    .unwrap_err()
                    .state(),
                FailureState::NotAttempted
            );
            assert_eq!(
                calls.load(Ordering::Relaxed),
                2,
                "empty/invalid batches must not reach the executor"
            );
            fs.close_impl(&good).unwrap();
            fs.close_impl(&bad).unwrap();
        }
    }

    struct CardinalityReadExecutor {
        calls: std::sync::Arc<AtomicUsize>,
        adjustment: i8,
    }
    impl crate::io::DescriptorIo for CardinalityReadExecutor {
        fn owned_read_window(&self) -> Option<usize> {
            Some(1024)
        }
        fn read(&mut self, operations: &mut [crate::io::Read<'_>]) -> Vec<OpResult<usize>> {
            crate::io::read_ordered(operations)
        }
        fn read_owned(&mut self, operations: Vec<crate::io::OwnedRead>) -> Vec<OpResult<Vec<u8>>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let mut results = crate::io::read_owned_via_borrowed(self, operations);
            match self.adjustment {
                -1 => {
                    results.pop();
                }
                1 => results.push(Ok(Vec::new())),
                _ => {}
            }
            results
        }
        fn write(&mut self, _: &[crate::io::Write<'_>]) -> Vec<OpResult<usize>> {
            unreachable!()
        }
        fn sync(&mut self, _: &[&std::sync::Arc<std::fs::File>], _: bool) -> Vec<OpResult<()>> {
            unreachable!()
        }
    }

    #[test]
    fn owned_read_batches_preserve_dense_sparse_and_malformed_outcomes() {
        for mask in [0, 1, 2, 4, 7] {
            for adjustment in [-1, 0, 1] {
                for current in [false, true] {
                    for length in [0, 2] {
                        let root = TempRoot::new("owned-read-indexing");
                        std::fs::create_dir(&root.0).unwrap();
                        std::fs::write(root.0.join("file"), b"abcdef").unwrap();
                        let calls = std::sync::Arc::new(AtomicUsize::new(0));
                        let mut fs = PosixBackend::new(
                            root.0.clone(),
                            CardinalityReadExecutor {
                                calls: calls.clone(),
                                adjustment,
                            },
                        )
                        .unwrap();
                        let files: Vec<_> = (0..3)
                            .map(|index| {
                                let file = fs
                                    .open_raw_impl(Path::new("/file"), libc::O_RDONLY, 0)
                                    .unwrap();
                                fs.seek_raw_impl(&file, index * 2, SeekFrom::Set).unwrap();
                                file
                            })
                            .collect();
                        let reads: Vec<_> = files
                            .iter()
                            .enumerate()
                            .map(|(index, file)| {
                                ReadOp::new(
                                    if mask & (1 << index) == 0 {
                                        file.clone()
                                    } else {
                                        FileOperand::from_fd(i32::MAX)
                                    },
                                    if current {
                                        VfOffset::Cur
                                    } else {
                                        VfOffset::At(index as u64 * 2)
                                    },
                                    length,
                                )
                            })
                            .collect();
                        let results = fs.vread_impl(&reads).unwrap();
                        assert_eq!(results.len(), 3);
                        assert_eq!(calls.load(Ordering::Relaxed), usize::from(mask != 7));
                        for (index, result) in results.into_iter().enumerate() {
                            let valid = mask & (1 << index) == 0;
                            if !valid {
                                let error = result.unwrap_err();
                                assert_eq!(error.state(), FailureState::NotAttempted);
                                assert_eq!(error.cause().raw_os_error(), Some(libc::EBADF));
                            } else if adjustment != 0 {
                                let error = result.unwrap_err();
                                assert_eq!(error.state(), FailureState::Unknown);
                                assert!(error.progress().is_none());
                                assert_eq!(error.cause().kind(), std::io::ErrorKind::InvalidData);
                            } else {
                                let read = result.unwrap();
                                assert_eq!(read.offset, index as u64 * 2);
                                assert_eq!(read.data, &b"abcdef"[index * 2..index * 2 + length]);
                                assert!(!read.eof);
                            }
                            let advanced = current && valid && adjustment == 0;
                            assert_eq!(
                                fs.seek_raw_impl(&files[index], 0, SeekFrom::Cur).unwrap(),
                                (index * 2 + if advanced { length } else { 0 }) as i64
                            );
                        }
                        assert!(fs.vclose_impl(&files).unwrap().iter().all(Result::is_ok));
                    }
                }
            }
        }
    }

    #[test]
    fn native_read_error_prefix_updates_cursor_only_after_progress_validation() {
        for owned in [false, true] {
            for malformed_progress in [false, true] {
                let root = TempRoot::new("read-outcome-prefix");
                std::fs::create_dir(&root.0).unwrap();
                std::fs::write(root.0.join("file"), b"abcd").unwrap();
                let mut fs = PosixBackend::new(
                    root.0.clone(),
                    OutcomeReadExecutor {
                        owned,
                        calls: Default::default(),
                        prefix_failure: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
                            true,
                        )),
                        malformed_progress,
                    },
                )
                .unwrap();
                let file = fs
                    .open_raw_impl(Path::new("/file"), libc::O_RDONLY, 0)
                    .unwrap();
                let mut results = fs
                    .read_results(&[ReadOp::new(file.clone(), VfOffset::Cur, 4)])
                    .unwrap();
                let error = results.pop().unwrap().unwrap_err();
                assert_eq!(error.state(), FailureState::Unknown);
                if malformed_progress {
                    assert!(error.progress().is_none());
                    assert!(vfsi_core::transport_kind(error.cause()).is_some());
                } else {
                    let Some(IoProgress::Read(prefix)) = error.progress() else {
                        panic!("missing prefix")
                    };
                    assert_eq!(prefix.offset(), 0);
                    assert_eq!(prefix.data().unwrap(), b"ab");
                }
                let result = fs
                    .read_results(&[ReadOp::new(file.clone(), VfOffset::Cur, 2)])
                    .unwrap()
                    .pop()
                    .unwrap()
                    .unwrap();
                assert_eq!(result.offset, if malformed_progress { 0 } else { 2 });
                assert_eq!(result.data, if malformed_progress { b"ab" } else { b"cd" });
                fs.close_impl(&file).unwrap();
            }
        }
    }
    #[test]
    fn native_read_hook_preserves_per_input_outcomes() {
        let (_root, mut backend) = fs("native-read-outcomes");
        vfsi_sync::test_support::read_vector_outcomes(&mut backend, Path::new("/read-outcomes"));
    }
    #[test]
    fn native_write_hook_preserves_per_input_outcomes() {
        let (_root, mut backend) = fs("native-write-outcomes");
        vfsi_sync::test_support::write_vector_outcomes(
            &mut backend,
            Path::new("/write-outcomes"),
            vfsi_sync::FailureState::Failed,
        );
    }
    type WriteBatch = Vec<(u64, usize, usize)>;

    struct WriteOutcomeExecutor {
        results: Vec<OpResult<usize>>,
        ordered: bool,
        batches: std::sync::Arc<std::sync::Mutex<Vec<WriteBatch>>>,
    }
    impl crate::io::DescriptorIo for WriteOutcomeExecutor {
        fn ordered(&self) -> bool {
            self.ordered
        }
        fn read(&mut self, reads: &mut [crate::io::Read<'_>]) -> Vec<OpResult<usize>> {
            crate::io::read_ordered(reads)
        }
        fn write(&mut self, writes: &[crate::io::Write<'_>]) -> Vec<OpResult<usize>> {
            self.batches.lock().unwrap().push(
                writes
                    .iter()
                    .map(|write| (write.offset, write.data.as_ptr() as usize, write.data.len()))
                    .collect(),
            );
            std::mem::take(&mut self.results)
        }
        fn sync(
            &mut self,
            files: &[&std::sync::Arc<std::fs::File>],
            data_only: bool,
        ) -> Vec<OpResult<()>> {
            crate::io::sync_ordered(files, data_only)
        }
    }

    #[test]
    fn write_outcomes_keep_sparse_input_mapping_and_validate_executor_completions() {
        for ordered in [false, true] {
            for case in 0..6 {
                let results = match case {
                    0 => vec![
                        Ok(3),
                        Err(OpError::failed(
                            std::io::Error::from_raw_os_error(libc::EIO),
                            Some(IoProgress::Write { bytes_written: 1 }),
                        )),
                        Ok(3),
                    ],
                    1 => vec![Ok(3)],
                    2 => (0..4).map(|_| Ok(3)).collect(),
                    3 => vec![Ok(4), Ok(3), Ok(3)],
                    4 => vec![
                        Ok(3),
                        Err(OpError::failed(
                            std::io::Error::from_raw_os_error(libc::EIO),
                            Some(IoProgress::Write { bytes_written: 4 }),
                        )),
                        Ok(3),
                    ],
                    _ => vec![
                        Ok(3),
                        Err(OpError::failed(
                            std::io::Error::from_raw_os_error(libc::EIO),
                            Some(IoProgress::Read(vfsi_core::api::ReadOutput::buffered(
                                0, 1, false,
                            ))),
                        )),
                        Ok(3),
                    ],
                };
                let root = TempRoot::new("write-outcome-mapping");
                std::fs::create_dir(&root.0).unwrap();
                let batches = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
                let mut backend = PosixBackend::new(
                    root.0.clone(),
                    WriteOutcomeExecutor {
                        results,
                        ordered,
                        batches: batches.clone(),
                    },
                )
                .unwrap();
                let files: Vec<_> = (0..3)
                    .map(|index| {
                        backend
                            .open_raw_impl(
                                Path::new(&format!("/file-{index}")),
                                libc::O_CREAT | libc::O_RDWR,
                                0o600,
                            )
                            .unwrap()
                    })
                    .collect();
                let invalid = FileOperand::from_fd(i32::MAX);
                let writes = [
                    WriteOp::at(&files[0], 0, b"abc".as_slice()),
                    WriteOp::at(&invalid, 0, b"bad".as_slice()),
                    WriteOp::at(&files[1], 0, b"def".as_slice()),
                    WriteOp::at(&files[1], u64::MAX, b"bad".as_slice()),
                    WriteOp::at(&files[2], 0, b"ghi".as_slice()),
                ];
                let outcomes = backend.write_results(&writes).unwrap();
                assert_eq!(outcomes.len(), writes.len());
                assert_eq!(
                    *batches.lock().unwrap(),
                    [vec![
                        (0, writes[0].data().as_ptr() as usize, 3),
                        (0, writes[2].data().as_ptr() as usize, 3),
                        (0, writes[4].data().as_ptr() as usize, 3),
                    ]],
                    "valid siblings share one borrowed batch"
                );
                assert!(
                    backend
                        .open_files
                        .values()
                        .all(|open| open.identity.get().is_some() != ordered)
                );
                for (index, code) in [(1, libc::EBADF), (3, libc::EOVERFLOW)] {
                    let error = outcomes[index].as_ref().unwrap_err();
                    assert_eq!(error.state(), FailureState::NotAttempted);
                    assert_eq!(test_native_code(error.cause()), code as u32);
                }
                for index in [0, 2, 4] {
                    let failed = matches!(case, 1 | 2)
                        || case == 3 && index == 0
                        || [0, 4, 5].contains(&case) && index == 2;
                    if failed {
                        let error = outcomes[index].as_ref().unwrap_err();
                        if case == 0 {
                            assert_eq!(error.state(), FailureState::Failed);
                            assert_eq!(
                                error.progress(),
                                Some(&IoProgress::Write { bytes_written: 1 })
                            );
                        } else {
                            assert_eq!(error.state(), FailureState::Unknown);
                            assert!(vfsi_core::transport_kind(error.cause()).is_some());
                            assert!(error.progress().is_none());
                        }
                    } else {
                        let result = outcomes[index].as_ref().unwrap();
                        assert_eq!(result.file, *writes[index].file());
                        assert_eq!(
                            (result.offset, result.bytes_written, result.stable),
                            (0, 3, false)
                        );
                    }
                }
                assert!(
                    backend
                        .vclose_impl(&files)
                        .unwrap()
                        .iter()
                        .all(Result::is_ok)
                );
            }
        }
    }

    #[test]
    fn alias_write_failure_does_not_suppress_later_syscalls_or_race_the_executor() {
        let root = TempRoot::new("write-alias-outcomes");
        std::fs::create_dir(&root.0).unwrap();
        std::fs::write(root.0.join("file"), b"old").unwrap();
        std::fs::hard_link(root.0.join("file"), root.0.join("alias")).unwrap();
        let batches = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut backend = PosixBackend::new(
            root.0.clone(),
            WriteOutcomeExecutor {
                results: Vec::new(),
                ordered: false,
                batches: batches.clone(),
            },
        )
        .unwrap();
        let first = backend
            .open_raw_impl(Path::new("/file"), libc::O_RDONLY, 0)
            .unwrap();
        let last = backend
            .open_raw_impl(Path::new("/alias"), libc::O_RDWR, 0)
            .unwrap();
        let results = backend
            .write_results(&[
                WriteOp::at(&first, 0, b"bad".as_slice()),
                WriteOp::at(&last, 0, b"new".as_slice()),
            ])
            .unwrap();
        let error = results[0].as_ref().unwrap_err();
        assert_eq!(error.state(), FailureState::Failed);
        assert_eq!(test_native_code(error.cause()), libc::EBADF as u32);
        assert!(error.progress().is_none());
        assert_eq!(results[1].as_ref().unwrap().bytes_written, 3);
        assert_eq!(std::fs::read(root.0.join("file")).unwrap(), b"new");
        assert!(
            batches.lock().unwrap().is_empty(),
            "overlapping aliases use ordered syscalls"
        );
        assert!(
            backend
                .vclose_impl(&[first, last])
                .unwrap()
                .iter()
                .all(Result::is_ok)
        );
    }

    #[test]
    fn path_write_preflight_preserves_targets_and_continues_valid_siblings() {
        let (root, mut backend) = fs("write-preflight-outcomes");
        std::fs::write(root.0.join("existing"), b"preserved").unwrap();
        let existing = FileOperand::from_path("/existing");
        let missing = FileOperand::from_path("/missing");
        let saved = FileOperand::Saved;
        let last = FileOperand::from_path("/last");
        let writes = [
            WriteOp::at(&existing, u64::MAX, b"bad".as_slice())
                .with_creation()
                .with_truncate(),
            WriteOp::at(&missing, u64::MAX, b"bad".as_slice())
                .with_creation()
                .with_truncate(),
            WriteOp::new(&existing, VfOffset::Cur, b"bad".as_slice()).with_truncate(),
            WriteOp::at(&saved, 0, b"bad".as_slice()),
            WriteOp::at(&last, 0, b"new".as_slice()).with_creation(),
        ];
        let results = backend.write_results(&writes).unwrap();
        assert_eq!(results.len(), writes.len());
        for (index, code) in [
            (0, libc::EOVERFLOW),
            (1, libc::EOVERFLOW),
            (2, libc::EINVAL),
        ] {
            let error = results[index].as_ref().unwrap_err();
            assert_eq!(error.state(), FailureState::NotAttempted);
            if code == libc::EINVAL {
                assert_eq!(error.cause().kind(), std::io::ErrorKind::InvalidInput);
            } else {
                assert_eq!(test_native_code(error.cause()), code as u32);
            }
            assert!(error.progress().is_none());
        }
        assert_eq!(
            results[3].as_ref().unwrap_err().state(),
            FailureState::NotAttempted
        );
        assert_eq!(results[4].as_ref().unwrap().bytes_written, 3);
        assert_eq!(
            std::fs::read(root.0.join("existing")).unwrap(),
            b"preserved"
        );
        assert!(!root.0.join("missing").exists());
        assert_eq!(std::fs::read(root.0.join("last")).unwrap(), b"new");
    }

    #[test]
    fn unrepresentable_path_write_offsets_fail_before_create_or_truncate() {
        let (root, mut backend) = fs("write-signed-offset-preflight");
        let existing = FileOperand::from_path("/existing");
        let missing = FileOperand::from_path("/missing");
        for offset in [i64::MAX as u64, i64::MAX as u64 + 1, u64::MAX - 1] {
            std::fs::write(root.0.join("existing"), b"preserved").unwrap();
            let writes = [
                WriteOp::at(&existing, offset, b"x".as_slice()).with_truncate(),
                WriteOp::at(&missing, offset, b"x".as_slice()).with_creation(),
                WriteOp::new(&existing, VfOffset::End, b"!".as_slice()),
            ];
            let results = backend.vwrite_impl(&writes).unwrap();
            assert_eq!(results.len(), writes.len());
            for result in &results[..2] {
                let error = result.as_ref().unwrap_err();
                assert_eq!(error.state(), FailureState::NotAttempted);
                assert_eq!(test_native_code(error.cause()), libc::EOVERFLOW as u32);
                assert!(error.progress().is_none());
            }
            assert_eq!(results[2].as_ref().unwrap().offset, 9);
            assert_eq!(
                std::fs::read(root.0.join("existing")).unwrap(),
                b"preserved!"
            );
            assert!(!root.0.join("missing").exists());
        }
    }

    #[test]
    fn offset_preflight_preserves_empty_writes_and_append_positioning() {
        let (root, mut backend) = fs("write-offset-preflight-boundaries");
        std::fs::write(root.0.join("existing"), b"preserved").unwrap();
        let existing = FileOperand::from_path("/existing");
        for offset in [i64::MAX as u64, i64::MAX as u64 + 1, u64::MAX] {
            let result = backend
                .vwrite_impl(&[WriteOp::at(&existing, offset, b"".as_slice())])
                .unwrap()
                .pop()
                .unwrap()
                .unwrap();
            assert_eq!((result.offset, result.bytes_written), (offset, 0));
        }
        let append = backend
            .open_raw_impl(Path::new("/existing"), libc::O_WRONLY | libc::O_APPEND, 0)
            .unwrap();
        let result = backend
            .vwrite_impl(&[WriteOp::at(&append, u64::MAX, b"!".as_slice())])
            .unwrap()
            .pop()
            .unwrap()
            .unwrap();
        assert_eq!((result.offset, result.bytes_written), (9, 1));
        backend.close_impl(&append).unwrap();
        assert_eq!(
            std::fs::read(root.0.join("existing")).unwrap(),
            b"preserved!"
        );
    }

    #[test]
    fn append_reports_the_writing_descriptors_end() {
        use std::io::{Seek as _, Write as _};

        let (root, mut backend) = fs("concurrent-append-position");
        let path = root.0.join("log");
        std::fs::write(&path, b"start").unwrap();
        let mut other = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        let append = backend
            .open_raw_impl(Path::new("/log"), libc::O_WRONLY | libc::O_APPEND, 0)
            .unwrap();
        let empty = backend
            .writev_one(WriteOp::new(&append, VfOffset::Cur, b"".as_slice()))
            .unwrap();
        assert_eq!(empty.bytes_written, 0);
        assert_eq!(backend.seek_raw_impl(&append, 0, SeekFrom::Cur).unwrap(), 0);
        let first = backend
            .writev_one(WriteOp::new(&append, VfOffset::Cur, b"1".as_slice()))
            .unwrap();
        other.write_all(b"other").unwrap();
        let end = (&*backend.open_files[&append.fd().unwrap()].file)
            .stream_position()
            .unwrap();
        assert_eq!(end, 6);
        assert_eq!(first.offset + first.bytes_written as u64, end);

        let second = backend
            .writev_one(WriteOp::at(&append, 0, b"2".as_slice()))
            .unwrap();
        assert_eq!(second.offset, 11);
        assert_eq!(backend.seek_raw_impl(&append, 0, SeekFrom::Cur).unwrap(), 6);
        assert_eq!(std::fs::read(path).unwrap(), b"start1other2");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn short_write_errors_keep_real_kernel_prefixes_and_advance_only_confirmed_cursors() {
        const CHILD: &str = "VFSI_LOCAL_WRITE_PREFIX_LIMIT_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg(std::thread::current().name().unwrap())
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(String::from_utf8_lossy(&output.stdout).contains("running 1 test"));
            assert!(
                output.status.success(),
                "isolated write-limit test failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        // Only this dedicated child process changes its signal/file-size policy.
        // A real pwrite acknowledges three bytes, then the next pwrite fails.
        let limit = libc::rlimit {
            rlim_cur: 3,
            rlim_max: 3,
        };
        // SAFETY: signal disposition and limits affect only this test subprocess.
        assert_ne!(
            unsafe { libc::signal(libc::SIGXFSZ, libc::SIG_IGN) },
            libc::SIG_ERR
        );
        // SAFETY: limit points to an initialized rlimit; no parent/test state changes.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &limit) }, 0);
        for mode in 0..5 {
            let (root, mut backend) = fs("write-prefix-child");
            let first = backend
                .open_raw_impl(
                    Path::new("/first"),
                    libc::O_CREAT | libc::O_RDWR | if mode == 3 { libc::O_APPEND } else { 0 },
                    0o600,
                )
                .unwrap();
            let last = backend
                .open_raw_impl(Path::new("/last"), libc::O_CREAT | libc::O_RDWR, 0o600)
                .unwrap();
            let path = FileOperand::from_path("/first");
            let offset = match mode {
                1 | 3 => VfOffset::Cur,
                2 => VfOffset::End,
                _ => VfOffset::At(0),
            };
            let first_write = WriteOp::new(
                if mode == 4 { &path } else { &first },
                offset,
                b"abcdef".as_slice(),
            );
            let first_write = if mode == 4 {
                first_write.with_creation().with_truncate()
            } else {
                first_write
            };
            let results = backend
                .write_results(&[
                    first_write,
                    WriteOp::new(
                        &last,
                        if mode == 0 {
                            VfOffset::At(0)
                        } else {
                            VfOffset::Cur
                        },
                        b"z".as_slice(),
                    ),
                ])
                .unwrap();
            let error = results[0].as_ref().unwrap_err();
            assert_eq!(error.state(), FailureState::Failed);
            assert_eq!(test_native_code(error.cause()), libc::EFBIG as u32);
            assert_eq!(
                error.progress(),
                Some(&IoProgress::Write { bytes_written: 3 })
            );
            assert_eq!(results[1].as_ref().unwrap().bytes_written, 1);
            assert_eq!(std::fs::read(root.0.join("first")).unwrap(), b"abc");
            assert_eq!(std::fs::read(root.0.join("last")).unwrap(), b"z");
            assert_eq!(
                backend.seek_raw_impl(&first, 0, SeekFrom::Cur).unwrap(),
                if [1, 3].contains(&mode) { 3 } else { 0 }
            );
            assert_eq!(
                backend.seek_raw_impl(&last, 0, SeekFrom::Cur).unwrap(),
                if mode == 0 { 0 } else { 1 }
            );
            assert!(
                backend
                    .vclose_impl(&[first, last])
                    .unwrap()
                    .iter()
                    .all(Result::is_ok)
            );
        }
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn dependent_descriptor_reads_work_without_spare_file_descriptors() {
        const CHILD: &str = "VFSI_LOCAL_EXHAUSTED_READ_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let (_root, mut fs) = fs("exhausted-read");
            write(&mut fs, "/file", b"abcdef");
            let file = fs
                .open_raw_impl(Path::new("/file"), libc::O_RDONLY, 0)
                .unwrap();
            let mut original = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            assert_eq!(
                unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut original) },
                0
            );
            let limit = libc::rlimit {
                rlim_cur: original.rlim_cur.min(64),
                ..original
            };
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
            let mut held = Vec::new();
            loop {
                match std::fs::File::open("/dev/null") {
                    Ok(file) => held.push(file),
                    Err(error) => {
                        assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
                        break;
                    }
                }
            }
            let reads = [
                ReadOp::new(file.clone(), VfOffset::Cur, 2),
                ReadOp::new(file.clone(), VfOffset::Cur, 2),
            ];
            let results = fs.vread_impl(&reads);
            let tail = fs.read_impl(&ReadOp::new(file.clone(), VfOffset::Cur, 2));
            drop(held);
            assert_eq!(
                unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &original) },
                0
            );
            let results = results.unwrap();
            assert_eq!(results[0].as_ref().unwrap().data, b"ab");
            assert_eq!(results[1].as_ref().unwrap().data, b"cd");
            let tail = tail.unwrap();
            assert_eq!((tail.offset, tail.data), (4, b"ef".to_vec()));
            fs.close_impl(&file).unwrap();
            return;
        }
        let test_name = std::thread::current().name().unwrap().to_owned();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test_name])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&output.stdout).contains("running 1 test"));
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[test]
    fn extent_copy_rejects_nonregular_files_before_copying_and_keeps_healthy_siblings() {
        use std::os::unix::ffi::OsStrExt;

        const CHILD: &str = "VFSI_LOCAL_COPY_NONREGULAR_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            run_filtered_test_child(
                "contract_tests::tests::extent_copy_rejects_nonregular_files_before_copying_and_keeps_healthy_siblings",
                CHILD,
            );
            return;
        }

        let (root, mut backend) = fs("copy-nonregular");
        std::fs::write(root.0.join("source"), b"abc").unwrap();
        std::fs::create_dir(root.0.join("directory")).unwrap();
        let fifo = std::ffi::CString::new(root.0.join("fifo").as_os_str().as_bytes()).unwrap();
        // SAFETY: fifo is a valid NUL-terminated path under the private test root.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);

        let pairs = [
            ExtentPair::new("/directory", 0, "/from-directory", 0, None),
            ExtentPair::new("/fifo", 0, "/from-fifo", 0, Some(0)),
            ExtentPair::new("/source", 0, "/fifo", 0, None),
            ExtentPair::new("/source", 0, "/valid", 0, None),
        ];
        let outcomes = backend.vcopy_data_impl(&pairs).unwrap();
        assert_eq!(
            outcomes[0].as_ref().unwrap_err().cause().raw_os_error(),
            Some(libc::EISDIR)
        );
        assert!(outcomes[1].is_err() && outcomes[2].is_err());
        assert!(!root.0.join("from-directory").exists());
        assert!(!root.0.join("from-fifo").exists());
        assert!(outcomes[3].is_ok());
        assert_eq!(std::fs::read(root.0.join("valid")).unwrap(), b"abc");
    }

    #[test]
    fn impossible_copy_offset_leaves_missing_destinations_absent() {
        let (root, mut backend) = fs("copy-offset-preflight");
        std::fs::write(root.0.join("source"), b"abc").unwrap();
        let impossible = i64::MAX as u64 + 1;
        let pairs = [
            ExtentPair::new("/source", 0, "/invalid", impossible, Some(1)),
            ExtentPair::new("/source", 0, "/empty", impossible, Some(0)),
            ExtentPair::new("/source", impossible, "/invalid-source", 0, None),
            ExtentPair::new("/source", 1, "/valid", 1, Some(u64::MAX)),
            ExtentPair::new("/source", impossible, "/zero", 0, Some(0)),
        ];
        let outcomes = backend.vcopy_data_impl(&pairs).unwrap();
        for (outcome, file) in outcomes[..3]
            .iter()
            .zip(["invalid", "empty", "invalid-source"])
        {
            assert_eq!(
                outcome.as_ref().unwrap_err().cause().kind(),
                std::io::ErrorKind::InvalidInput
            );
            assert!(!root.0.join(file).exists());
        }
        assert!(outcomes[3].is_ok() && outcomes[4].is_ok());
        assert_eq!(std::fs::read(root.0.join("zero")).unwrap(), b"");
        assert_eq!(std::fs::read(root.0.join("valid")).unwrap(), b"\0bc");
    }
    #[test]
    fn copy_offsets_preserve_prefix_and_truncate_at_actual_end() {
        let (root, mut backend) = fs("copy-offsets");
        std::fs::write(root.0.join("source"), b"0123456789").unwrap();
        for (length, expected) in [
            (Some(4), &b"ab3456"[..]),
            (Some(12), b"ab3456789"),
            (None, b"ab3456789"),
            (Some(0), b"ab"),
        ] {
            let dst = root.0.join("destination");
            std::fs::write(&dst, b"abcdefghijk").unwrap();
            let pair = ExtentPair::new("/source", 3, "/destination", 2, length);
            let outcomes = backend.copy_data_with_counts(&[pair]).unwrap();
            assert_eq!(*outcomes[0].as_ref().unwrap(), (expected.len() - 2) as u64);
            assert_eq!(std::fs::read(dst).unwrap(), expected);
        }
    }

    #[test]
    fn copy_range_overflow_preserves_destinations_and_siblings() {
        let (root, mut backend) = fs("copy-overflow-preflight");
        std::fs::write(root.0.join("source"), b"abc").unwrap();
        std::fs::write(root.0.join("existing"), b"keep").unwrap();
        let end = i64::MAX as u64;
        let pairs = [
            ExtentPair::new("/source", 0, "/missing", end, Some(1)),
            ExtentPair::new("/source", 1, "/existing", end - 1, None),
            ExtentPair::new("/source", 1, "/valid", 1, Some(u64::MAX)),
        ];
        let outcomes = backend.copy_data_with_counts(&pairs).unwrap();
        for outcome in &outcomes[..2] {
            assert_eq!(
                outcome.as_ref().unwrap_err().cause().raw_os_error(),
                Some(libc::EOVERFLOW)
            );
        }
        assert!(!root.0.join("missing").exists());
        assert_eq!(std::fs::read(root.0.join("existing")).unwrap(), b"keep");
        assert_eq!(outcomes[2].as_ref().unwrap(), &2);
        assert_eq!(std::fs::read(root.0.join("valid")).unwrap(), b"\0bc");
    }

    #[test]
    fn finite_forward_alias_copy_stops_at_original_source_eof() {
        for hard_link in [false, true] {
            for destination in [4, 6, 12] {
                for source in [0, 1] {
                    let (root, mut fs) = fs("finite-forward-alias");
                    std::fs::write(root.0.join("source"), b"abcd").unwrap();
                    let target = if hard_link {
                        std::fs::hard_link(root.0.join("source"), root.0.join("alias")).unwrap();
                        "/alias"
                    } else {
                        "/source"
                    };
                    let pair = ExtentPair::new("/source", source, target, destination, Some(8));
                    let outcomes = fs.vcopy_data_impl(&[pair]).unwrap();
                    assert!(outcomes[0].is_ok(), "{outcomes:?}");
                    let mut expected = b"abcd".to_vec();
                    expected.resize(destination as usize, 0);
                    expected.extend_from_slice(&b"abcd"[source as usize..]);
                    assert_eq!(
                        std::fs::read(root.0.join("source")).unwrap(),
                        expected,
                        "hardlink={hard_link}, source={source}, destination={destination}"
                    );
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn rooted_symlink_resolves_parent_after_intermediate_link() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let base = root.path();
    std::fs::create_dir_all(base.join("nested/dir")).unwrap();
    symlink("/nested/dir", base.join("alias")).unwrap();
    symlink("/alias/../data", base.join("link")).unwrap();
    std::fs::write(base.join("data"), b"untouched").unwrap();
    let fs = crate::rooted_client(base).unwrap();
    fs.vwrite(&[("/link", b"created")]).unwrap();
    assert_eq!(std::fs::read(base.join("data")).unwrap(), b"untouched");
    assert_eq!(std::fs::read(base.join("nested/data")).unwrap(), b"created");
    assert_eq!(fs.read("/link").unwrap(), b"created");
    symlink("/missing/../data", base.join("broken")).unwrap();
    assert_eq!(
        fs.read("/broken").unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
}

#[test]
fn rooted_invalid_component_cannot_disappear_before_mutation() {
    let root = tempfile::tempdir().unwrap();
    let victim = root.path().join("victim");
    std::fs::write(&victim, b"original").unwrap();
    let fs = crate::rooted_client(root.path()).unwrap();
    let invalid = Path::new("parent/bad\0/../child");
    assert!(fs.create_dir_all(invalid).is_err());
    let mut backend = crate::backend(root.path()).unwrap();
    assert!(backend.ensure_dir_impl(invalid, 0o755).is_err());
    assert!(!root.path().join("parent").exists());
    for path in ["bad\0/../victim", "/bad\0/../victim"] {
        assert!(fs.vwrite(&[(path, b"changed")]).is_err());
        assert!(fs.remove_file(path).is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"original");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn scoped_lookups_only_retry_transient_resolution_failures() {
    for (code, expected) in [(libc::EAGAIN, 4), (libc::EACCES, 1)] {
        let mut calls = 0;
        let error = super::retry_lookup(|| {
            calls += 1;
            Err(std::io::Error::from_raw_os_error(code))
        })
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(code));
        assert_eq!(calls, expected);
    }
    let mut first = true;
    assert_eq!(
        super::retry_lookup(|| {
            if std::mem::take(&mut first) {
                Err(std::io::Error::from_raw_os_error(libc::EAGAIN))
            } else {
                Ok(5)
            }
        })
        .unwrap(),
        5
    );
}
