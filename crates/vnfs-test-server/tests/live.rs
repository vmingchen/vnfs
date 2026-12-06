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
    let mut client = NfsClient::connect_minor(&endpoint, minor).unwrap();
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
