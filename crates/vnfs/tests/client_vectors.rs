#![cfg(all(feature = "auto", target_os = "linux"))]
use vfsi_sync::test_support::test_native_code;
use vnfs::directory::{Attributes, AttrsOptions};
use vnfs::files::{OpenFlags, OpenOp, Vfsi, VfsiExt, WriteOp};

fn writes<C: Vfsi>(fs: &C) {
    let files = fs
        .open_batch(&[
            OpenOp::new("/a", OpenFlags::READ | OpenFlags::WRITE | OpenFlags::CREATE),
            OpenOp::new("/b", OpenFlags::READ | OpenFlags::WRITE | OpenFlags::CREATE),
        ])
        .unwrap();
    let payload = b"payload";
    let op = WriteOp::at(&files[0], 3, payload);
    assert!(std::ptr::eq(op.file(), &files[0]));
    assert_eq!(op.data().as_ptr(), payload.as_ptr());
    assert_eq!(op.offset(), 3);
    let results = fs
        .write_batch([op, WriteOp::at(&files[1], 0, b"abc")], Default::default())
        .unwrap();
    assert_eq!(
        results
            .iter()
            .map(|r| (r.offset, r.bytes_written))
            .collect::<Vec<_>>(),
        [(3, 7), (0, 3)]
    );
    assert_eq!(
        std::io::Seek::stream_position(&mut fs.std_io(&files[0])).unwrap(),
        0
    );
    fs.write_batch(
        [
            WriteOp::at(&files[1], 0, b"first"),
            WriteOp::at(&files[1], 2, b"XX"),
        ],
        vnfs::files::WriteOptions::new().with_write_all(true),
    )
    .unwrap();
    assert_eq!(fs.read_files(&["/b"]).unwrap(), [b"fiXXt".to_vec()]);
    fs.write_batch(
        [WriteOp::at(&files[0], 0, b"")],
        vnfs::files::WriteOptions::new().with_write_all(true),
    )
    .unwrap();
    fs.close_files(files).unwrap();
}

#[test]
fn write_batches_accept_owned_and_borrowed_operations() {
    let root = tempfile::tempdir().unwrap();
    let fs = vnfs::posix::Posix::new(root.path()).unwrap();
    let file = fs.create("/output").unwrap();
    let options = vnfs::files::WriteOptions::new().with_write_all(true);
    let op = |offset| WriteOp::at(&file, offset, b"x");

    fs.write_batch([op(0)], options).unwrap();
    let writes = vec![op(1), op(2)];
    fs.write_batch(&writes[..1], options).unwrap();
    assert_eq!(fs.read("/output").unwrap(), b"xx");
    fs.write_batch(writes, options).unwrap();

    fs.vwrite([op(3)], options).unwrap()[0].as_ref().unwrap();
    let writes = vec![op(4), op(5)];
    fs.vwrite(&writes[..1], options).unwrap()[0]
        .as_ref()
        .unwrap();
    assert_eq!(fs.read("/output").unwrap(), b"xxxxx");
    for result in fs.vwrite(writes, options).unwrap() {
        result.unwrap();
    }
    assert_eq!(fs.read("/output").unwrap(), b"xxxxxx");
}

#[test]
fn portable_writes_on_mounted_and_auto() {
    for auto in [false, true] {
        let root = tempfile::tempdir().unwrap();
        if auto {
            writes(&vnfs::mounted::Auto::new(root.path()).unwrap());
        } else {
            writes(&vnfs::posix::Posix::new(root.path()).unwrap());
        }
    }
}

#[test]
fn strict_complete_writes_preserve_healthy_effects_around_rejected_inputs() {
    let root = tempfile::tempdir().unwrap();
    let fs = vnfs::posix::Posix::new(root.path()).unwrap();
    let other = vnfs::posix::Posix::new(root.path()).unwrap();
    let file = fs.create("/a").unwrap();
    fs.write_batch(
        [WriteOp::at(&file, 0, b"keep")],
        vnfs::files::WriteOptions::new().with_write_all(true),
    )
    .unwrap();
    let foreign = other.create("/b").unwrap();
    let error = fs
        .write_batch(
            [
                WriteOp::at(&file, 0, b"bad!"),
                WriteOp::at(&foreign, 0, b""),
            ],
            vnfs::files::WriteOptions::new().with_write_all(true),
        )
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
    let error = fs
        .write_batch(
            [
                WriteOp::at(&file, 0, b"bad!"),
                WriteOp::at(&file, u64::MAX, b"xx"),
            ],
            vnfs::files::WriteOptions::new().with_write_all(true),
        )
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(fs.read_files(&["/a"]).unwrap(), [b"bad!".to_vec()]);
    assert_eq!(
        vfsi_core::internal::errors::operation(error.cause()),
        Some("vwrite_native")
    );
    assert_eq!(
        vfsi_core::internal::errors::path(error.cause()),
        Some(std::path::Path::new("/a"))
    );
    assert_eq!(test_native_code(error.cause()), libc::EOVERFLOW as u32);
    let mut closed = fs.create("/closed").unwrap();
    closed.try_close().unwrap();
    assert_eq!(
        fs.write_batch(
            [WriteOp::at(&file, 0, b"bad!"), WriteOp::at(&closed, 0, b"")],
            vnfs::files::WriteOptions::new().with_write_all(true)
        )
        .unwrap_err()
        .index(),
        Some(1)
    );
    assert_eq!(fs.read_files(&["/a"]).unwrap(), [b"bad!".to_vec()]);
}

fn attrs_query<C: Vfsi>(fs: &C) {
    assert!(
        fs.attrs_with_options("/link", AttrsOptions::new())
            .unwrap()
            .is_file()
    );
    assert!(
        fs.attrs_with_options(
            "/link",
            AttrsOptions::new().with_follow_final_symlink(false)
        )
        .unwrap()
        .is_symlink()
    );
    let scalar = fs
        .attrs_with_options("/a", AttrsOptions::new().with_fields(Attributes::FILEID))
        .unwrap();
    assert!(scalar.file_id().is_some());
    assert_eq!(scalar.len(), None);
    let follow = fs.attrs_targets(&["/link", "/a"]).unwrap();
    assert!(follow.iter().all(|m| m.is_file() && m.len() == Some(3)));
    let links = fs
        .attrs_targets_with_options(
            &["/a", "/link", "/dangling"],
            AttrsOptions::new().with_follow_final_symlink(false),
        )
        .unwrap();
    assert!(links[0].is_file());
    assert!(links[1].is_symlink());
    assert!(links[2].is_symlink());
    assert!(fs.attrs("/link").unwrap().is_file());
    assert!(fs.attrs_nofollow("/link").unwrap().is_symlink());
    assert!(fs.attrs("/dangling").is_err());
    let partial = fs
        .attrs_targets_with_options(&["/a"], AttrsOptions::new().with_fields(Attributes::FILEID))
        .unwrap();
    assert!(partial[0].file_id().is_some());
    assert_eq!(
        partial[0].len(),
        None,
        "unrequested size must remain absent/default"
    );
    assert_eq!(
        fs.attrs_targets(&["/a", "/missing"]).unwrap_err().index(),
        Some(1)
    );
    assert_eq!(
        fs.attrs_targets(&["/a", "/dangling"]).unwrap_err().index(),
        Some(1)
    );
    assert!(
        fs.attrs_targets_with_options(&[] as &[&str], AttrsOptions::default())
            .unwrap()
            .is_empty()
    );
    assert!(
        fs.attrs_with_options(
            "/link",
            vnfs::directory::AttrsOptions::new()
                .with_fields(Attributes::MODE)
                .with_follow_final_symlink(false)
        )
        .unwrap()
        .is_symlink()
    );
}

#[test]
fn consolidated_metadata_fields_and_symlinks_on_mounted_and_auto() {
    for auto in [false, true] {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a"), b"abc").unwrap();
        std::os::unix::fs::symlink("a", root.path().join("link")).unwrap();
        std::os::unix::fs::symlink("missing", root.path().join("dangling")).unwrap();
        if auto {
            attrs_query(&vnfs::mounted::Auto::new(root.path()).unwrap());
        } else {
            attrs_query(&vnfs::posix::Posix::new(root.path()).unwrap());
        }
    }
}

struct ChangingTarget<'a, F> {
    first: vnfs::files::Target<'a, F>,
    later: vnfs::files::Target<'a, F>,
    calls: std::cell::Cell<usize>,
}
impl<'a, F> ChangingTarget<'a, F> {
    fn new(first: vnfs::files::Target<'a, F>, later: vnfs::files::Target<'a, F>) -> Self {
        Self {
            first,
            later,
            calls: std::cell::Cell::new(0),
        }
    }
}
impl<F> vnfs::files::AsTarget<F> for ChangingTarget<'_, F> {
    fn as_target(&self) -> vnfs::files::Target<'_, F> {
        let calls = self.calls.replace(self.calls.get() + 1);
        if calls == 0 { self.first } else { self.later }
    }
}

fn stable_targets<C: Vfsi>(fs: &C, other: &C) {
    use vnfs::directory::SetAttrsOp;
    use vnfs::files::{FileHandle, Target};
    let file = fs.create("/original").unwrap();
    fs.write_batch([WriteOp::at(&file, 0, b"original")], Default::default())
        .unwrap();
    let foreign = other.create("/foreign").unwrap();
    let targets = [ChangingTarget::new(
        Target::File(&file),
        Target::File(&foreign),
    )];
    assert_eq!(fs.attrs_targets(&targets).unwrap()[0].len(), Some(8));
    assert_eq!(targets[0].calls.get(), 1);
    targets[0].calls.set(0);
    assert_eq!(fs.filesystem_stats_targets(&targets).unwrap().len(), 1);
    assert_eq!(targets[0].calls.get(), 1);
    let updates = [SetAttrsOp::new(ChangingTarget::new(
        Target::File(&file),
        Target::File(&foreign),
    ))
    .len(2)];
    fs.set_attrs_batch(&updates).unwrap();
    assert_eq!(updates[0].target().calls.get(), 1);
    assert_eq!(fs.attrs("/original").unwrap().len(), Some(2));
    assert_eq!(other.attrs("/foreign").unwrap().len(), Some(0));

    // Error context must use the same prepared operand, too.
    let missing = std::path::Path::new("/missing");
    let targets = [ChangingTarget::new(
        Target::Path(missing),
        Target::File(&file),
    )];
    let error = fs.attrs_targets(&targets).unwrap_err();
    assert_eq!(
        vfsi_core::internal::errors::path(error.cause()),
        Some(missing)
    );
    assert_eq!(targets[0].calls.get(), 1);
    targets[0].calls.set(0);
    let error = fs.filesystem_stats_targets(&targets).unwrap_err();
    assert_eq!(
        vfsi_core::internal::errors::path(error.cause()),
        Some(missing)
    );
    assert_eq!(targets[0].calls.get(), 1);
    let updates = [SetAttrsOp::new(ChangingTarget::new(
        Target::Path(missing),
        Target::File(&file),
    ))
    .len(0)];
    let error = fs.set_attrs_batch(&updates).unwrap_err();
    assert_eq!(
        vfsi_core::internal::errors::path(error.cause()),
        Some(missing)
    );
    assert_eq!(updates[0].target().calls.get(), 1);
    assert_eq!(fs.attrs("/original").unwrap().len(), Some(2));
    file.close().unwrap();
    foreign.close().unwrap();
}

#[test]
fn custom_targets_are_prepared_once_on_mounted_and_auto() {
    for auto in [false, true] {
        let root = tempfile::tempdir().unwrap();
        if auto {
            stable_targets(
                &vnfs::mounted::Auto::new(root.path()).unwrap(),
                &vnfs::mounted::Auto::new(root.path()).unwrap(),
            );
        } else {
            stable_targets(
                &vnfs::posix::Posix::new(root.path()).unwrap(),
                &vnfs::posix::Posix::new(root.path()).unwrap(),
            );
        }
    }
}

#[test]
fn path_contents_removal_and_retained_directory_handles() {
    fn check(fs: &impl Vfsi) {
        use vnfs::directory::RemoveOptions;
        fs.create_dir("/dir").unwrap();
        fs.write("/dir/keep", b"keep").unwrap();
        assert!(fs.vopen_dirs(&[] as &[&str]).unwrap().is_empty());
        let handle = fs.vopen_dirs(&["/dir"]).unwrap().remove(0).unwrap();
        assert!(fs.vempty_trees(&[], Default::default()).unwrap().is_empty());
        assert_eq!(fs.read("/dir/keep").unwrap(), b"keep");

        fs.create_dir_all("/dir/sub").unwrap();
        fs.write("/dir/sub/file", b"nested").unwrap();
        fs.create_dir("/outside").unwrap();
        fs.write("/outside/keep", b"outside").unwrap();
        fs.symlink("../outside", "/dir/link").unwrap();
        fs.symlink("dir", "/dir-link").unwrap();
        for path in ["/dir-link", "/dir/keep"] {
            assert_eq!(
                fs.empty_tree(path).unwrap_err().kind(),
                vnfs::error::ErrorKind::NotADirectory
            );
            assert_eq!(fs.read("/dir/keep").unwrap(), b"keep");
        }
        fs.empty_tree("/dir").unwrap();
        assert!(fs.attrs("/dir").unwrap().is_dir());
        assert!(fs.list("/dir").unwrap().is_empty());
        assert_eq!(fs.read("/outside/keep").unwrap(), b"outside");

        fs.write("/dir/file", b"original").unwrap();
        fs.rename("/dir", "/moved").unwrap();
        fs.create_dir("/dir").unwrap();
        fs.write("/dir/file", b"replacement").unwrap();
        fs.empty_tree("/dir").unwrap();
        assert!(fs.list("/dir").unwrap().is_empty());
        assert_eq!(fs.read("/moved/file").unwrap(), b"original");
        fs.vempty_trees(&[&handle], RemoveOptions::default())
            .unwrap()
            .remove(0)
            .unwrap();
        assert!(fs.attrs("/moved").unwrap().is_dir());
        assert!(fs.list("/moved").unwrap().is_empty());
        assert_eq!(fs.read("/outside/keep").unwrap(), b"outside");
    }
    for auto in [false, true] {
        let root = tempfile::tempdir().unwrap();
        if auto {
            check(&vnfs::mounted::Auto::new(root.path()).unwrap());
        } else {
            check(&vnfs::posix::Posix::new(root.path()).unwrap());
        }
    }
}

#[path = "support/metadata_results.rs"]
mod metadata_results;

#[test]
fn metadata_outcomes_on_posix_and_mounted_routing() {
    for auto in [false, true] {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("metadata")).unwrap();
        if auto {
            metadata_results::check(
                &vnfs::mounted::Auto::new(root.path()).unwrap(),
                &vnfs::mounted::Auto::new(root.path()).unwrap(),
                "/metadata",
            );
        } else {
            metadata_results::check(
                &vnfs::posix::Posix::new(root.path()).unwrap(),
                &vnfs::posix::Posix::new(root.path()).unwrap(),
                "/metadata",
            );
        }
    }
}

#[path = "support/read_results.rs"]
mod read_results;

#[test]
fn mixed_read_outcomes_on_posix_and_mounted_routing() {
    for auto in [false, true] {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("reads")).unwrap();
        if auto {
            read_results::check(
                &vnfs::mounted::Auto::new(root.path()).unwrap(),
                &vnfs::mounted::Auto::new(root.path()).unwrap(),
                "/reads",
            );
        } else {
            read_results::check(
                &vnfs::posix::Posix::new(root.path()).unwrap(),
                &vnfs::posix::Posix::new(root.path()).unwrap(),
                "/reads",
            );
        }
    }
}

#[test]
fn sync_outcomes_on_posix_and_mounted_routing() {
    for auto in [false, true] {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("syncs")).unwrap();
        if auto {
            vfsi_sync::test_support::public_sync_outcomes(
                &vnfs::mounted::Auto::new(root.path()).unwrap(),
                &vnfs::mounted::Auto::new(root.path()).unwrap(),
                "/syncs",
            );
        } else {
            vfsi_sync::test_support::public_sync_outcomes(
                &vnfs::posix::Posix::new(root.path()).unwrap(),
                &vnfs::posix::Posix::new(root.path()).unwrap(),
                "/syncs",
            );
        }
    }
}

#[test]
fn close_outcomes_on_posix_and_mounted_routing() {
    for auto in [false, true] {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("closes")).unwrap();
        if auto {
            vfsi_sync::test_support::public_close_outcomes(
                &vnfs::mounted::Auto::new(root.path()).unwrap(),
                &vnfs::mounted::Auto::new(root.path()).unwrap(),
                "/closes",
            );
        } else {
            vfsi_sync::test_support::public_close_outcomes(
                &vnfs::posix::Posix::new(root.path()).unwrap(),
                &vnfs::posix::Posix::new(root.path()).unwrap(),
                "/closes",
            );
        }
    }
}

#[path = "support/removal.rs"]
mod removal;

#[test]
fn recursive_remove_rejects_empty_paths_without_emptying_the_working_directory() {
    let root = tempfile::tempdir().unwrap();
    removal::check_empty_path(&vnfs::posix::Posix::new(root.path()).unwrap());
    let root = tempfile::tempdir().unwrap();
    removal::check_empty_path(&vnfs::mounted::Auto::new(root.path()).unwrap());
}

#[test]
fn recursive_remove_parity() {
    let root = tempfile::tempdir().unwrap();
    let fs = vnfs::posix::Posix::new(root.path()).unwrap();
    fs.write("/keep", b"x").unwrap();
    assert!(fs.ensure_empty_tree("").is_err());
    assert!(fs.vopen_dirs(&[""]).unwrap().remove(0).is_err());
    assert_eq!(fs.read("/keep").unwrap(), b"x");
    removal::check(&fs, std::path::Path::new("/"));
}

#[test]
fn recursive_remove_special_entries_and_readonly_files() {
    use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt, net::UnixListener};
    let root = tempfile::tempdir().unwrap();
    let fs = vnfs::posix::Posix::new(root.path()).unwrap();
    fs.create_dir("/dir").unwrap();
    let dir = root.path().join("dir");
    let _socket = UnixListener::bind(dir.join("socket")).unwrap();
    let name = dir.join(std::ffi::OsStr::from_bytes(b"readonly-\xff"));
    std::fs::write(&name, b"keep").unwrap();
    std::fs::set_permissions(&name, std::fs::Permissions::from_mode(0o400)).unwrap();
    std::fs::hard_link(&name, root.path().join("saved")).unwrap();
    fs.remove_tree("/dir").unwrap();
    assert!(!dir.exists());
    assert_eq!(fs.read("/saved").unwrap(), b"keep");
}
