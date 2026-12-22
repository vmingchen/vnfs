#![cfg(windows)]
mod support;
use std::{fs, io};
use vfsi_windows::{
    VfsiExt,
    api::{OpenFlags, OpenOp, ReadOp, SyncMode, WriteOp},
    rooted_client,
};
#[test]
fn rooted_backend_roundtrips_vectors_buffers_and_sync() {
    let root = support::TempDir::new().unwrap();
    let fs = rooted_client(root.0.as_path()).unwrap();
    let files = fs
        .vopen_ops(&[
            OpenOp::new("/a", OpenFlags::READ | OpenFlags::WRITE | OpenFlags::CREATE),
            OpenOp::new("/b", OpenFlags::READ | OpenFlags::WRITE | OpenFlags::CREATE),
        ])
        .unwrap();
    let written = fs
        .vwrite_ops(
            [
                WriteOp::at(&files[0], 0, b"alpha"),
                WriteOp::at(&files[1], 0, b"beta"),
            ],
            Default::default(),
        )
        .unwrap();
    assert_eq!(
        written.iter().map(|r| r.bytes_written).collect::<Vec<_>>(),
        [5, 4]
    );
    assert!(written.iter().all(|r| !r.stable));
    let mut a = [0; 5];
    let results = fs
        .vread_ops(
            [
                ReadOp::into(&files[0], 0, &mut a),
                ReadOp::range(&files[1], 0, 10),
            ],
            Default::default(),
        )
        .unwrap();
    assert_eq!(&a, b"alpha");
    assert!(results[0].data().is_none());
    assert_eq!(results[1].data(), Some(b"beta".as_slice()));
    assert!(
        !results[1].eof(),
        "positive short progress is not proof of EOF"
    );
    let eof = fs
        .vread_ops([ReadOp::range(&files[1], 4, 1)], Default::default())
        .unwrap();
    assert_eq!(eof[0].bytes_read(), 0);
    assert!(eof[0].eof());
    fs.vfsync(&files.iter().collect::<Vec<_>>(), SyncMode::Data)
        .unwrap();
    fs.vfsync(&files.iter().collect::<Vec<_>>(), SyncMode::All)
        .unwrap();
    fs.vclose(files).unwrap();
    assert_eq!(std::fs::read(root.0.as_path().join("a")).unwrap(), b"alpha");
    std::fs::hard_link(root.0.as_path().join("a"), root.0.as_path().join("alias")).unwrap();
    let files = fs
        .vopen_ops(&[
            OpenOp::new("/a", OpenFlags::WRITE),
            OpenOp::new("/alias", OpenFlags::WRITE),
        ])
        .unwrap();
    let results = fs
        .vwrite_ops(
            [
                WriteOp::at(&files[0], 0, b"1234"),
                WriteOp::at(&files[1], 2, b"XY"),
            ],
            Default::default(),
        )
        .unwrap();
    assert_eq!(
        results.iter().map(|r| r.bytes_written).collect::<Vec<_>>(),
        [4, 2]
    );
    assert_eq!(std::fs::read(root.0.as_path().join("a")).unwrap(), b"12XYa");
    fs.vclose(files).unwrap();
}

#[test]
fn root_is_retained_and_rejects_junctions() -> io::Result<()> {
    let tmp = support::TempDir::new()?;
    let original = tmp.0.join("root");
    let moved = tmp.0.join("moved");
    fs::create_dir(&original)?;
    let client = rooted_client(&original)?;
    fs::rename(&original, &moved)?;
    fs::create_dir(&original)?;
    client.vmkdir(&["/inner"]).unwrap();
    client
        .vwrite(&[("/inner/a", "a"), ("../../b", "b")])
        .unwrap();
    assert_eq!(fs::read(moved.join("b"))?, b"b");
    assert_eq!(client.vread(&["inner/a"]).unwrap(), [b"a"]);
    assert_eq!(client.vlist(&["/"]).unwrap()[0].entries.len(), 2);
    assert!(client.vread(&[original.join("file")]).is_err());
    let link = moved.join("junction");
    let status=std::process::Command::new("powershell.exe")
        .args(["-NoProfile","-NonInteractive","-Command","New-Item -ItemType Junction -Path $env:VFSI_TEST_LINK -Target $env:VFSI_TEST_TARGET -ErrorAction Stop | Out-Null"])
        .env("VFSI_TEST_LINK",&link).env("VFSI_TEST_TARGET",&original).status()?;
    assert!(status.success());
    fs::write(original.join("sentinel"), b"safe")?;
    assert!(
        client
            .vwrite(&[("junction/sentinel", "overwrite")])
            .is_err()
    );
    assert!(client.vread(&["junction/sentinel"]).is_err());
    assert_eq!(fs::read(original.join("sentinel"))?, b"safe");
    client.vcopy(&[("inner/a", "inner/copy")]).unwrap();
    client.vhard_link(&[("inner/copy", "inner/link")]).unwrap();
    client.vrename(&[("inner/link", "inner/renamed")]).unwrap();
    assert_eq!(fs::read(moved.join("inner/renamed"))?, b"a");
    assert!(client.vcopy(&[("inner/a", "junction/sentinel")]).is_err());
    assert_eq!(fs::read(original.join("sentinel"))?, b"safe");
    client.vremove_tree(&["inner"]).unwrap();
    assert!(!moved.join("inner").exists());
    Ok(())
}

#[test]
fn client_cwd_and_typed_removal() -> io::Result<()> {
    use std::path::Path;
    use vfsi_sync::{FileOperand, backend::HandleBackend};
    let temp = support::TempDir::new()?;
    let process = std::env::current_dir()?;
    fs::create_dir(temp.0.join("sub"))?;
    fs::write(temp.0.join("sub/source"), b"hello")?;
    let mut backend = vfsi_windows::WindowsBackend::process(vfsi_windows::WindowsIo);
    backend.chdir(&temp.0)?;
    backend.chdir(Path::new("sub"))?;
    let cwd = backend.getcwd();
    assert!(backend.chdir(Path::new("source")).is_err());
    assert_eq!(backend.getcwd(), cwd);
    assert_eq!(std::env::current_dir()?, process);
    let _case = backend.directory_ignores_case(Path::new("."))?;
    let pair =
        vfsi_sync::ExtentPair::from_os_paths(Path::new("source"), 0, Path::new("dest"), 0, None);
    assert_eq!(
        *backend.copy_data_with_counts(&[pair])?[0].as_ref().unwrap(),
        5
    );
    let dest = FileOperand::from_path_buf("dest".into());
    assert!(backend.remove_entries(std::slice::from_ref(&dest), Some(true))?[0].is_err());
    assert_eq!(fs::read(cwd.join("dest"))?, b"hello");
    assert!(backend.remove_entries(&[dest], Some(false))?[0].is_ok());
    assert!(!cwd.join("dest").exists());
    Ok(())
}
#[test]
fn rooted_relative_link() -> io::Result<()> {
    use std::path::Path;
    use vfsi_sync::backend::VectorBackend;
    let temp = support::TempDir::new()?;
    fs::write(temp.0.join("target"), b"abc")?;
    let mut b = vfsi_windows::backend(&temp.0)?;
    b.symlink_raw_impl(Path::new("target"), Path::new("link"))?;
    assert_eq!(b.readlink_raw_impl(Path::new("link"))?, b"target");
    assert_eq!(fs::read(temp.0.join("link"))?, b"abc");
    Ok(())
}

#[test]
fn rooted_symlink_resolution_is_bounded() -> io::Result<()> {
    use std::os::windows::fs::{symlink_dir, symlink_file};
    let tmp = support::TempDir::new()?;
    let root = tmp.0.join("root");
    fs::create_dir_all(root.join("dir"))?;
    fs::write(tmp.0.join("outside"), b"keep")?;
    fs::write(root.join("dir/file"), b"abc")?;
    symlink_dir("dir", root.join("folder"))?;
    symlink_file("folder/file", root.join("link"))?;
    symlink_file("../outside", root.join("escape"))?;
    symlink_file("cycle", root.join("cycle"))?;
    let client = rooted_client(&root)?;
    assert_eq!(client.vread(&["link"]).unwrap()[0], b"abc");
    assert!(client.vread(&["cycle"]).is_err());
    assert!(client.vread(&["escape"]).is_err());
    assert!(client.vread(&["folder/file"]).is_ok());
    client.vwrite(&[("link", "changed")]).unwrap();
    assert_eq!(fs::read(root.join("dir/file"))?, b"changed");
    assert_eq!(fs::read(tmp.0.join("outside"))?, b"keep");
    Ok(())
}

#[test]
fn rooted_parent_traverses_links_and_requires_existing_directories() -> io::Result<()> {
    let tmp = support::TempDir::new()?;
    let p = &tmp.0;
    fs::create_dir_all(p.join("a/sub"))?;
    fs::write(p.join("x"), b"root")?;
    fs::write(p.join("a/x"), b"target")?;
    std::os::windows::fs::symlink_dir("a/sub", p.join("link"))?;
    let c = rooted_client(p)?;
    assert_eq!(c.vread(&["link/../x"]).unwrap()[0], b"target");
    for path in ["missing/../x", "x/../x"] {
        assert!(c.vread(&[path]).is_err());
        assert!(c.vwrite(&[(path, "bad")]).is_err());
    }
    c.vwrite(&[("link/../x", "good")]).unwrap();
    assert_eq!(fs::read(p.join("x"))?, b"root");
    assert!(fs::read(p.join("a/x"))?.starts_with(b"good"));
    Ok(())
}
