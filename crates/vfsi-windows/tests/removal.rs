#![cfg(windows)]
use vfsi_sync::backend::DirectorySymlinkPolicy;
mod support;
use std::{fs, io};
use vfsi_sync::backend::VectorBackend;
use vfsi_windows::{api::RemoveOptions, *};

#[test]
fn retained_removal_uses_original_directory() -> io::Result<()> {
    let tmp = support::TempDir::new()?;
    let path = tmp.0.join("root");
    let renamed = tmp.0.join("moved");
    fs::create_dir_all(path.join("a/b"))?;
    fs::write(path.join("a/b/file"), b"text")?;
    let fs = local();
    let dir = fs.vopen_dirs_each(&[&path])?.pop().unwrap().unwrap();
    fs::rename(&path, &renamed)?;
    fs::create_dir(&path)?;
    fs::write(path.join("protected"), b"safe")?;
    for _ in 0..2 {
        fs::write(renamed.join("item"), b"x")?;
        fs.vempty_open_dirs_each(&[&dir], RemoveOptions::default())?
            .pop()
            .unwrap()
            .unwrap();
        assert_eq!(fs::read_dir(&renamed)?.count(), 0);
        assert_eq!(fs::read(path.join("protected"))?, b"safe");
    }
    Ok(())
}

#[test]
fn remove_tree_and_reject_stale_and_foreign_handles() -> io::Result<()> {
    let tmp = support::TempDir::new()?;
    let path = tmp.0.join("root");
    fs::create_dir_all(path.join("nested"))?;
    fs::write(path.join("nested/file"), b"data")?;
    let mut a = WindowsBackend::process(WindowsIo);
    let mut b = WindowsBackend::process(WindowsIo);
    let dir = a.vopen_dirs_impl(&[&path])?.pop().unwrap().unwrap();
    assert!(b.close_dir_impl(&dir).is_err());
    a.close_dir_impl(&dir)?;
    assert!(a.remove_dir_contents_handle_impl(&dir).is_err());
    vempty_tree(&[&path]).unwrap();
    assert_eq!(fs::read_dir(&path)?.count(), 0);
    fs::create_dir_all(path.join("again/child"))?;
    vremove_tree(&[&path]).unwrap();
    assert!(!path.try_exists()?);
    Ok(())
}

#[test]
fn strict_open_rejects_parent_escape_and_root_removal() -> io::Result<()> {
    let tmp = support::TempDir::new()?;
    let mut backend = WindowsBackend::process(WindowsIo);
    for root in [r"C:\", r"\", ".", "..", "folder/..", ""] {
        assert!(
            backend
                .remove_tree_preflight(std::path::Path::new(root))
                .is_err()
        );
    }
    let nested = tmp.0.join("nested");
    fs::create_dir(&nested)?;
    let parent = nested.join("..");
    assert!(
        backend
            .listdir_page_impl(
                &parent,
                vfsi_sync::AttrMask::MODE,
                None,
                1,
                0,
                DirectorySymlinkPolicy::NoFollow
            )
            .is_err()
    );
    Ok(())
}

#[test]
fn tree_removal_does_not_follow_directory_symlinks() -> io::Result<()> {
    use std::os::windows::fs::FileTypeExt;
    check_tree_removal(|outside, link| {
        std::os::windows::fs::symlink_dir(outside, link)?;
        assert!(fs::symlink_metadata(link)?.file_type().is_symlink_dir());
        Ok(())
    })
}

#[test]
fn tree_removal_does_not_follow_junctions() -> io::Result<()> {
    check_tree_removal(|outside, link| {
        let status = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg(concat!(
                "$item = New-Item -ItemType Junction -Path $env:VFSI_TEST_LINK ",
                "-Target $env:VFSI_TEST_TARGET -ErrorAction Stop; ",
                "if ($item.LinkType -ne 'Junction') { exit 1 }"
            ))
            .env("VFSI_TEST_LINK", link)
            .env("VFSI_TEST_TARGET", outside)
            .status()?;
        assert!(status.success(), "could not create and verify a junction");
        Ok(())
    })
}

fn check_tree_removal(
    create: impl FnOnce(&std::path::Path, &std::path::Path) -> io::Result<()>,
) -> io::Result<()> {
    let tmp = support::TempDir::new()?;
    let root = tmp.0.join("root");
    let outside = tmp.0.join("outside");
    fs::create_dir(&root)?;
    fs::create_dir(&outside)?;
    fs::write(outside.join("sentinel"), b"safe")?;
    let link = root.join("alias");
    create(&outside, &link)?;
    let mut backend = WindowsBackend::process(WindowsIo);
    assert!(
        backend
            .listdir_page_impl(
                &link,
                vfsi_sync::AttrMask::MODE,
                None,
                1,
                0,
                DirectorySymlinkPolicy::NoFollow
            )
            .is_err()
    );
    vremove_tree(&[&root]).unwrap();
    assert!(!root.try_exists()?);
    assert_eq!(fs::read(outside.join("sentinel"))?, b"safe");
    Ok(())
}
