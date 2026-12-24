use vfsi_sync::test_support::test_native_code;
use vnfs::ScalarExt;
use vnfs::files::{Vfsi, VfsiExt};

pub fn check<C: Vfsi>(fs: &C, other: &C, namespace: &impl Vfsi, verify: &impl Vfsi) {
    use vnfs::directory::{OpenedDir, RemoveOptions};
    assert!(fs.vopen_dirs_each(&[] as &[&str]).unwrap().is_empty());
    assert!(
        fs.vempty_open_dirs_each(&[], RemoveOptions::default())
            .unwrap()
            .is_empty()
    );
    namespace
        .vmkdir_ops_each(&[
            vnfs::directory::CreateDirOp::new("/a", 0o755),
            vnfs::directory::CreateDirOp::new("/b", 0o755),
            vnfs::directory::CreateDirOp::new("/outside", 0o755),
        ])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_core::internal::collect_vec_result(Ok(outcomes), count).map(|_| ())
        })
        .unwrap();
    namespace.write("/a/file", b"original").unwrap();
    namespace.write("/b/file", b"second").unwrap();
    namespace.write("/outside/keep", b"outside").unwrap();
    namespace.symlink("../outside", "/a/link").unwrap();
    namespace.symlink("/b", "/dir_link").unwrap();
    let outcomes = fs
        .vopen_dirs_each(&["/a", "/missing", "/b", "/dir_link", "/a/file"])
        .unwrap();
    assert_eq!(outcomes.len(), 5);
    assert!(outcomes[0].is_ok() && outcomes[2].is_ok());
    for index in [1, 3, 4] {
        let error = outcomes[index].as_ref().err().expect("failed input");

        assert!(error.progress().is_none());
    }
    let mut dirs: Vec<_> = outcomes.into_iter().filter_map(Result::ok).collect();
    namespace.rename("/a", "/moved").unwrap();
    namespace.mkdir("/a").unwrap();
    namespace.write("/a/keep", b"replacement").unwrap();
    assert_eq!(dirs[0].path(), std::path::Path::new("/a"));
    let foreign = other.vopen_dirs_each(&["/b"]).unwrap().remove(0).unwrap();
    // The retained-handle removals and subsequent writes share the same
    // direct server view. The kernel fixture client can cache removed inodes.
    for options in [
        RemoveOptions::default(),
        RemoveOptions::new().with_continue_on_error(true),
    ] {
        verify.write("/moved/file", b"original").unwrap();
        let outcomes = fs
            .vempty_open_dirs_each(&[&dirs[0], &foreign], options)
            .unwrap();
        assert_eq!(outcomes.len(), 2);
        assert!(outcomes[0].is_ok());
        assert_eq!(
            test_native_code(outcomes[1].as_ref().unwrap_err().cause()),
            libc::EBADF as u32
        );
        assert!(verify.list("/moved").unwrap().is_empty());
        assert_eq!(verify.read("/a/keep").unwrap(), b"replacement");
    }
    verify.write("/moved/file", b"original").unwrap();
    dirs[1].try_close().unwrap();
    dirs[1].try_close().unwrap();
    let outcomes = fs
        .vempty_open_dirs_each(&[&dirs[1], &dirs[0]], RemoveOptions::default())
        .unwrap();
    assert_eq!(outcomes.len(), 2);
    let error = outcomes[0].as_ref().unwrap_err();
    assert_eq!(error.state(), vfsi_core::FailureState::NotAttempted);
    assert_eq!(test_native_code(error.cause()), libc::EBADF as u32);
    assert!(outcomes[1].is_ok());
    assert!(verify.list("/moved").unwrap().is_empty());
    // Successful borrowed owners stay live and can empty the renamed directory again.
    verify.write("/moved/again", b"second pass").unwrap();
    let second = fs.vopen_dirs_each(&["/b"]).unwrap().remove(0).unwrap();
    let outcomes = fs
        .vempty_open_dirs_each(
            &[&dirs[0], &second],
            RemoveOptions::new().with_batch_size(std::num::NonZeroUsize::new(1)),
        )
        .unwrap();
    assert!(
        matches!(outcomes.as_slice(), [Ok(()), Ok(())]),
        "{outcomes:?}"
    );
    assert!(verify.list("/moved").unwrap().is_empty());
    assert!(verify.list("/b").unwrap().is_empty());
    assert_eq!(verify.read("/a/keep").unwrap(), b"replacement");
    assert_eq!(verify.read("/outside/keep").unwrap(), b"outside");
    verify.write("/b/new", b"scalar").unwrap();
    fs.empty_tree("/b").unwrap();
    assert!(verify.list("/b").unwrap().is_empty());
    for dir in dirs {
        dir.close().unwrap();
    }
    second.close().unwrap();
    foreign.close().unwrap();
}
