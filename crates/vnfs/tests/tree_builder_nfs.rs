#![cfg(feature = "nfs")]

use vnfs::files::VfsiExt;

use vnfs::nfs::{Nfs, NfsVersion};

/// Optional live coverage; set VFSI_NFS_SERVER and VFSI_NFS_EXPORT. CI can
/// require it with VFSI_NFS_REQUIRED=1, matching the backend integration suite.
#[test]
fn tree_creation_batches_compounds_on_nfsv41_and_nfsv42() {
    let Ok(host) = std::env::var("VFSI_NFS_SERVER") else {
        assert_ne!(std::env::var("VFSI_NFS_REQUIRED").as_deref(), Ok("1"));
        return;
    };
    let export = std::env::var("VFSI_NFS_EXPORT").unwrap_or_else(|_| "/".into());
    let versions = match std::env::var("VFSI_NFS_MINOR").as_deref() {
        Ok("1") => vec![NfsVersion::V4_1],
        Ok("2") => vec![NfsVersion::V4_2],
        Err(std::env::VarError::NotPresent) => vec![NfsVersion::V4_1, NfsVersion::V4_2],
        value => panic!("invalid VFSI_NFS_MINOR: {value:?}"),
    };
    for version in versions {
        let client = Nfs::builder(&host)
            .root(&export)
            .version(version)
            .connect()
            .unwrap();
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = format!("/tree-helper-{}-{nonce}", std::process::id());
        let mut builder = client
            .tree_builder(&root)
            .with_mode(vnfs::directory::TreeCreateMode::Fresh);
        for index in 0..16 {
            builder = builder.add_file(
                format!("dir-{index}/file"),
                format!("payload-{index}").into_bytes(),
            );
        }
        vnfs::diagnostics::take_and_reset();
        let created = builder.build();
        let stats = vnfs::diagnostics::take_and_reset();
        created.unwrap();
        eprintln!(
            "{version:?}: {} compounds for 16 directories + 16 files",
            stats.compounds
        );
        let paths: Vec<_> = (0..16).map(|i| format!("{root}/dir-{i}/file")).collect();
        let contents = client.vread(&paths);
        // Direct NFS has exclusive creates but no atomic no-replace rename.
        let copy = client
            .tree_builder(format!("{root}/copy"))
            .with_mode(vnfs::directory::TreeCreateMode::Fresh)
            .add_copy("nested/data", &paths[0])
            .add_reader("reader", &b"stream"[..])
            .add_stream("nested/input", &b"short"[..])
            .add_writer("nested/output", |f| writeln!(f, "generated"))
            .build()
            .and_then(|()| {
                client.vread(&[
                    format!("{root}/copy/nested/data"),
                    format!("{root}/copy/reader"),
                    format!("{root}/copy/nested/input"),
                    format!("{root}/copy/nested/output"),
                ])
            });
        let moved = client
            .tree_builder(format!("{root}/move"))
            .with_mode(vnfs::directory::TreeCreateMode::Fresh)
            .add_rename("out", &paths[0])
            .build();
        let after = client.vread(&paths[..1]);
        // Clean the successfully created fixture before assertions, including
        // when verification failed. Never remove a root we failed to create.
        let cleanup = client.remove_tree(&root);
        assert_eq!(
            contents.unwrap(),
            (0..16)
                .map(|i| format!("payload-{i}").into_bytes())
                .collect::<Vec<_>>()
        );
        cleanup.unwrap();
        assert_eq!(
            copy.unwrap(),
            [
                b"payload-0".to_vec(),
                b"stream".to_vec(),
                b"short".to_vec(),
                b"generated\n".to_vec()
            ]
        );
        assert_eq!(
            moved.unwrap_err().cause().kind(),
            std::io::ErrorKind::Unsupported
        );
        assert_eq!(after.unwrap(), [b"payload-0".to_vec()]);
        let serial_root = format!("{root}-serial");
        let mut serial = client.tree_builder(&serial_root).with_options(
            vnfs::directory::TreeOptions::new()
                .with_mode(vnfs::directory::TreeCreateMode::Fresh)
                .with_batch_size(std::num::NonZeroUsize::new(1).unwrap()),
        );
        for index in 0..16 {
            serial = serial.add_file(
                format!("dir-{index}/file"),
                format!("payload-{index}").into_bytes(),
            );
        }
        vnfs::diagnostics::take_and_reset();
        serial.build().unwrap();
        let serial_stats = vnfs::diagnostics::take_and_reset();
        client.remove_tree(&serial_root).unwrap();
        eprintln!(
            "{version:?}: {} compounds with batch_size=1",
            serial_stats.compounds
        );
        assert!(
            stats.compounds < serial_stats.compounds,
            "vectorization regressed: vector={stats:?}, serial={serial_stats:?}"
        );
    }
}
