use vfsi_nfs::client::{DirCookie, NfsClient, OpenCreate, ReadOp};
use vfsi_nfs::compound::thread_compound_stats;

#[test]
#[ignore = "requires a running vnfs-test-server with the read-only runner's export"]
fn exercise_export() {
    let endpoint = std::env::var("VFSI_TEST_SERVER_ENDPOINT").unwrap();
    let minor = std::env::var("VFSI_TEST_SERVER_MINOR")
        .unwrap()
        .parse()
        .unwrap();
    let expected = std::fs::read(std::env::var_os("VFSI_TEST_SERVER_FILE").unwrap()).unwrap();
    let mut client = NfsClient::connect_minor(&endpoint, minor).expect("mount the test export");
    let root = client.root().clone();
    let (listing, _) = client
        .readdir(&root, DirCookie::default(), &[nfsv41_sys::FATTR4_TYPE])
        .unwrap();
    assert_eq!(listing.len(), 2);
    let (file, state) = client
        .open(
            &root,
            b"data",
            nfsv41_sys::OPEN4_SHARE_ACCESS_READ,
            OpenCreate::NoCreate,
        )
        .unwrap();
    let (actual, eof) = client.read(&file, &state, 0, 1024 * 1024).unwrap();
    assert!(!eof);
    assert_eq!(actual, expected[..1024 * 1024]);
    let ops = [0, 1024 * 1024].map(|offset| ReadOp {
        fh: file.clone(),
        stateid: state,
        offset,
        count: 1024 * 1024,
    });
    thread_compound_stats();
    let outputs = client.readv(&ops).unwrap();
    assert_eq!(thread_compound_stats().0, 1);
    let whole: Vec<u8> = outputs
        .into_iter()
        .flat_map(|value| value.unwrap().0)
        .collect();
    assert_eq!(whole, expected);
    client.close(&file, &state).unwrap();
    let mode = std::env::var("VFSI_TEST_SERVER_MODE").unwrap();
    let writer = client.open(
        &root,
        b"data",
        nfsv41_sys::OPEN4_SHARE_ACCESS_WRITE,
        OpenCreate::NoCreate,
    );
    if mode == "rw" {
        let (file, state) = writer.unwrap();
        let replacement = b"native vNFS write";
        let (written, stable) = client.write(&file, &state, 192, replacement).unwrap();
        assert_eq!(written as usize, replacement.len());
        assert_eq!(stable, nfsv41_sys::stable_how4_FILE_SYNC4);
        client.close(&file, &state).unwrap();
        let disk = std::fs::read(std::env::var_os("VFSI_TEST_SERVER_FILE").unwrap()).unwrap();
        assert_eq!(&disk[192..192 + replacement.len()], replacement);
        let scratch = client.mkdir(&root, "client-scratch").unwrap();
        let (created, id) = client
            .open(
                &scratch,
                b"new",
                nfsv41_sys::OPEN4_SHARE_ACCESS_WRITE,
                OpenCreate::Guarded,
            )
            .unwrap();
        assert_eq!(client.write(&created, &id, 0, b"new file").unwrap().0, 8);
        client.close(&created, &id).unwrap();
        assert_eq!(
            client
                .open(
                    &scratch,
                    b"new",
                    nfsv41_sys::OPEN4_SHARE_ACCESS_WRITE,
                    OpenCreate::Guarded
                )
                .unwrap_err()
                .status,
            nfsv41_sys::nfsstat4_NFS4ERR_EXIST
        );
        client.setattr(&created, Some(0o640), Some(4)).unwrap();
        client.rename(&scratch, "new", &root, "renamed").unwrap();
        client.link(&scratch, &created, "hardlink").unwrap();
        let symbolic = client.symlink(&scratch, "symlink", "../renamed").unwrap();
        assert_eq!(client.readlink(&symbolic).unwrap(), b"../renamed");
        let backing = std::path::PathBuf::from(std::env::var_os("VFSI_TEST_SERVER_FILE").unwrap());
        let backing = backing.parent().unwrap();
        assert_eq!(std::fs::read(backing.join("renamed")).unwrap(), b"new ");
        assert_eq!(
            std::fs::read(backing.join("client-scratch/hardlink")).unwrap(),
            b"new "
        );
        client.remove(&scratch, "symlink").unwrap();
        client.remove(&scratch, "hardlink").unwrap();
        client.remove(&root, "renamed").unwrap();
        client.remove(&root, "client-scratch").unwrap();
    } else {
        assert_eq!(
            writer.unwrap_err().status,
            nfsv41_sys::nfsstat4_NFS4ERR_ROFS
        );
    }
}

#[test]
#[ignore = "requires a running vnfs-test-server with one READ failure per minor version"]
fn injected_read_failure() {
    let endpoint = std::env::var("VFSI_TEST_SERVER_ENDPOINT").unwrap();
    let minor = std::env::var("VFSI_TEST_SERVER_MINOR")
        .unwrap()
        .parse()
        .unwrap();
    #[cfg(not(feature = "rpcsec-gss"))]
    let mut client = NfsClient::connect_minor(&endpoint, minor).unwrap();
    #[cfg(feature = "rpcsec-gss")]
    let mut client = {
        use std::time::Duration;
        use vfsi_nfs::{NfsAuth, RpcsecGssProtection};

        let auth = match std::env::var("VFSI_TEST_SERVER_GSS_SERVICE") {
            Ok(service) => NfsAuth::RpcsecGss {
                service_principal: Some(service),
                protection: RpcsecGssProtection::Integrity,
            },
            Err(std::env::VarError::NotPresent) => NfsAuth::AuthSys,
            Err(error) => panic!("invalid VFSI_TEST_SERVER_GSS_SERVICE: {error}"),
        };
        NfsClient::connect_minor_with_authentication(
            &endpoint,
            minor,
            Duration::from_secs(10),
            Duration::from_secs(5),
            &auth,
        )
        .unwrap()
    };
    let root = client.root().clone();
    let (file, state) = client
        .open(
            &root,
            b"data",
            nfsv41_sys::OPEN4_SHARE_ACCESS_READ,
            OpenCreate::NoCreate,
        )
        .unwrap();
    let error = client.read(&file, &state, 0, 16).unwrap_err();
    assert_eq!(error.status, nfsv41_sys::nfsstat4_NFS4ERR_IO);
    let (data, eof) = client.read(&file, &state, 0, 16).unwrap();
    assert_eq!(data, (0..16).collect::<Vec<u8>>());
    assert!(!eof);
    client.close(&file, &state).unwrap();
}

#[test]
#[ignore = "requires the large test-server export"]
fn traverses_more_objects_than_the_handle_cache() {
    use std::collections::HashSet;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    struct RestoreSearchOnly(PathBuf);
    impl Drop for RestoreSearchOnly {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
        }
    }

    const DIRECTORIES: usize = 45;
    const FILES: usize = 200;
    let export = PathBuf::from(std::env::var_os("VFSI_TEST_SERVER_EXPORT").unwrap());
    let endpoint = std::env::var("VFSI_TEST_SERVER_ENDPOINT").unwrap();
    let minor = std::env::var("VFSI_TEST_SERVER_MINOR")
        .unwrap()
        .parse()
        .unwrap();
    let backing = export.join(format!("large-{minor}"));
    std::fs::create_dir(&backing).unwrap();
    let hidden_backing = backing.join("search-only");
    std::fs::create_dir(&hidden_backing).unwrap();
    std::fs::write(hidden_backing.join("known"), b"pinned").unwrap();
    std::fs::write(backing.join("moving"), b"relocated").unwrap();
    let restore = RestoreSearchOnly(hidden_backing);
    std::fs::set_permissions(&restore.0, std::fs::Permissions::from_mode(0o300)).unwrap();
    let cursor_backing = backing.join("cursor");
    std::fs::create_dir(&cursor_backing).unwrap();
    for file in 0..FILES {
        std::fs::File::create_new(cursor_backing.join(format!("file-{file:03}"))).unwrap();
    }
    for dir in 0..DIRECTORIES {
        let path = backing.join(format!("directory-{dir:02}"));
        std::fs::create_dir(&path).unwrap();
        for file in 0..FILES {
            std::fs::write(path.join(format!("file-{file:03}")), b"x").unwrap();
        }
    }

    let mut client = NfsClient::connect_minor(&endpoint, minor).unwrap();
    let root = client.root().clone();
    let large = client
        .lookup(&root, format!("large-{minor}").as_bytes())
        .unwrap();
    let hidden_dir = client.lookup(&large, b"search-only").unwrap();
    let hidden = client.lookup(&hidden_dir, b"known").unwrap();
    let moving = client.lookup(&large, b"moving").unwrap();
    client
        .rename(&large, "moving", &hidden_dir, "moved")
        .unwrap();
    let cursor_dir = client.lookup(&large, b"cursor").unwrap();
    let (first, mut cursor) = client
        .readdir_bounded(
            &cursor_dir,
            DirCookie::default(),
            &[nfsv41_sys::FATTR4_TYPE],
            4096,
        )
        .unwrap();
    assert_ne!(cursor.value, 0, "fixture must require a continuation");
    let mut cursor_names: HashSet<_> = first.into_iter().map(|entry| entry.name).collect();

    // Keep a stateid open while inactive handles are turned over.
    let initial_dir = client.lookup(&large, b"directory-00").unwrap();
    let (opened, state) = client
        .open(
            &initial_dir,
            b"file-000",
            nfsv41_sys::OPEN4_SHARE_ACCESS_READ,
            OpenCreate::NoCreate,
        )
        .unwrap();
    let old = client.lookup(&initial_dir, b"file-001").unwrap();
    let (directories, end) = client
        .readdir(
            &large,
            DirCookie::default(),
            &[nfsv41_sys::FATTR4_FILEHANDLE],
        )
        .unwrap();
    assert_eq!(directories.len(), DIRECTORIES + 2);
    assert_eq!(end.value, 0);
    let mut listed = 0;
    for dir in 0..DIRECTORIES {
        let path = format!("directory-{dir:02}");
        let directory = client.lookup(&large, path.as_bytes()).unwrap();
        let mut position = DirCookie::default();
        let mut names = HashSet::new();
        loop {
            let (entries, next) = client
                .readdir_bounded(&directory, position, &[nfsv41_sys::FATTR4_FILEHANDLE], 8192)
                .unwrap();
            for entry in entries {
                assert_eq!(
                    entry.attrs.len(),
                    60,
                    "entry must include a wire filehandle"
                );
                assert!(names.insert(entry.name));
            }
            if next.value == 0 {
                break;
            }
            assert_ne!(position, next);
            position = next;
        }
        for file in 0..FILES {
            assert!(names.contains(format!("file-{file:03}").as_bytes()));
        }
        listed += names.len();
    }
    assert_eq!(listed, 9_000);

    while cursor.value != 0 {
        let (entries, next) = client
            .readdir_bounded(&cursor_dir, cursor, &[nfsv41_sys::FATTR4_TYPE], 4096)
            .unwrap();
        for entry in entries {
            assert!(
                cursor_names.insert(entry.name),
                "continuation repeated an entry"
            );
        }
        assert_ne!(cursor, next);
        cursor = next;
    }
    assert_eq!(cursor_names.len(), FILES);
    assert_eq!(
        client.getattr(&old, &[nfsv41_sys::FATTR4_SIZE]).unwrap(),
        1u64.to_be_bytes()
    );
    assert_eq!(
        client.read(&opened, &state, 0, 1).unwrap(),
        (b"x".to_vec(), true)
    );
    client.close(&opened, &state).unwrap();
    assert_eq!(
        client.getattr(&hidden, &[nfsv41_sys::FATTR4_SIZE]).unwrap(),
        6u64.to_be_bytes(),
        "cache turnover must retain handles the server cannot rediscover by scanning"
    );
    assert_eq!(
        client.getattr(&moving, &[nfsv41_sys::FATTR4_SIZE]).unwrap(),
        9u64.to_be_bytes(),
        "cache turnover must use the renamed file's current parent"
    );
    drop(restore);
    std::fs::remove_dir_all(backing).unwrap();
}
