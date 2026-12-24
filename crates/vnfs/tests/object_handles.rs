#![cfg(any(feature = "nfs", all(feature = "posix", target_os = "linux")))]
use vnfs::files::{Capabilities, OpenOptions, OpenedFile, ReadOp, ReadOptions, Target};
use vnfs::{ScalarExt, Vfsi, VfsiExt};

fn check(fs: &impl Vfsi, root: &str) {
    assert!(
        fs.capabilities()
            .unwrap()
            .contains(Capabilities::OBJECT_HANDLES)
    );
    fs.create_dir_all(root).unwrap();
    let name = format!("{root}/a");
    let moved = format!("{root}/b");
    fs.write(&name, b"abcdef").unwrap();
    let link = format!("{root}/link");
    fs.symlink("a", &link).unwrap();
    let linked = fs.vobject_handles(&[&link]).unwrap();
    let file = fs.open(&name).unwrap();
    assert!(fs.vobject_handles(&[""]).is_err());
    let handles = fs
        .vobject_handles(&[
            Target::path(&name),
            Target::opened(&file),
            Target::Path(root.as_ref()),
        ])
        .unwrap();
    file.close().unwrap();
    fs.rename(&name, &moved).unwrap();
    fs.write(&name, b"x").unwrap();
    assert_eq!(fs.attrs(&linked[0]).unwrap().len(), Some(6));
    let copy = fs.vobject_handles(&handles).unwrap();
    drop(handles);
    for options in [
        OpenOptions::new(),
        OpenOptions::new().with_write(true).with_create(true),
        OpenOptions::new().with_write(true).with_create_new(true),
        OpenOptions::new().with_write(true).with_truncate(true),
    ] {
        assert!(
            matches!(fs.vopen_handles_each_with(&copy,options), Err(e) if e.kind()==std::io::ErrorKind::InvalidInput)
        );
    }
    let mut results = fs
        .vopen_handles_each(&[&copy[0], &copy[2], &copy[1]].map(Clone::clone))
        .unwrap();
    let last = results.pop().unwrap().unwrap();
    assert!(results.pop().unwrap().is_err());
    results.pop().unwrap().unwrap().close().unwrap();
    assert!(last.path().as_os_str().is_empty());
    let mixed = [
        Target::path(&name),
        Target::opened(&last),
        Target::handle(&copy[0]),
    ];
    let attrs = fs.vattrs(&mixed).unwrap();
    assert_eq!(
        attrs.iter().map(|a| a.len().unwrap()).collect::<Vec<_>>(),
        [1, 6, 6]
    );
    assert_eq!(fs.vfilesystem_stats(&mixed).unwrap().len(), 3);
    assert!(fs.attrs(&copy[2]).unwrap().is_dir());
    let read = fs
        .vread_ops([ReadOp::range(&last, 0, 6)], ReadOptions::new())
        .unwrap();
    assert_eq!(read[0].data(), Some(b"abcdef".as_slice()));
    last.close().unwrap();
    assert!(
        fs.vopen_handles_with(
            &copy[..1],
            OpenOptions::new().with_write(true).with_truncate(true)
        )
        .is_err()
    );
    let opened = fs
        .vopen_handles_with(&copy[..1], OpenOptions::new().with_write(true))
        .unwrap();
    fs.vclose(opened).unwrap();
    fs.vtruncate(&copy[..1], 3).unwrap();
    assert_eq!(fs.read(&moved).unwrap(), b"abc");
    assert_eq!(fs.read(&name).unwrap(), b"x");
    let slots = fs
        .vobject_handles_each(&[format!("{name}/"), format!("{root}/missing"), moved])
        .unwrap();
    assert!(slots[0].is_err() && slots[1].is_err() && slots[2].is_ok());
    fs.remove_tree(root).unwrap();
}

#[cfg(all(feature = "posix", target_os = "linux"))]
#[test]
fn local_objects() {
    let temp = tempfile::tempdir().unwrap();
    check(
        &vfsi_posix::local(),
        temp.path().join("process").to_str().unwrap(),
    );
    let fs = vnfs::posix::Posix::new(temp.path()).unwrap();
    check(&fs, "/posix");
    fs.write("/file", b"keep").unwrap();
    let handles = fs.vobject_handles(&["/file"]).unwrap();
    let other = vnfs::posix::Posix::new(temp.path()).unwrap();
    let own = other.vobject_handles(&["/file"]).unwrap();
    let results = other
        .vopen_handles_each(&[handles[0].clone(), own[0].clone()])
        .unwrap();
    assert!(results[0].is_err() && results[1].is_ok());
    let slots = other
        .vattrs_each(
            &[Target::handle(&handles[0]), Target::Path("/file".as_ref())],
            vnfs::directory::AttrsOptions::new(),
        )
        .unwrap();
    assert_eq!(
        slots[0].as_ref().unwrap_err().state(),
        vnfs::error::FailureState::NotAttempted
    );
    assert!(slots[1].is_ok());
    assert!(other.vattrs(&handles).is_err());
    assert!(other.vopen_handles(&handles).is_err());
    assert!(other.vtruncate(&handles, 1).is_err());
    assert_eq!(fs.read("/file").unwrap(), b"keep");
    #[cfg(feature = "auto")]
    check(&vnfs::mounted::Auto::new(temp.path()).unwrap(), "/auto");
    #[cfg(feature = "uring")]
    check(&vnfs::uring::Uring::new(temp.path()).unwrap(), "/uring");
}

#[cfg(feature = "nfs")]
#[test]
fn nfs_objects() {
    use vnfs::nfs::{Nfs, NfsVersion};
    let Ok(host) = std::env::var("VFSI_NFS_SERVER") else {
        assert_ne!(std::env::var("VFSI_NFS_REQUIRED").as_deref(), Ok("1"));
        return;
    };
    let export = std::env::var("VFSI_NFS_EXPORT").unwrap_or_else(|_| "/".into());
    let selected = std::env::var("VFSI_NFS_MINOR");
    assert!(
        matches!(
            selected.as_deref(),
            Ok("1" | "2") | Err(std::env::VarError::NotPresent)
        ),
        "invalid VFSI_NFS_MINOR: {selected:?}"
    );
    for (minor, version) in [("1", NfsVersion::V4_1), ("2", NfsVersion::V4_2)] {
        if selected.as_deref().is_ok_and(|m| m != minor) {
            continue;
        }
        let client = Nfs::builder(&host)
            .root(&export)
            .version(version)
            .connect()
            .unwrap();
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        check(&client, &format!("/object-{}-{nonce}", std::process::id()));
    }
}
