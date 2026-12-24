#![cfg(windows)]
mod support;
use std::{
    fs, io,
    time::{Duration, UNIX_EPOCH},
};
use support::TempDir;
use vfsi_sync::{FileOperand, Target, backend::HandleBackend};
use vfsi_windows::{
    api::{RenameMode, SetAttrsOp},
    *,
};

#[test]
fn links_and_exclusive_rename() -> io::Result<()> {
    let root = TempDir::new()?;
    let a = root.0.join("文");
    let b = root.0.join("alias");
    let c = root.0.join("other");
    fs::write(&a, "ab")?;
    fs::write(&c, "c")?;
    vhard_link(&[(&a, &b)]).unwrap();
    let attrs = vattrs(&[&a, &b, &c]).unwrap();
    assert_eq!(attrs[0].nlink(), Some(2));
    assert!(attrs[0].fs_obj_id().is_some());
    assert_eq!(attrs[0].fs_obj_id(), attrs[1].fs_obj_id());
    assert_ne!(attrs[0].fs_obj_id(), attrs[2].fs_obj_id());
    let err = vrename_with(&[(&a, &c)], RenameMode::NoReplace).unwrap_err();
    assert_eq!(err.cause().kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&c)?, b"c");
    let d = root.0.join("renamed");
    vrename_with(&[(&a, &d)], RenameMode::NoReplace).unwrap();
    assert_eq!(fs::read(&d)?, b"ab");
    Ok(())
}

#[test]
fn metadata_updates_follow_handles_after_rename() -> io::Result<()> {
    let root = TempDir::new()?;
    let a = root.0.join("source");
    let b = root.0.join("moved");
    fs::write(&a, "first")?;
    let mut backend = WindowsBackend::process(WindowsIo);
    let f = backend.open_raw_impl(&a, libc::O_RDWR, 0)?;
    let before = backend.open_object_ref(&f)?.unwrap();
    assert!(matches!(before, vfsi_sync::backend::OpenObjectRef::Id(_)));
    fs::rename(&a, &b)?;
    fs::write(&a, "second")?;
    let timestamp = UNIX_EPOCH + Duration::new(1700000000, 300);
    backend.set_attributes_impl(
        &SetAttrsOp::new(Target::<FileOperand>::Opened(&f))
            .len(2)
            .modified(timestamp),
    )?;
    backend.close_impl(&f)?;
    assert_eq!(fs::read(&b)?, b"fi");
    assert_eq!(fs::metadata(&b)?.modified()?, timestamp);
    assert_eq!(fs::read(&a)?, b"second");
    vtruncate(&[&a], 3).unwrap();
    assert_eq!(fs::read(&a)?, b"sec");
    let ops = [
        SetAttrsOp::new(&a).len(0).uid(42),
        SetAttrsOp::new(&b).len(1),
    ];
    let outcomes = vset_attrs_ops_each(&ops)?;
    assert_eq!(
        outcomes[0].as_ref().unwrap_err().cause().kind(),
        io::ErrorKind::Unsupported
    );
    assert!(outcomes[1].is_ok());
    assert_eq!(fs::read(&a)?, b"sec");
    assert_eq!(fs::read(&b)?, b"f");
    Ok(())
}

#[test]
fn real_file_symlink_preserves_relative_target() -> io::Result<()> {
    use std::os::windows::fs::FileTypeExt;
    let temp = TempDir::new()?;
    let link = temp.0.join("link");
    fs::write(temp.0.join("target"), "data")?;
    vsymlink(&[("target", &link)])
        .expect("file symlink requires Developer Mode or symlink privilege");
    assert!(fs::symlink_metadata(&link)?.file_type().is_symlink_file());
    assert!(vattrs_nofollow(&[&link]).unwrap()[0].is_symlink());
    assert!(vattrs(&[&link]).unwrap()[0].is_file());
    assert_eq!(
        vread_link(&[&link]).unwrap(),
        [std::path::PathBuf::from("target")]
    );
    assert_eq!(vread(&[&link]).unwrap()[0], b"data");
    Ok(())
}

#[test]
fn real_directory_symlink_preserves_relative_target() -> io::Result<()> {
    use std::os::windows::fs::FileTypeExt;
    let temp = TempDir::new()?;
    let link = temp.0.join("link");
    fs::create_dir(temp.0.join("target"))?;
    fs::write(temp.0.join("target/child"), "data")?;
    vsymlink(&[("target", &link)])
        .expect("directory symlink requires Developer Mode or symlink privilege");
    assert!(fs::symlink_metadata(&link)?.file_type().is_symlink_dir());
    assert!(vattrs_nofollow(&[&link]).unwrap()[0].is_symlink());
    assert!(vattrs(&[&link]).unwrap()[0].is_dir());
    assert_eq!(
        vread_link(&[&link]).unwrap(),
        [std::path::PathBuf::from("target")]
    );
    assert_eq!(vread(&[link.join("child")]).unwrap()[0], b"data");
    Ok(())
}

#[test]
fn filesystem_capacity_by_file_and_directory() -> io::Result<()> {
    let tmp = TempDir::new()?;
    let file = tmp.0.join("file");
    fs::write(&file, b"data")?;
    let data = vfilesystem_stats(&[&file, &tmp.0]).unwrap();
    assert_eq!(data[0].total_bytes(), data[1].total_bytes());
    let stats = &data[0];
    let unit = stats.fragment_size().unwrap();
    assert!(unit > 0);
    assert_eq!(stats.total_bytes().unwrap() % unit, 0);
    assert!(stats.available_bytes().unwrap() <= stats.free_bytes().unwrap());
    assert!(stats.free_bytes().unwrap() <= stats.total_bytes().unwrap());
    Ok(())
}

#[test]
fn trailing_separator_prevents_truncate() -> io::Result<()> {
    let dir = TempDir::new()?;
    let path = dir.0.join("file");
    let mut b = backend(&dir.0)?;
    for name in ["file/", r"file\"] {
        fs::write(&path, b"keep")?;
        let result = b
            .set_attributes_impl(&SetAttrsOp::new(Target::Path(std::path::Path::new(name))).len(0));
        assert_eq!(fs::read(&path)?, b"keep");
        assert!(result.is_err());
    }
    Ok(())
}

#[test]
fn rooted_names_keep_directory_intent() -> io::Result<()> {
    use std::path::Path;
    use vfsi_sync::backend::VectorBackend;
    let tmp = TempDir::new()?;
    let mut b = backend(&tmp.0)?;
    fs::write(tmp.0.join("from"), b"source")?;
    fs::write(tmp.0.join("to"), b"dest")?;
    for (src, dst) in [("from/", "to"), ("from", r"to\")] {
        let result =
            b.vrename_impl(&[(FileOperand::from_path(src), FileOperand::from_path(dst))])?;
        assert!(result[0].is_err());
        assert_eq!(fs::read(tmp.0.join("from"))?, b"source");
        assert_eq!(fs::read(tmp.0.join("to"))?, b"dest");
    }
    let src = [Path::new("from")];
    let dst = [Path::new("alias/")];
    assert!(b.vhardlink_impl(&src, &dst)?[0].is_err());
    assert!(b.vsymlink_impl(&src, &dst)?[0].is_err());
    assert!(!tmp.0.join("alias").exists());
    Ok(())
}
