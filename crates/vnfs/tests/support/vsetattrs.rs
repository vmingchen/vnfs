#![cfg_attr(
    test,
    allow(clippy::undocumented_unsafe_blocks, unsafe_op_in_unsafe_fn)
)]
use vfsi_sync::test_support::test_native_code;
use vnfs::directory::{Attributes, AttrsOptions, Permissions};
use vnfs::files::{Vfsi, VfsiExt};

pub fn check_many(fs: &impl Vfsi, directory: &str) {
    fs.vsetattrs(&[] as &[vfsi_core::SetAttrsOp<&str>]).unwrap();
    let paths: Vec<_> = (0..96).map(|i| format!("{directory}/file-{i}")).collect();
    let writes: Vec<_> = paths
        .iter()
        .map(|path| (path, b"abcdefgh".as_slice()))
        .collect();
    fs.write_files(&writes).unwrap();
    // Invalid inputs and filesystem failures do not suppress later siblings.
    let outcomes = fs
        .vsetattrs(&[
            vnfs::directory::SetAttrsOp::new(&paths[0]).len(2),
            vnfs::directory::SetAttrsOp::new(&paths[1]).uid(u32::MAX),
            vnfs::directory::SetAttrsOp::new(&format!("{directory}/absent")).len(1),
            vnfs::directory::SetAttrsOp::new(&paths[2]).len(3),
        ])
        .unwrap();
    assert_eq!(outcomes.len(), 4);
    assert!(outcomes[0].is_ok() && outcomes[3].is_ok());
    assert_eq!(
        outcomes[1].as_ref().unwrap_err().state(),
        vnfs::error::FailureState::NotAttempted
    );
    assert_eq!(
        outcomes[1].as_ref().unwrap_err().cause().kind(),
        std::io::ErrorKind::InvalidInput
    );
    assert_eq!(
        outcomes[2].as_ref().unwrap_err().cause().kind(),
        std::io::ErrorKind::NotFound
    );
    for outcome in [&outcomes[1], &outcomes[2]] {
        assert!(outcome.as_ref().unwrap_err().progress().is_none());
    }
    assert_eq!(fs.attrs(&paths[0]).unwrap().len(), Some(2));
    assert_eq!(fs.attrs(&paths[2]).unwrap().len(), Some(3));
    let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let updates: Vec<_> = paths
        .iter()
        .enumerate()
        .map(|(i, path)| {
            vnfs::directory::SetAttrsOp::new(path)
                .permissions(Permissions::from_mode(0o600 | ((i % 8) as u32)))
                .len(if i % 2 == 0 { 3 } else { 100 + i as u64 })
                .modified(modified)
        })
        .collect();
    fs.set_attrs_batch(&updates).unwrap();
    let options =
        AttrsOptions::new().with_fields(Attributes::MODE | Attributes::SIZE | Attributes::MTIME);
    let metadata = fs.attrs_targets_with_options(&paths, options).unwrap();
    assert_eq!(metadata.len(), paths.len());
    for (i, item) in metadata.iter().enumerate() {
        assert_eq!(
            item.permissions().unwrap().mode() & 0o7777,
            0o600 | ((i % 8) as u32)
        );
        assert_eq!(
            item.len(),
            Some(if i % 2 == 0 { 3 } else { 100 + i as u64 })
        );
        assert_eq!(item.modified(), Some(modified));
    }
    // Size-only mutations preserve permissions and retain zero as a valid size.
    let sizes: Vec<_> = paths
        .iter()
        .enumerate()
        .map(|(i, path)| {
            vnfs::directory::SetAttrsOp::new(path)
                .len(i as u64)
                .with_follow_final_symlink(false)
        })
        .collect();
    fs.set_attrs_batch(&sizes).unwrap();
    let metadata = fs.attrs_targets_with_options(&paths, options).unwrap();
    for (i, item) in metadata.iter().enumerate() {
        assert_eq!(item.len(), Some(i as u64));
        assert_eq!(
            item.permissions().unwrap().mode() & 0o7777,
            0o600 | ((i % 8) as u32)
        );
    }
    let missing = format!("{directory}/missing");
    let mode = Permissions::from_mode(0o640);
    let error = fs
        .chmod_targets(&[&paths[0], &missing, &paths[1]], mode)
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
    for item in fs.attrs_targets_with_options(&paths[..2], options).unwrap() {
        assert_eq!(item.permissions().unwrap().mode() & 0o777, 0o640);
    }
    let error = fs
        .set_attrs_batch(&[
            vnfs::directory::SetAttrsOp::new(&paths[0]).len(7),
            vnfs::directory::SetAttrsOp::new(&missing).len(7),
            vnfs::directory::SetAttrsOp::new(&paths[1]).len(7),
        ])
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(test_native_code(error.cause()), libc::ENOENT as u32);
    check_touch(fs, directory);
    check_mixed_policies(fs, directory);
}

fn check_touch(fs: &impl Vfsi, directory: &str) {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use vnfs::directory::SetAttrsOp;

    let first = format!("{directory}/touch-first");
    let second = format!("{directory}/touch-second");
    let link = format!("{directory}/touch-link");
    let missing = format!("{directory}/touch-missing");
    fs.write_files(&[(&first, b"one"), (&second, b"two")])
        .unwrap();
    fs.symlink("touch-first", &link).unwrap();
    let old = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    fs.set_attrs_batch(&[
        SetAttrsOp::new(&first).accessed(old).modified(old),
        SetAttrsOp::new(&second).accessed(old).modified(old),
    ])
    .unwrap();
    let times = AttrsOptions::new().with_fields(Attributes::ATIME | Attributes::MTIME);
    let start = SystemTime::now() - Duration::from_secs(1);
    fs.touch(&link).unwrap();
    let attrs = fs.attrs_with_options(&first, times).unwrap();
    assert!((start..=SystemTime::now()).contains(&attrs.modified().unwrap()));
    assert_eq!(attrs.accessed(), Some(old));
    fs.touch_targets(&[] as &[&str]).unwrap();
    fs.touch_targets(&[&first, &second]).unwrap();
    let attrs = fs
        .attrs_targets_with_options(&[&first, &second], times)
        .unwrap();
    assert_eq!(attrs[0].modified(), attrs[1].modified());
    assert!((start..=SystemTime::now()).contains(&attrs[1].modified().unwrap()));
    assert!(attrs.iter().all(|item| item.accessed() == Some(old)));
    assert_eq!(fs.read(&first).unwrap(), b"one");
    assert_eq!(fs.read(&second).unwrap(), b"two");

    let error = fs.touch_targets(&[&first, &missing, &second]).unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(error.cause().kind(), std::io::ErrorKind::NotFound);
    assert_eq!(
        fs.touch(&missing).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(
        fs.attrs(&missing).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
}

fn check_mixed_policies(fs: &impl Vfsi, directory: &str) {
    use vnfs::directory::SetAttrsOp;
    let first = format!("{directory}/mixed-first");
    let last = format!("{directory}/mixed-last");
    let link = format!("{directory}/mixed-link");
    fs.write_files(&[(&first, b"abcdefghij"), (&last, b"abcdefghij")])
        .unwrap();
    fs.symlink("mixed-first", &link).unwrap();
    // A failing no-follow input does not suppress a following policy run.
    let error = fs
        .set_attrs_batch(&[
            SetAttrsOp::new(&first).len(2),
            SetAttrsOp::new(&link)
                .len(4)
                .with_follow_final_symlink(false),
            SetAttrsOp::new(&last).len(1),
        ])
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(fs.attrs(&first).unwrap().len().unwrap(), 2);
    assert_eq!(fs.attrs(&last).unwrap().len().unwrap(), 1);
    // Do not regroup nonadjacent equal policies: these updates alias one object.
    fs.set_attrs_batch(&[
        SetAttrsOp::new(&link).len(5),
        SetAttrsOp::new(&first)
            .len(6)
            .with_follow_final_symlink(false),
        SetAttrsOp::new(&link).len(7),
    ])
    .unwrap();
    assert_eq!(fs.attrs(&first).unwrap().len().unwrap(), 7);
    assert!(fs.symlink_attrs(&link).unwrap().is_symlink());
    // Invalid input is isolated across policy boundaries.
    let error = fs
        .set_attrs_batch(&[
            SetAttrsOp::new(&first)
                .len(1)
                .with_follow_final_symlink(false),
            SetAttrsOp::new(&last).uid(u32::MAX),
        ])
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(error.cause().kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(fs.attrs(&first).unwrap().len().unwrap(), 1);
}

/// Open objects remain targets even when their original names are reused.
pub fn check_handles(fs: &impl Vfsi, directory: &str) {
    use vnfs::files::{FileHandle, OpenFlags, OpenOp, Target};
    let paths: Vec<_> = (0..64).map(|i| format!("{directory}/handle-{i}")).collect();
    fs.write_files(
        &paths
            .iter()
            .map(|path| (path, b"original".as_slice()))
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let requests: Vec<_> = paths
        .iter()
        .map(|path| OpenOp::new(path, OpenFlags::READ | OpenFlags::WRITE))
        .collect();
    let mut files = fs.open_batch(&requests).unwrap();
    let renamed: Vec<_> = paths.iter().map(|path| format!("{path}-moved")).collect();
    fs.rename_paths(&paths.iter().zip(&renamed).collect::<Vec<_>>())
        .unwrap();
    fs.write_files(
        &paths
            .iter()
            .map(|path| (path, b"replacement".as_slice()))
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let updates: Vec<_> = files
        .iter()
        .enumerate()
        .map(|(i, file)| {
            vnfs::directory::SetAttrsOp::new(Target::File(file))
                .len(i as u64)
                .permissions(Permissions::from_mode(0o640))
                .with_follow_final_symlink(false)
        })
        .collect();
    // Touch the renamed open file and its replacement in one vector.
    let handle = Target::file(&files[0]);
    let replacement = Target::path(&paths[0]);
    fs.touch(Target::file(&files[0])).unwrap();
    fs.touch_targets(&[handle, replacement]).unwrap();
    let times = fs
        .attrs_targets_with_options(
            &[&renamed[0], &paths[0]],
            AttrsOptions::new().with_fields(Attributes::MTIME),
        )
        .unwrap();
    assert!(times[0].modified().is_some());
    assert_eq!(times[0].modified(), times[1].modified());
    // no-follow must still address the opened objects.
    fs.set_attrs_batch(&updates).unwrap();
    for (i, file) in files.iter().enumerate() {
        let attrs = fs.attrs(Target::file(file)).unwrap();
        assert_eq!(attrs.len(), Some(i as u64));
        assert_eq!(attrs.permissions().unwrap().mode() & 0o7777, 0o640);
        assert_eq!(fs.attrs(&paths[i]).unwrap().len().unwrap(), 11);
    }
    fs.set_attrs_batch(&[
        vnfs::directory::SetAttrsOp::new(Target::File(&files[0])).len(13),
        vnfs::directory::SetAttrsOp::new(Target::Path(std::path::Path::new(&paths[0]))).len(17),
    ])
    .unwrap();
    assert_eq!(
        fs.attrs(Target::file(&files[0])).unwrap().len().unwrap(),
        13
    );
    assert_eq!(fs.attrs(&paths[0]).unwrap().len().unwrap(), 17);
    fs.set_attrs_batch(&[vnfs::directory::SetAttrsOp::new(Target::File(&files[0])).len(19)])
        .unwrap();
    fs.chmod(Target::File(&files[0]), Permissions::from_mode(0o600))
        .unwrap();
    assert_eq!(
        fs.attrs(Target::file(&files[0])).unwrap().len().unwrap(),
        19
    );
    assert_eq!(
        fs.attrs(Target::file(&files[0]))
            .unwrap()
            .permissions()
            .unwrap()
            .mode()
            & 0o7777,
        0o600
    );
    let mixed = [Target::file(&files[0]), Target::path(&paths[0])];
    fs.truncate_targets(&mixed, 0).unwrap();
    fs.chmod_targets(&mixed, Permissions::from_mode(0o644))
        .unwrap();
    for item in fs.attrs_targets(&[&renamed[0], &paths[0]]).unwrap() {
        assert_eq!(item.len(), Some(0));
        assert_eq!(item.permissions().unwrap().mode() & 0o777, 0o644);
    }
    files[1].try_close().unwrap();
    let error = fs
        .truncate_targets(&[Target::file(&files[0]), Target::file(&files[1])], 5)
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(test_native_code(error.cause()), libc::EBADF as u32);
    assert_eq!(fs.attrs(Target::file(&files[0])).unwrap().len().unwrap(), 5);
    for file in &mut files {
        if !file.is_closed() {
            file.try_close().unwrap();
        }
    }
}

pub fn check_foreign<F: Vfsi>(fs: &F, other: &F, path: &str) {
    use vnfs::files::{FileHandle, OpenFlags, OpenOp, Target};
    fs.write_files(&[(path, b"original".as_slice())]).unwrap();
    let mut own = fs
        .open_batch(&[OpenOp::new(path, OpenFlags::READ | OpenFlags::WRITE)])
        .unwrap()
        .remove(0);
    let mut foreign = other
        .open_batch(&[OpenOp::new(path, OpenFlags::READ | OpenFlags::WRITE)])
        .unwrap()
        .remove(0);
    let error = fs
        .set_attrs_batch(&[
            vnfs::directory::SetAttrsOp::new(Target::File(&own)).len(3),
            vnfs::directory::SetAttrsOp::new(Target::File(&foreign)).len(3),
        ])
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(error.cause().kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(fs.attrs(Target::file(&own)).unwrap().len().unwrap(), 3);
    own.try_close().unwrap();
    foreign.try_close().unwrap();
}

pub fn check_ownership(fs: &impl Vfsi, directory: &str) {
    use vnfs::files::{OpenFlags, OpenOp, Target};
    let paths: Vec<_> = (0..64).map(|i| format!("{directory}/owner-{i}")).collect();
    fs.write_files(
        &paths
            .iter()
            .map(|p| (p, b"ownership".as_slice()))
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let options =
        AttrsOptions::new().with_fields(Attributes::stat() | Attributes::UID | Attributes::GID);
    let attrs = |path: &str, follow: bool| {
        fs.attrs_with_options(path, options.with_follow_final_symlink(follow))
            .unwrap()
    };
    let original = attrs(&paths[0], true);
    let (uid, gid) = (original.uid().unwrap(), original.gid().unwrap());
    let privileged = unsafe { libc::geteuid() } == 0;
    let new_uid = if privileged { 10001 } else { uid };
    let new_gid = if privileged { 10002 } else { gid };
    fs.chown_targets(&paths, Some(new_uid), None).unwrap();
    for attrs in fs.attrs_targets_with_options(&paths, options).unwrap() {
        assert_eq!(attrs.uid(), Some(new_uid));
        assert_eq!(attrs.gid(), Some(gid));
        assert_eq!(attrs.len(), Some(9));
    }
    fs.chown_targets(&paths, None, Some(new_gid)).unwrap();
    for attrs in fs.attrs_targets_with_options(&paths, options).unwrap() {
        assert_eq!(attrs.uid(), Some(new_uid));
        assert_eq!(attrs.gid(), Some(new_gid));
    }
    let mut files = fs
        .open_batch(
            &paths
                .iter()
                .map(|p| OpenOp::new(p, OpenFlags::READ | OpenFlags::WRITE))
                .collect::<Vec<_>>(),
        )
        .unwrap();
    let moved = format!("{directory}/owner-moved");
    fs.rename_paths(&[(&paths[0], &moved)]).unwrap();
    fs.write_files(&[(&paths[0], b"replacement".as_slice())])
        .unwrap();
    let updates: Vec<_> = files
        .iter()
        .map(|file| {
            vnfs::directory::SetAttrsOp::new(Target::File(file))
                .uid(uid)
                .gid(gid)
                .permissions(Permissions::from_mode(0o640))
                .with_follow_final_symlink(false)
        })
        .collect();
    fs.set_attrs_batch(&updates).unwrap();
    let targets: Vec<_> = files.iter().map(Target::file).collect();
    for attrs in fs.attrs_targets_with_options(&targets, options).unwrap() {
        assert_eq!(attrs.uid(), Some(uid));
        assert_eq!(attrs.gid(), Some(gid));
        assert_eq!(attrs.permissions().unwrap().mode() & 0o7777, 0o640);
    }
    fs.chown(Target::File(&files[0]), Some(new_uid), None)
        .unwrap();
    assert_eq!(
        fs.attrs_with_options(Target::file(&files[0]), options)
            .unwrap()
            .uid(),
        Some(new_uid)
    );
    assert_eq!(
        fs.attrs_with_options(Target::file(&files[0]), options)
            .unwrap()
            .gid(),
        Some(gid)
    );
    fs.chown(&paths[0], None, Some(new_gid)).unwrap();
    assert_eq!(attrs(&paths[0], true).uid(), Some(uid));
    assert_eq!(attrs(&paths[0], true).gid(), Some(new_gid));
    let link = format!("{directory}/owner-link");
    fs.symlink("owner-1", &link).unwrap();
    fs.set_attrs_batch(&[vnfs::directory::SetAttrsOp::new(&link)
        .uid(new_uid)
        .gid(new_gid)
        .with_follow_final_symlink(false)])
        .unwrap();
    assert_eq!(attrs(&link, false).uid(), Some(new_uid));
    assert_eq!(attrs(&paths[1], true).uid(), Some(uid));
    let mixed = [Target::file(&files[0]), Target::path(&paths[0])];
    fs.chown_targets(&mixed, Some(uid), Some(gid)).unwrap();
    for item in fs.attrs_targets_with_options(&mixed, options).unwrap() {
        assert_eq!((item.uid(), item.gid()), (Some(uid), Some(gid)));
    }
    // Following chown must change the target without changing link ownership.
    fs.chown(&link, Some(uid), Some(gid)).unwrap();
    assert_eq!(attrs(&link, false).uid(), Some(new_uid));
    let error = fs
        .set_attrs_batch(&[
            vnfs::directory::SetAttrsOp::new(Target::File(&files[0])).len(2),
            vnfs::directory::SetAttrsOp::new(Target::Path(std::path::Path::new(&paths[0])))
                .uid(u32::MAX),
        ])
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(error.cause().kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(fs.attrs(Target::file(&files[0])).unwrap().len().unwrap(), 2);
    let missing = format!("{directory}/owner-missing");
    let error = fs
        .set_attrs_batch(&[
            vnfs::directory::SetAttrsOp::new(&paths[0]).uid(uid),
            vnfs::directory::SetAttrsOp::new(&missing).gid(gid),
        ])
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(test_native_code(error.cause()), libc::ENOENT as u32);
    if !privileged {
        let error = fs.chown(&paths[0], Some(0), None).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    }
    fs.close_files_mut(&mut files).unwrap();
}
