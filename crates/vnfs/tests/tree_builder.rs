#![cfg(all(feature = "auto", target_os = "linux"))]

use vnfs::ScalarExt;
use vnfs::directory::{TreeCreateMode, TreeEntry, TreeOptions};
use vnfs::error::ErrorKind;
use vnfs::files::Vfsi;
use vnfs::files::VfsiExt;
use vnfs::helpers::TreeBuilder;
use vnfs::posix::Posix;

#[test]
fn public_tree_writer_publishes_the_complete_tree_at_finish() {
    use std::io::Write;

    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    let root = temp.path().join("release");
    fs.create_tree("source", [TreeEntry::file("data", b"sample")])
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
fn duplicate_directories_do_not_consume_planned_entry_slots() {
    let temp = tempfile::tempdir().unwrap();
    let client = Posix::new(temp.path()).unwrap();
    TreeBuilder::new()
        .max_entries(1)
        .add_directory("a")
        .add_directory("./a")
        .add_directory("a/")
        .create(&client, "/one")
        .unwrap();
    assert!(client.attrs("/one/a").unwrap().is_dir());
    // Deduplication must not change the stored file position used for writes.
    TreeBuilder::new()
        .max_entries(2)
        .add_directory("a")
        .add_directory("./a")
        .add_file("a/file", "payload")
        .create(&client, "/with-file")
        .unwrap();
    assert_eq!(
        client
            .vread_ops(
                [vnfs::files::ReadOp::whole("/with-file/a/file")],
                vnfs::files::ReadOptions::default()
            )
            .unwrap()
            .remove(0)
            .data()
            .unwrap(),
        b"payload"
    );
}

#[test]
fn duplicate_directories_do_not_consume_path_storage_budget() {
    let temp = tempfile::tempdir().unwrap();
    let client = Posix::new(temp.path()).unwrap();
    let mut builder = TreeBuilder::new().max_total_bytes("/fixture/a".len());
    for _ in 0..32 {
        builder = builder.add_directory("./a");
    }
    builder.create(&client, "/fixture").unwrap();
    assert!(client.attrs("/fixture/a").unwrap().is_dir());
}

#[test]
fn original_error_indices_include_suppressed_directory_declarations() {
    let temp = tempfile::tempdir().unwrap();
    let client = Posix::new(temp.path()).unwrap();
    let builders = [
        (
            TreeBuilder::new()
                .add_directory("a")
                .add_directory("./a")
                .add_file("../invalid", ""),
            2,
        ),
        (
            TreeBuilder::new()
                .add_directory("a")
                .add_directory("./a")
                .add_file("a/file", "first")
                .add_file("a/file", "second"),
            3,
        ),
        (
            TreeBuilder::new()
                .max_entries(1)
                .add_directory("a")
                .add_directory("./a")
                .add_directory("b"),
            2,
        ),
    ];
    for (builder, expected_index) in builders {
        let error = builder.create(&client, "/fixture").unwrap_err();
        assert_eq!(error.index(), Some(expected_index));
        assert!(!temp.path().join("fixture").exists());
    }
}

#[test]
fn builds_nested_binary_empty_and_directory_entries_without_implicit_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    let client = Posix::new(temp.path()).unwrap();
    let tree = TreeBuilder::new()
        .batch_size(std::num::NonZeroUsize::new(2).expect("nonzero tuning value"))
        .add_file("config/./app.conf", "host = localhost")
        .add_file("data/blob", [0, 255, 10])
        .add_empty_file("logs/app.log")
        .add_directory("data/raw")
        .add_directory("data")
        .create(&client, "/fixture")
        .unwrap();
    assert_eq!(tree.root(), std::path::Path::new("/fixture"));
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
    drop(tree);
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
        let error = TreeBuilder::new()
            .add_file("valid", "ok")
            .add_file(path, "bad")
            .create(&client, "/fixture")
            .unwrap_err();
        assert_eq!(error.cause().kind(), ErrorKind::InvalidInput, "{path:?}");
        assert_eq!(error.index(), Some(1));
        assert!(!temp.path().join("fixture").exists());
    }
    for builder in [
        TreeBuilder::new()
            .add_file("a", "one")
            .add_file("./a", "two"),
        TreeBuilder::new().add_file("a", "one").add_directory("a"),
        TreeBuilder::new().add_directory("a").add_file("a", "one"),
        TreeBuilder::new()
            .add_file("a", "one")
            .add_file("a/b", "two"),
        TreeBuilder::new()
            .add_file("a/b", "one")
            .add_file("a", "two"),
    ] {
        let error = builder.create(&client, "/fixture").unwrap_err();
        assert_eq!(error.cause().kind(), ErrorKind::InvalidInput);
        assert_eq!(error.index(), Some(1));
        assert!(!temp.path().join("fixture").exists());
    }
}

#[test]
fn budgets_include_implicit_directories_payloads_and_planned_path_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let client = Posix::new(temp.path()).unwrap();
    let builders = [
        TreeBuilder::new().max_entries(2).add_file("a/b/c", ""),
        TreeBuilder::new().max_total_bytes(5).add_file("f", "12345"),
        TreeBuilder::new().max_total_bytes(10).add_file("a/b", ""),
        TreeBuilder::new()
            .add_directory(std::iter::repeat_n("x", 129).collect::<Vec<_>>().join("/")),
    ];
    for builder in builders {
        assert!(builder.create(&client, "/fixture").is_err());
        assert!(!temp.path().join("fixture").exists());
    }
    // Exact final path+payload budget succeeds.
    TreeBuilder::new()
        .max_total_bytes("/fixture/f".len() + 3)
        .add_file("f", "123")
        .create(&client, "/fixture")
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
            TreeBuilder::new()
                .add_file("keep", "replacement")
                .create(&client, root)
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
    TreeBuilder::new().create(&client, "/empty").unwrap();
    assert!(client.list("/empty").unwrap().is_empty());
    let error = TreeBuilder::new()
        .add_file("f", "payload")
        .create(&client, "/missing/root")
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
    let tree = TreeBuilder::new()
        .add_file("a/file", "a")
        .add_file("b/file", "b")
        .create(&client, "/fixture")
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
    client.remove_tree(tree.root()).unwrap();
}
