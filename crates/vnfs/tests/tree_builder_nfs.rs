#![cfg(feature = "nfs")]

use vnfs::ScalarExt;
use vnfs::directory::TreeBuildMode;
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
        let mut builder = client.tree_builder(&root).with_mode(TreeBuildMode::Fresh);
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
        {
            use vnfs::directory::{Permissions, SetAttrs, TreeEntry};
            let prefix = format!("{root}/linked");
            client
                .tree_builder(&prefix)
                .with_mode(TreeBuildMode::Fresh)
                .add_hard_link("alias", "sub/tool")
                .add_symlink("link", "sub/tool")
                .add_entry(
                    TreeEntry::copy("sub/tool", &paths[0])
                        .with_attrs(SetAttrs::new().permissions(Permissions::from_mode(0o751))),
                )
                .build()
                .unwrap();
            assert_eq!(
                client.vread_link(&[format!("{prefix}/link")]).unwrap()[0],
                std::path::Path::new("sub/tool")
            );
            assert_eq!(
                client
                    .attrs(format!("{prefix}/alias"))
                    .unwrap()
                    .mode()
                    .unwrap()
                    & 0o777,
                0o751
            );
            #[cfg(all(feature = "posix", unix))]
            {
                use vnfs::{helpers::copy_files_between, posix::Posix};
                let tmp = tempfile::tempdir().unwrap();
                let local = Posix::new(tmp.path()).unwrap();
                copy_files_between(&client, &local, &[(&paths[0], "download")]).unwrap();
                let output = format!("{prefix}/upload");
                copy_files_between(&local, &client, &[("download", &output)]).unwrap();
                assert_eq!(client.vread(&[output]).unwrap()[0], b"payload-0");
            }
        }
        // Direct NFS has exclusive creates but no atomic no-replace rename.
        let copy = client
            .tree_builder(format!("{root}/copy"))
            .with_mode(TreeBuildMode::Fresh)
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
        let merged = client
            .tree_builder(&root)
            .with_mode(TreeBuildMode::MergeReplace)
            .add_copy("dir-1/file", &paths[0])
            .add_copy("dir-2/file", &paths[3])
            .add_file("new", b"added")
            .build()
            .and_then(|()| {
                client
                    .tree_builder(&root)
                    .with_mode(TreeBuildMode::MergeSkip)
                    .add_copy("dir-1/file", &paths[4])
                    .build()
            })
            .and_then(|()| {
                client.vread(&[
                    paths[1].clone(),
                    paths[2].clone(),
                    paths[3].clone(),
                    format!("{root}/new"),
                ])
            });
        let overwritten = check_overwrite(&client, &root, &paths[0]);
        let reuse = client
            .tree_builder(&root)
            .with_mode(TreeBuildMode::MergeOverwrite);
        let reuse = (0..16).fold(reuse, |b, i| b.add_directory(format!("dir-{i}")));
        vnfs::diagnostics::take_and_reset();
        let reused = reuse.build();
        let reuse_stats = vnfs::diagnostics::take_and_reset();
        let linked = check_link_publication(&client, &root, &paths[0]);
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
        overwritten.unwrap();
        linked.unwrap();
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
            merged.unwrap(),
            [
                b"payload-0".to_vec(),
                b"payload-3".to_vec(),
                b"payload-3".to_vec(),
                b"added".to_vec()
            ]
        );
        let serial_root = format!("{root}-serial");
        reused.unwrap();
        eprintln!(
            "{version:?}: {} compounds reusing 16 sibling directories",
            reuse_stats.compounds
        );
        let mut serial = client.tree_builder(&serial_root).with_options(
            vnfs::directory::TreeOptions::new()
                .with_mode(TreeBuildMode::Fresh)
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
        let reuse = client.tree_builder(&serial_root).with_options(
            vnfs::directory::TreeOptions::new()
                .with_mode(TreeBuildMode::MergeOverwrite)
                .with_batch_size(std::num::NonZeroUsize::new(1).unwrap()),
        );
        let reuse = (0..16).fold(reuse, |b, i| b.add_directory(format!("dir-{i}")));
        vnfs::diagnostics::take_and_reset();
        let reused = reuse.build();
        let serial_reuse = vnfs::diagnostics::take_and_reset();
        client.remove_tree(&serial_root).unwrap();
        reused.unwrap();
        assert!(
            reuse_stats.compounds < serial_reuse.compounds,
            "directory reuse regressed: vector={reuse_stats:?}, serial={serial_reuse:?}"
        );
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

fn check_link_publication(client: &impl VfsiExt, root: &str, source: &str) -> std::io::Result<()> {
    use std::io::ErrorKind;
    for mode in [TreeBuildMode::MergeStrict, TreeBuildMode::MergeSkip] {
        let dir = format!("{root}/{mode:?}");
        let tree = || client.tree_builder(&dir).with_mode(mode);
        tree()
            .add_file("a", b"a")
            .add_file("b", b"b")
            .add_reader("reader", &b"read"[..])
            .add_stream("stream", &b"stream"[..])
            .add_writer("writer", |out| out.write_all(b"write"))
            .add_copy("copy", source)
            .build()
            .map_err(|e| e.into_cause())?;
        let race = format!("{dir}/race");
        let result = tree()
            .add_writer("race", |out| {
                out.write_all(b"loser")?;
                assert_eq!(client.attrs(&race).unwrap_err().kind(), ErrorKind::NotFound);
                client.write(&race, b"winner")
            })
            .build();
        if mode == TreeBuildMode::MergeSkip {
            result.map_err(|e| e.into_cause())?;
        } else {
            assert_eq!(result.unwrap_err().cause().kind(), ErrorKind::AlreadyExists);
        }
        let paths =
            ["a", "b", "reader", "stream", "writer", "copy", "race"].map(|p| format!("{dir}/{p}"));
        let files = client.vread(&paths).map_err(|e| e.into_cause())?;
        assert_eq!(
            files,
            [
                b"a".as_slice(),
                b"b",
                b"read",
                b"stream",
                b"write",
                b"payload-0",
                b"winner"
            ]
        );
        assert_eq!(client.read(source)?, b"payload-0");
        assert_eq!(
            client.list(&dir)?.len(),
            paths.len(),
            "staging names leaked"
        );
    }
    Ok(())
}

fn check_overwrite(client: &impl VfsiExt, root: &str, source: &str) -> std::io::Result<()> {
    // Exercise existing and new destinations in the same batch. The alias
    // must still name the original inode after the shorter copy.
    let retained = format!("{root}/linked/alias");
    let original = client.attrs(&retained)?.file_id().expect("NFS file ID");
    client.write(format!("{root}/short"), b"x")?;
    let mut overwrite = client
        .tree_builder(format!("{root}/linked"))
        .with_mode(TreeBuildMode::MergeOverwrite)
        .add_copy("sub/tool", format!("{root}/short"));
    for i in 0..35 {
        overwrite = overwrite.add_copy(format!("extra-{i}"), source);
    }
    overwrite.build().map_err(|e| e.into_cause())?;
    assert_eq!(client.read(&retained)?, b"x");
    assert_eq!(client.attrs(&retained)?.file_id(), Some(original));
    assert_eq!(
        client.read(format!("{root}/linked/extra-34"))?,
        b"payload-0"
    );
    client
        .tree_builder(format!("{root}/linked"))
        .with_mode(TreeBuildMode::MergeOverwrite)
        .add_file("extra-0", b"")
        .add_stream("extra-1", &b"hi"[..])
        .build()
        .map_err(|e| e.into_cause())?;
    assert!(client.read(format!("{root}/linked/extra-0"))?.is_empty());
    assert_eq!(client.read(format!("{root}/linked/extra-1"))?, b"hi");
    let collision = format!("{root}/race");
    let plan = client
        .tree_builder(&collision)
        .with_mode(TreeBuildMode::Fresh)
        .add_copy("name", source)
        .add_stream("start", std::io::empty());
    plan.status()
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    client.write(format!("{collision}/name"), b"winner")?;
    assert!(plan.build().is_err());
    assert_eq!(client.read(format!("{collision}/name"))?, b"winner");
    Ok(())
}
