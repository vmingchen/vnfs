#![cfg(all(feature = "auto", target_os = "linux"))]

use vnfs::ScalarExt;
use vnfs::directory::{TreeCreateMode, TreeEntry, TreeOptions};
use vnfs::error::ErrorKind;
use vnfs::files::Vfsi;
use vnfs::files::VfsiExt;

use vnfs::posix::Posix;

#[test]
fn public_tree_writer_publishes_the_complete_tree_at_finish() {
    use std::io::Write;

    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    let root = temp.path().join("release");
    fs.build_tree("source", [TreeEntry::file("data", b"sample")])
        .unwrap();

    let options = TreeOptions::new().with_mode(TreeCreateMode::Atomic);
    let mut tree = fs.tree_writer("release", options).unwrap();
    tree.add(TreeEntry::copy("docs/data", "source/data"))
        .unwrap();
    let mut file = tree.create_file("manifest").unwrap();
    writeln!(file, "docs/data").unwrap();
    file.finish().unwrap();
    assert!(!root.try_exists().unwrap());

    tree.finish().unwrap();
    assert_eq!(std::fs::read(root.join("docs/data")).unwrap(), b"sample");
    assert_eq!(
        std::fs::read(root.join("manifest")).unwrap(),
        b"docs/data\n"
    );
}

#[test]
fn duplicate_directories_and_limit_errors_retain_input_indices() {
    let temp = tempfile::tempdir().unwrap();
    let client = Posix::new(temp.path()).unwrap();
    let plan = || client.tree_builder("fixture");
    for (builder, expected) in [
        (plan().add_directory("a").add_directory("a"), 1),
        (
            plan()
                .add_directory("a")
                .add_directory("b")
                .add_file("../invalid", b""),
            2,
        ),
        (
            plan()
                .add_directory("a")
                .add_directory("b")
                .add_file("c", b"one")
                .add_file("c", b"two"),
            3,
        ),
        (
            plan()
                .with_options(TreeOptions::new().with_max_entries(1))
                .add_directory("a")
                .add_directory("b"),
            1,
        ),
    ] {
        let error = builder.build().unwrap_err();
        assert_eq!(error.index(), Some(expected));
        assert!(!temp.path().join("fixture").exists());
    }
}

#[test]
fn builds_nested_binary_empty_and_directory_entries_without_implicit_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    let client = Posix::new(temp.path()).unwrap();
    client
        .tree_builder("/fixture")
        .with_options(TreeOptions::new().with_batch_size(std::num::NonZeroUsize::new(2).unwrap()))
        .add_file("config/app.conf", b"host = localhost")
        .add_file("data/blob", vec![0, 255, 10])
        .add_empty_file("logs/app.log")
        .add_directory("data/raw")
        .add_directory("data")
        .build()
        .unwrap();
    assert_eq!(
        client
            .vread_ops(
                [vnfs::files::ReadOp::whole("/fixture/config/app.conf")],
                vnfs::files::ReadOptions::default()
            )
            .unwrap()
            .remove(0)
            .data()
            .unwrap(),
        b"host = localhost"
    );
    assert_eq!(
        client
            .vread_ops(
                [vnfs::files::ReadOp::whole("/fixture/data/blob")],
                vnfs::files::ReadOptions::default()
            )
            .unwrap()
            .remove(0)
            .data()
            .unwrap(),
        [0, 255, 10]
    );
    assert!(
        client
            .vread_ops(
                [vnfs::files::ReadOp::whole("/fixture/logs/app.log")],
                vnfs::files::ReadOptions::default()
            )
            .unwrap()
            .remove(0)
            .into_data()
            .unwrap()
            .is_empty()
    );
    assert!(client.attrs("/fixture/data/raw").unwrap().is_dir());
    assert!(temp.path().join("fixture/config/app.conf").exists());
    client.remove_tree("/fixture").unwrap();
    assert!(!temp.path().join("fixture").exists());
}

#[test]
fn rejects_invalid_paths_and_collisions_before_creating_root() {
    let temp = tempfile::tempdir().unwrap();
    let client = Posix::new(temp.path()).unwrap();
    for path in [
        "../outside",
        "a/../../outside",
        "/outside",
        "",
        ".",
        "a\0b",
        "file/",
        "file/.",
    ] {
        let error = client
            .tree_builder("/fixture")
            .add_file("valid", b"ok")
            .add_file(path, b"bad")
            .build()
            .unwrap_err();
        assert_eq!(error.cause().kind(), ErrorKind::InvalidInput, "{path:?}");
        assert_eq!(error.index(), Some(1));
        assert!(!temp.path().join("fixture").exists());
    }
    for builder in [
        client
            .tree_builder("/fixture")
            .add_file("a", b"one")
            .add_file("./a", b"two"),
        client
            .tree_builder("/fixture")
            .add_file("a", b"one")
            .add_directory("a"),
        client
            .tree_builder("/fixture")
            .add_directory("a")
            .add_file("a", b"one"),
        client
            .tree_builder("/fixture")
            .add_file("a", b"one")
            .add_file("a/b", b"two"),
        client
            .tree_builder("/fixture")
            .add_file("a/b", b"one")
            .add_file("a", b"two"),
    ] {
        let error = builder.build().unwrap_err();
        assert_eq!(error.cause().kind(), ErrorKind::InvalidInput);
        assert_eq!(error.index(), Some(1));
        assert!(!temp.path().join("fixture").exists());
    }
}

#[test]
fn budgets_bound_depth_payloads_and_explicit_path_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let client = Posix::new(temp.path()).unwrap();
    let builders = [
        client
            .tree_builder("/fixture")
            .with_options(TreeOptions::new().with_max_depth(2))
            .add_file("a/b/c", b""),
        client
            .tree_builder("/fixture")
            .with_options(TreeOptions::new().with_max_bytes(4))
            .add_file("f", b"12345"),
        client
            .tree_builder("/fixture")
            .with_options(TreeOptions::new().with_max_path_bytes(2))
            .add_file("a/b", b""),
        client
            .tree_builder("/fixture")
            .add_directory(std::iter::repeat_n("x", 129).collect::<Vec<_>>().join("/")),
    ];
    for builder in builders {
        assert!(builder.build().is_err());
        assert!(!temp.path().join("fixture").exists());
    }
    // Exact final path+payload budget succeeds.
    client
        .tree_builder("/fixture")
        .with_options(TreeOptions::new().with_max_path_bytes(1).with_max_bytes(3))
        .add_file("f", b"123")
        .build()
        .unwrap();
    assert_eq!(
        client
            .vread_ops(
                [vnfs::files::ReadOp::whole("/fixture/f")],
                vnfs::files::ReadOptions::default()
            )
            .unwrap()
            .remove(0)
            .data()
            .unwrap(),
        b"123"
    );
}

#[test]
fn existing_root_is_not_overwritten_or_cleaned_up_even_if_it_is_a_symlink() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let client = Posix::new(temp.path()).unwrap();
    client.mkdir("/existing").unwrap();
    client.write("/existing/keep", b"original").unwrap();
    symlink("existing", temp.path().join("link")).unwrap();
    for root in ["/existing", "/link"] {
        assert!(
            client
                .tree_builder(root)
                .with_mode(TreeCreateMode::Fresh)
                .add_file("keep", b"replacement")
                .build()
                .is_err()
        );
        assert_eq!(
            client
                .vread_ops(
                    [vnfs::files::ReadOp::whole("/existing/keep")],
                    vnfs::files::ReadOptions::default()
                )
                .unwrap()
                .remove(0)
                .data()
                .unwrap(),
            b"original"
        );
    }
}

#[test]
fn empty_tree_and_missing_root_parent_have_explicit_semantics() {
    let temp = tempfile::tempdir().unwrap();
    let client = Posix::new(temp.path()).unwrap();
    client
        .tree_builder("/empty")
        .with_mode(TreeCreateMode::Fresh)
        .build()
        .unwrap();
    assert!(client.list("/empty").unwrap().is_empty());
    let error = client
        .tree_builder("/missing/root")
        .with_mode(TreeCreateMode::Fresh)
        .add_file("f", b"payload")
        .build()
        .unwrap_err();
    assert_eq!(error.cause().kind(), ErrorKind::NotFound);
    assert!(!temp.path().join("missing").exists());
}

#[test]
fn bulk_directory_creation_preserves_error_context_and_independent_successes() {
    let temp = tempfile::tempdir().unwrap();
    let client = Posix::new(temp.path()).unwrap();
    client.mkdir("/taken").unwrap();
    let error = client
        .vmkdir_ops_each(&[
            vnfs::directory::CreateDirOp::new("/first", 0o777),
            vnfs::directory::CreateDirOp::new("/taken", 0o777),
            vnfs::directory::CreateDirOp::new("/last", 0o777),
        ])
        .map_err(vnfs::error::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_core::internal::collect_vec_result(Ok(outcomes), count).map(|_| ())
        })
        .unwrap_err();
    assert_eq!(error.cause().kind(), ErrorKind::AlreadyExists);
    assert_eq!(error.index(), Some(1));
    assert_eq!(
        vfsi_core::internal::errors::path(error.cause()),
        Some(std::path::Path::new("/taken"))
    );
    assert!(temp.path().join("first").is_dir());
    assert!(temp.path().join("last").is_dir());
    assert!(
        client
            .vmkdir_ops_each(&[
                vnfs::directory::CreateDirOp::new("/duplicate", 0o777),
                vnfs::directory::CreateDirOp::new("/duplicate", 0o777)
            ])
            .map_err(vnfs::error::IndexedError::unattributed)
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_core::internal::collect_vec_result(Ok(outcomes), count).map(|_| ())
            })
            .is_err()
    );
    assert!(
        temp.path().join("duplicate").is_dir(),
        "only the duplicate input is rejected"
    );
    client
        .vmkdir_ops_each(&[] as &[vfsi_core::CreateDirOp<&str>])
        .unwrap();
}

#[test]
fn routed_client_supports_the_same_builder_and_directory_preflight() {
    let temp = tempfile::tempdir().unwrap();
    let client = vnfs::mounted::Auto::new(temp.path()).unwrap();
    client
        .tree_builder("/fixture")
        .add_file("a/file", b"a")
        .add_file("b/file", b"b")
        .build()
        .unwrap();
    assert_eq!(
        client
            .vread_ops(
                [
                    vnfs::files::ReadOp::whole("/fixture/a/file"),
                    vnfs::files::ReadOp::whole("/fixture/b/file")
                ],
                vnfs::files::ReadOptions::default()
            )
            .unwrap()
            .into_iter()
            .map(|r| r.into_data().unwrap())
            .collect::<Vec<_>>(),
        [b"a".to_vec(), b"b".to_vec()]
    );
    assert!(
        client
            .vmkdir_ops_each(&[
                vnfs::directory::CreateDirOp::new("/duplicate", 0o777),
                vnfs::directory::CreateDirOp::new("/duplicate", 0o777)
            ])
            .map_err(vnfs::error::IndexedError::unattributed)
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_core::internal::collect_vec_result(Ok(outcomes), count).map(|_| ())
            })
            .is_err()
    );
    assert!(
        temp.path().join("duplicate").is_dir(),
        "only the duplicate input is rejected"
    );
    client
        .vmkdir_ops_each(&[] as &[vfsi_core::CreateDirOp<&str>])
        .unwrap();
    client.remove_tree("/fixture").unwrap();
}

#[test]
fn plan_defers_io_and_copies_before_consuming_source() {
    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    fs.write("/source", b"original").unwrap();
    let mut input = &b"abc"[..];
    let mut plan = fs
        .tree_builder("report")
        .with_options(
            TreeOptions::new()
                .with_mode(TreeCreateMode::Fresh)
                .with_batch_size(std::num::NonZeroUsize::MIN),
        )
        .add_rename("moved", "/source")
        .add_copy("docs/a", "/source")
        .add_reader("notes", &mut input);
    plan.push(TreeEntry::copy("docs/b", "/source"));
    assert!(!temp.path().join("report").exists());
    assert!(temp.path().join("source").exists());
    plan.build().unwrap();
    assert!(input.is_empty());
    assert!(!temp.path().join("source").exists());
    assert_eq!(
        fs.vread(&[
            "report/docs/a",
            "report/docs/b",
            "report/moved",
            "report/notes"
        ])
        .unwrap(),
        [
            b"original".to_vec(),
            b"original".to_vec(),
            b"original".to_vec(),
            b"abc".to_vec()
        ]
    );
}

#[test]
fn failed_copy_keeps_source_and_staged_rename_never_starts() {
    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    fs.write("source", b"source").unwrap();
    fs.mkdir("existing").unwrap();
    fs.write("existing/target", b"keep").unwrap();
    let e = fs
        .tree_builder("existing")
        .add_copy("target", "source")
        .add_rename("moved", "source")
        .build()
        .unwrap_err();
    assert_eq!(e.index(), Some(0));
    assert_eq!(fs.read("existing/target").unwrap(), b"keep");
    for mode in [TreeCreateMode::Atomic, TreeCreateMode::Replace] {
        assert!(
            fs.tree_builder("out")
                .with_mode(mode)
                .add_rename("target", "source")
                .build()
                .is_err()
        );
        assert!(!temp.path().join("out").exists());
    }
    assert_eq!(fs.read("source").unwrap(), b"source");
}

#[test]
fn abandoned_and_invalid_plans_preserve_existing_tree() {
    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    fs.mkdir("out").unwrap();
    fs.write("out/data", b"keep").unwrap();
    drop(
        fs.tree_builder("out")
            .with_mode(TreeCreateMode::Replace)
            .add_empty_file("data"),
    );
    assert!(
        fs.tree_builder("out")
            .with_mode(TreeCreateMode::Replace)
            .add_copy("copy", "out/data")
            .build()
            .is_err()
    );
    assert_eq!(fs.read("out/data").unwrap(), b"keep");
}
