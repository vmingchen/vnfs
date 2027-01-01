#![cfg(all(feature = "auto", target_os = "linux"))]

use vnfs::ScalarExt;
use vnfs::directory::{TreeBuildMode, TreeEntry, TreeOptions};
use vnfs::error::ErrorKind;
use vnfs::files::Vfsi;
use vnfs::files::VfsiExt;

use vnfs::posix::Posix;

#[test]
fn builder_publishes_the_complete_tree_at_build() {
    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    let root = temp.path().join("release");
    fs.build_tree("source", [TreeEntry::file("data", b"sample")])
        .unwrap();

    let options = TreeOptions::new().with_mode(TreeBuildMode::Atomic);
    let tree = fs
        .tree_builder("release")
        .with_options(options)
        .add_copy("docs/data", "source/data")
        .add_writer("manifest", |file| writeln!(file, "docs/data"));
    assert!(!root.try_exists().unwrap());
    tree.build().unwrap();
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
                .with_mode(TreeBuildMode::Fresh)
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
        .with_mode(TreeBuildMode::Fresh)
        .build()
        .unwrap();
    assert!(client.list("/empty").unwrap().is_empty());
    let error = client
        .tree_builder("/missing/root")
        .with_mode(TreeBuildMode::Fresh)
        .add_file("f", b"payload")
        .build()
        .unwrap_err();
    assert_eq!(error.cause().kind(), ErrorKind::NotFound);
    assert!(!temp.path().join("missing").exists());
}

fn check_directory_preflight(client: &impl Vfsi, root: &std::path::Path) {
    let results = client
        .vmkdir_ops_each(&[
            vnfs::directory::CreateDirOp::new("/duplicate", 0o777),
            vnfs::directory::CreateDirOp::new("/duplicate", 0o777),
        ])
        .unwrap();
    assert!(matches!(results.as_slice(), [Ok(()), Err(_)]));
    assert!(root.join("duplicate").is_dir());
    assert!(
        client
            .vmkdir_ops_each(&[] as &[vfsi_core::CreateDirOp<&str>])
            .unwrap()
            .is_empty()
    );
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
        .and_then(|outcomes| vfsi_core::internal::collect_vec_result(Ok(outcomes), 3).map(|_| ()))
        .unwrap_err();
    assert_eq!(error.cause().kind(), ErrorKind::AlreadyExists);
    assert_eq!(error.index(), Some(1));
    assert_eq!(
        vfsi_core::internal::errors::path(error.cause()),
        Some(std::path::Path::new("/taken"))
    );
    assert!(temp.path().join("first").is_dir());
    assert!(temp.path().join("last").is_dir());
    check_directory_preflight(&client, temp.path());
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
    check_directory_preflight(&client, temp.path());
    client.remove_tree("/fixture").unwrap();
}

#[test]
fn plan_defers_io_and_reuses_copy_source() {
    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    fs.write("/source", b"original").unwrap();
    let mut input = &b"abc"[..];
    let mut plan = fs
        .tree_builder("report")
        .with_options(
            TreeOptions::new()
                .with_mode(TreeBuildMode::Fresh)
                .with_batch_size(std::num::NonZeroUsize::MIN),
        )
        .add_copy("docs/a", "/source")
        .add_reader("notes", &mut input);
    plan.push(TreeEntry::copy("docs/b", "/source"));
    assert!(!temp.path().join("report").exists());
    assert!(temp.path().join("source").exists());
    plan.build().unwrap();
    assert!(input.is_empty());
    assert_eq!(fs.read("source").unwrap(), b"original");
    assert_eq!(
        fs.vread(&["report/docs/a", "report/docs/b", "report/notes"])
            .unwrap(),
        [b"original".to_vec(), b"original".to_vec(), b"abc".to_vec()]
    );
}

#[test]
fn failed_copy_preserves_source_for_staged_retry() {
    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    fs.write("source", b"source").unwrap();
    fs.mkdir("existing").unwrap();
    fs.write("existing/target", b"keep").unwrap();
    let e = fs
        .tree_builder("existing")
        .add_copy("target", "source")
        .build()
        .unwrap_err();
    assert_eq!(e.index(), Some(0));
    assert_eq!(fs.read("existing/target").unwrap(), b"keep");
    for mode in [TreeBuildMode::Atomic, TreeBuildMode::Replace] {
        fs.tree_builder("out")
            .with_mode(mode)
            .add_copy("target", "source")
            .build()
            .unwrap();
        assert_eq!(fs.read("out/target").unwrap(), b"source");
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
            .with_mode(TreeBuildMode::Replace)
            .add_empty_file("data"),
    );
    assert!(
        fs.tree_builder("out")
            .with_mode(TreeBuildMode::Replace)
            .add_copy("copy", "out/data")
            .build()
            .is_err()
    );
    assert_eq!(fs.read("out/data").unwrap(), b"keep");
}

#[test]
fn immediate_entries_preserve_deferred_sources_and_share_limits() {
    let dir = tempfile::tempdir().unwrap();
    let fs = Posix::new(dir.path()).unwrap();
    fs.mkdir("report").unwrap();
    fs.write("report/source", b"keep").unwrap();
    for mode in [TreeBuildMode::Replace, TreeBuildMode::MergeReplace] {
        let plan = fs
            .tree_builder("report")
            .with_mode(mode)
            .add_copy("backup", "report/source")
            .add_writer("source", |_| panic!("must reject before writing"));
        assert!(plan.build().is_err());
        assert_eq!(fs.read("report/source").unwrap(), b"keep");
    }
    let plan = fs
        .tree_builder("new")
        .with_options(
            TreeOptions::new()
                .with_mode(TreeBuildMode::Atomic)
                .with_max_bytes(4),
        )
        .add_file("queued", b"ab")
        .add_stream("stream", &b"x"[..])
        .add_writer("writer", |out| out.write_all(b"yz"));
    assert_eq!(plan.status().unwrap_err().index(), Some(2));
    let failure = plan
        .add_writer("later", |_| panic!("failure must be sticky"))
        .build()
        .unwrap_err();
    assert_eq!(failure.index(), Some(2));
    assert_eq!(failure.cause().kind(), ErrorKind::InvalidInput);
    assert!(!dir.path().join("new").exists());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn immediate_input_rejects_parent_collisions_before_setup() {
    let dir = tempfile::tempdir().unwrap();
    let fs = Posix::new(dir.path()).unwrap();
    let plan = fs
        .tree_builder("report")
        .add_directory("docs")
        .add_directory("docs")
        .add_writer("later", |_| panic!("invalid manifest"));
    assert_eq!(plan.status().unwrap_err().index(), Some(1));
    assert_eq!(plan.build().unwrap_err().index(), Some(1));
    for (queued, immediate) in [("a", "a/b"), ("a/b", "a"), ("a", "a")] {
        assert!(
            fs.tree_builder("report")
                .add_empty_file(queued)
                .add_stream(immediate, std::io::empty())
                .build()
                .is_err()
        );
        assert!(!dir.path().join("report").exists());
    }
}

#[test]
fn preflight_errors_belong_to_the_queued_transfer() {
    let dir = tempfile::tempdir().unwrap();
    let fs = Posix::new(dir.path()).unwrap();
    fs.mkdir("out").unwrap();
    fs.write("out/original", b"keep").unwrap();
    for source in ["out/original", "missing"] {
        let plan = fs
            .tree_builder("out")
            .with_mode(TreeBuildMode::Replace)
            .add_directory("docs")
            .add_copy("docs/data", source)
            .add_writer("later", |_| panic!("preflight must fail first"));
        assert_eq!(plan.status().unwrap_err().index(), Some(1));
        assert_eq!(plan.build().unwrap_err().index(), Some(1));
        assert_eq!(fs.read("out/original").unwrap(), b"keep");
    }
}

#[test]
fn streams_cannot_spend_bytes_reserved_for_copies() {
    let dir = tempfile::tempdir().unwrap();
    let fs = Posix::new(dir.path()).unwrap();
    fs.write("source", b"123").unwrap();
    fs.mkdir("out").unwrap();
    fs.write("out/data", b"keep").unwrap();
    let plan = fs
        .tree_builder("out")
        .with_options(
            TreeOptions::new()
                .with_mode(TreeBuildMode::MergeReplace)
                .with_max_bytes(4),
        )
        .add_copy("copy", "source")
        .add_stream("data", &b"xx"[..]);
    assert_eq!(fs.read("out/data").unwrap(), b"keep");
    assert_eq!(plan.build().unwrap_err().index(), Some(1));
}

#[test]
fn immediate_writers_reserve_new_transfers_once_per_group() {
    let dir = tempfile::tempdir().unwrap();
    let fs = Posix::new(dir.path()).unwrap();
    fs.write("source", b"123").unwrap();
    for limit in [5, 6] {
        let root = format!("out-{limit}");
        let plan = fs
            .tree_builder(&root)
            .with_options(
                TreeOptions::new()
                    .with_mode(TreeBuildMode::Atomic)
                    .with_max_bytes(limit),
            )
            .add_stream("first", &b"a"[..])
            .add_copy("copy", "source")
            .add_writer("second", |out| out.write_all(b"b"))
            .add_writer("third", |out| out.write_all(b"c"));
        if limit == 5 {
            assert_eq!(plan.status().unwrap_err().index(), Some(3));
            assert!(plan.build().is_err());
            assert!(!dir.path().join(root).exists());
        } else {
            plan.build().unwrap();
            assert_eq!(fs.read(format!("{root}/copy")).unwrap(), b"123");
        }
    }
}

#[test]
fn merge_policies_cover_copies_and_unrelated_files() {
    for mode in [
        TreeBuildMode::MergeStrict,
        TreeBuildMode::MergeReplace,
        TreeBuildMode::MergeSkip,
    ] {
        let temp = tempfile::tempdir().unwrap();
        let fs = Posix::new(temp.path()).unwrap();
        fs.mkdir("out").unwrap();
        for name in ["out/copy", "out/keep"] {
            fs.write(name, b"old").unwrap();
        }
        fs.write("source", b"new").unwrap();
        let results = fs
            .build_tree_each_with(
                "out",
                [
                    TreeEntry::copy("copy", "source"),
                    TreeEntry::copy("new-copy", "source"),
                ],
                TreeOptions::new().with_mode(mode),
            )
            .unwrap();
        for (i, result) in results.into_iter().enumerate() {
            if i == 0 && mode == TreeBuildMode::MergeStrict {
                assert_eq!(result.unwrap_err().cause().kind(), ErrorKind::AlreadyExists);
            } else {
                result.unwrap();
            }
        }
        let replaced = mode == TreeBuildMode::MergeReplace;
        assert_eq!(
            fs.read("out/copy").unwrap(),
            if replaced { b"new" } else { b"old" }
        );
        for path in ["out/new-copy", "source"] {
            assert_eq!(fs.read(path).unwrap(), b"new");
        }
        assert_eq!(fs.read("out/keep").unwrap(), b"old");
        assert_eq!(fs.list("out").unwrap().len(), 3);
    }
}

#[test]
fn merge_skip_avoids_consuming_inputs_and_handles_late_conflicts() {
    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    fs.mkdir("out").unwrap();
    for name in ["file", "reader", "stream", "writer", "done"] {
        fs.write(format!("out/{name}"), b"old").unwrap();
    }
    let mut reader = std::io::Cursor::new(b"data");
    let mut stream = std::io::Cursor::new(b"more");
    fs.tree_builder("out")
        .with_mode(TreeBuildMode::MergeSkip)
        .add_file("file", b"new")
        .add_reader("reader", &mut reader)
        .add_copy("done", "missing-source")
        .add_stream("stream", &mut stream)
        .add_writer("writer", |_| panic!("skipped producer"))
        .add_writer("race", |out| {
            fs.write("out/race", b"winner")?;
            out.write_all(b"loser")
        })
        .add_file("nested/new", b"new")
        .build()
        .unwrap();
    assert_eq!((reader.position(), stream.position()), (0, 0));
    for name in ["file", "reader", "stream", "writer", "done"] {
        assert_eq!(fs.read(format!("out/{name}")).unwrap(), b"old");
    }
    assert_eq!(fs.read("out/race").unwrap(), b"winner");
    assert_eq!(fs.read("out/nested/new").unwrap(), b"new");
    assert_eq!(fs.list("out").unwrap().len(), 7);
}

#[test]
fn merge_skip_and_replace_reject_nonregular_targets() {
    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    fs.mkdir("out").unwrap();
    fs.mkdir("out/dir").unwrap();
    fs.write("src", b"keep").unwrap();
    std::os::unix::fs::symlink("../src", temp.path().join("out/link")).unwrap();
    for mode in [TreeBuildMode::MergeSkip, TreeBuildMode::MergeReplace] {
        for path in ["link", "dir"] {
            let tree = || fs.tree_builder("out").with_mode(mode);
            assert!(tree().add_copy(path, "src").build().is_err());
            assert!(tree().add_file(path, b"bad").build().is_err());
        }
    }
    assert_eq!(fs.read("src").unwrap(), b"keep");
    assert!(temp.path().join("out/link").is_symlink());
}

#[test]
fn metadata_and_links_are_finalized_after_data() {
    use std::os::unix::fs::MetadataExt;
    use vnfs::directory::{Permissions, SetAttrs};
    let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
    for mode in [
        TreeBuildMode::Fresh,
        TreeBuildMode::Atomic,
        TreeBuildMode::MergeStrict,
        TreeBuildMode::MergeReplace,
    ] {
        let temp = tempfile::tempdir().unwrap();
        let fs = Posix::new(temp.path()).unwrap();
        fs.write("source", b"copy").unwrap();
        let attrs = |mode| {
            SetAttrs::new()
                .permissions(Permissions::from_mode(mode))
                .modified(stamp)
        };
        fs.tree_builder("out")
            .with_options(
                TreeOptions::new()
                    .with_mode(mode)
                    .with_root_attrs(attrs(0o750)),
            )
            .add_hard_link("alias", "sub/tool")
            .add_symlink("sub/link", "../missing")
            .add_entry(TreeEntry::copy("sub/tool", "source").with_attrs(attrs(0o751)))
            .add_entry(TreeEntry::file("sub/bytes", b"data").with_attrs(attrs(0o640)))
            .add_entry(TreeEntry::reader("sub/read", &b"data"[..]).with_attrs(attrs(0o600)))
            .add_entry(TreeEntry::dir("sub").with_attrs(attrs(0o550)))
            .build()
            .unwrap();
        let root = temp.path().join("out");
        let meta = |p: &str| std::fs::metadata(root.join(p)).unwrap();
        for (path, mode) in [
            ("", 0o750),
            ("sub/tool", 0o751),
            ("sub/bytes", 0o640),
            ("sub/read", 0o600),
            ("sub", 0o550),
        ] {
            let m = meta(path);
            assert_eq!(m.mode() & 0o777, mode);
            assert_eq!(m.modified().unwrap(), stamp);
        }
        assert_eq!(meta("alias").ino(), meta("sub/tool").ino());
        assert_eq!(
            std::fs::read_link(root.join("sub/link")).unwrap(),
            std::path::Path::new("../missing")
        );
        fs.chmod("out/sub", Permissions::from_mode(0o700)).unwrap();
    }
}

#[test]
fn native_names_and_portable_validation() {
    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    for path in ["a:b", "dot.", "space ", "literal\\name", "literal\\\\name"] {
        fs.tree_builder("out").add_file(path, b"x").build().unwrap();
        assert_eq!(fs.read(format!("out/{path}")).unwrap(), b"x");
        assert!(
            fs.tree_builder("portable")
                .with_options(TreeOptions::new().with_portable_names(true))
                .add_file(path, b"x")
                .build()
                .is_err()
        );
    }
    for path in ["a/./b", "a//b", "a/../b"] {
        assert!(
            fs.tree_builder("other")
                .add_file(path, b"")
                .build()
                .is_err()
        );
    }
}

#[test]
fn invalid_links_and_truncation_cannot_clear_replace_root() {
    use vnfs::directory::SetAttrs;
    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    fs.mkdir("out").unwrap();
    fs.write("out/keep", b"keep").unwrap();
    for entry in [
        TreeEntry::hard_link("alias", "../outside"),
        TreeEntry::hard_link("alias", "missing"),
        TreeEntry::symlink("alias", ""),
        TreeEntry::file("data", b"x").with_attrs(SetAttrs::new().len(10)),
    ] {
        assert!(
            fs.tree_builder("out")
                .with_mode(TreeBuildMode::Replace)
                .add_entry(entry)
                .build()
                .is_err()
        );
        assert_eq!(fs.read("out/keep").unwrap(), b"keep");
    }
    assert!(
        fs.tree_builder("out")
            .add_symlink("dir", "..")
            .add_file("dir/leak", b"x")
            .build()
            .is_err()
    );
    assert!(!temp.path().join("leak").exists());
}

#[test]
fn copy_rejects_symlink_substituted_after_preflight() {
    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    fs.write("source", b"old").unwrap();
    fs.write("secret", b"hidden").unwrap();
    let plan = fs
        .tree_builder("out")
        .add_copy("copy", "source")
        .add_reader("trigger", std::io::empty());
    // A deferred reader runs between source validation and copy dispatch.
    struct Swap(std::path::PathBuf);
    impl std::io::Read for Swap {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            std::fs::remove_file(&self.0)?;
            std::os::unix::fs::symlink("secret", &self.0)?;
            Ok(0)
        }
    }
    assert!(
        plan.add_reader("swap", Swap(temp.path().join("source")))
            .build()
            .is_err()
    );
    assert!(!temp.path().join("out/copy").exists());
    assert_eq!(fs.read("secret").unwrap(), b"hidden");
}

#[test]
fn link_validation_precedes_immediate_writes() {
    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    let plan = fs
        .tree_builder("out")
        .with_options(TreeOptions::new().with_max_path_bytes(6))
        .add_symlink("link", "abc")
        .add_writer("x", |_| panic!("budget must cover the link target"));
    assert!(plan.build().is_err());
    assert!(
        fs.tree_builder("out")
            .with_mode(TreeBuildMode::MergeSkip)
            .add_file("primary", b"x")
            .add_hard_link("alias", "primary")
            .build()
            .is_err()
    );
    assert!(!temp.path().join("out").exists());
}

#[test]
fn immediate_stream_respects_declared_private_parent_until_finalization() {
    use std::os::unix::fs::MetadataExt;
    use vnfs::directory::{Permissions, SetAttrs};
    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    let dir = temp.path().join("out/private");
    let plan = fs
        .tree_builder("out")
        .add_entry(
            TreeEntry::dir("private")
                .with_attrs(SetAttrs::new().permissions(Permissions::from_mode(0o750))),
        )
        .add_stream("private/data", &b"body"[..]);
    assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o077, 0);
    plan.build().unwrap();
    assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o777, 0o750);
}

#[test]
fn merge_link_conflicts_preserve_existing_referents() {
    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    fs.tree_builder("out")
        .add_file("name", b"old")
        .add_hard_link("saved", "name")
        .build()
        .unwrap();
    fs.tree_builder("out")
        .with_mode(TreeBuildMode::MergeSkip)
        .add_symlink("name", "missing")
        .build()
        .unwrap();
    assert_eq!(fs.read("out/name").unwrap(), b"old");
    fs.tree_builder("out")
        .with_mode(TreeBuildMode::MergeReplace)
        .add_symlink("name", "missing")
        .build()
        .unwrap();
    assert_eq!(
        std::fs::read_link(temp.path().join("out/name")).unwrap(),
        std::path::Path::new("missing")
    );
    assert_eq!(fs.read("out/saved").unwrap(), b"old");
}

#[test]
fn duplicate_destination_keeps_the_first_hard_link_target() {
    use std::os::unix::fs::MetadataExt;

    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    let results = fs
        .build_tree_each_with(
            "out",
            [
                TreeEntry::file("data", b"first"),
                TreeEntry::dir("data"),
                TreeEntry::hard_link("alias", "data"),
            ],
            TreeOptions::new().with_mode(TreeBuildMode::MergeStrict),
        )
        .unwrap();
    assert!(matches!(results.as_slice(), [Ok(()), Err(_), Ok(())]));
    let inode = |name| std::fs::metadata(temp.path().join(name)).unwrap().ino();
    assert_eq!(inode("out/data"), inode("out/alias"));
    assert_eq!(fs.read("out/alias").unwrap(), b"first");
}

#[test]
fn forward_hard_link_reports_primary_failure_without_linking_existing_data() {
    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    fs.mkdir("out").unwrap();
    fs.write("out/existing", b"original").unwrap();
    let err = fs
        .tree_builder("out")
        .add_hard_link("alias", "existing")
        .add_file("existing", b"replacement")
        .build()
        .unwrap_err();
    assert_eq!(err.cause().kind(), ErrorKind::AlreadyExists);
    assert!(!temp.path().join("out/alias").exists());
    assert_eq!(fs.read("out/existing").unwrap(), b"original");
}

#[test]
fn overwrite_updates_all_regular_sources_in_place() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let tmp = tempfile::tempdir().unwrap();
    let fs = Posix::new(tmp.path()).unwrap();
    let out = tmp.path().join("out");
    std::fs::create_dir(&out).unwrap();
    fs.write("source", b"copy").unwrap();
    let cases = ["file", "reader", "stream", "writer", "copy", "empty"];
    for name in cases {
        let p = out.join(name);
        std::fs::write(&p, b"longer than the new data").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
        std::fs::hard_link(&p, tmp.path().join(name)).unwrap();
    }
    fs.tree_builder("out")
        .with_mode(TreeBuildMode::MergeOverwrite)
        .add_file("file", b"file")
        .add_reader("reader", &b"reader"[..])
        .add_stream("stream", &b"stream"[..])
        .add_writer("writer", |file| file.write_all(b"writer"))
        .add_copy("copy", "source")
        .add_empty_file("empty")
        .add_copy("new", "source")
        .build()
        .unwrap();
    for name in cases {
        let prior = tmp.path().join(name);
        let m = out.join(name).metadata().unwrap();
        assert_eq!(m.ino(), prior.metadata().unwrap().ino());
        assert_eq!(m.mode() & 0o777, 0o640);
        assert_eq!(
            std::fs::read(prior).unwrap(),
            if name == "empty" {
                b""
            } else {
                name.as_bytes()
            }
        );
    }
    assert_eq!(fs.read("out/new").unwrap(), b"copy");
}

#[test]
fn overwrite_rejects_links_special_files_and_overlapping_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let fs = Posix::new(tmp.path()).unwrap();
    fs.build_tree(
        "out",
        [
            TreeEntry::file("data", b"protected"),
            TreeEntry::symlink("link", "data"),
            TreeEntry::dir("dir"),
        ],
    )
    .unwrap();
    let _socket = std::os::unix::net::UnixListener::bind(tmp.path().join("out/socket")).unwrap();
    let plan = || {
        fs.tree_builder("out")
            .with_mode(TreeBuildMode::MergeOverwrite)
    };
    for name in ["link", "socket", "dir"] {
        assert!(plan().add_file(name, b"wrong").build().is_err());
        assert!(plan().add_copy(name, "out/data").build().is_err());
    }
    assert!(
        plan()
            .add_file("data", b"wrong")
            .add_copy("other", "out/data")
            .build()
            .is_err()
    );
    assert!(plan().add_symlink("data", "other").build().is_err());
    assert_eq!(fs.read("out/data").unwrap(), b"protected");
}

#[test]
fn reused_sibling_directories_reject_links_and_files_without_blocking_peers() {
    let tmp = tempfile::tempdir().unwrap();
    let client = Posix::new(tmp.path()).unwrap();
    client
        .build_tree(
            "out",
            [
                TreeEntry::dir("left"),
                TreeEntry::dir("right"),
                TreeEntry::dir("protected"),
                TreeEntry::file("occupied", b"original"),
                TreeEntry::symlink("alias", "protected"),
            ],
        )
        .unwrap();
    let err = client
        .tree_builder("out")
        .with_mode(TreeBuildMode::MergeOverwrite)
        .add_file("left/a", b"left")
        .add_file("alias/a", b"wrong")
        .add_file("occupied/a", b"wrong")
        .add_file("fresh/a", b"fresh")
        .add_file("right/a", b"right")
        .build()
        .unwrap_err();
    assert_eq!(err.index(), Some(1));
    assert_eq!(err.cause().kind(), ErrorKind::NotADirectory);
    for name in ["left", "fresh", "right"] {
        assert_eq!(
            client.read(format!("out/{name}/a")).unwrap(),
            name.as_bytes()
        );
    }
    assert_eq!(client.read("out/occupied").unwrap(), b"original");
    assert!(client.list("out/protected").unwrap().is_empty());
}

#[test]
fn empty_each_merge_applies_root_metadata_and_checks_invalid_attributes() {
    use std::os::unix::fs::PermissionsExt;
    use vnfs::directory::{Permissions, SetAttrs};
    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    let root = temp.path().join("out");
    fs.build_tree_each_with("out", [], TreeOptions::new())
        .unwrap();
    assert!(!root.exists());
    let invalid = TreeOptions::new().with_root_attrs(SetAttrs::new().len(1));
    assert_eq!(
        fs.build_tree_each_with("out", [], invalid)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    assert!(!root.exists());
    for mode in [0o700, 0o750] {
        let options = TreeOptions::new()
            .with_root_attrs(SetAttrs::new().permissions(Permissions::from_mode(mode)));
        assert!(
            fs.build_tree_each_with("out", [], options)
                .unwrap()
                .is_empty()
        );
        assert_eq!(root.metadata().unwrap().permissions().mode() & 0o777, mode);
    }
}

#[test]
fn tree_copy_rejects_unbudgeted_virtual_contents() {
    let source = "/proc/version";
    if !std::path::Path::new(source).exists() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("tree");
    let fs = Posix::new("/").unwrap();
    fs.tree_builder(&root)
        .with_options(TreeOptions::new().with_max_bytes(0))
        .add_copy("version", source)
        .build()
        .unwrap_err();
    assert!(!root.join("version").exists());
    let dest = temp.path().join("ordinary");
    fs.copy(source, &dest).unwrap();
    assert_eq!(std::fs::read(dest).unwrap(), std::fs::read(source).unwrap());
}

#[test]
fn staged_copy_publishes_in_application_order_and_never_clobbers() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("src"), b"source").unwrap();
    let fs = Posix::new(root).unwrap();
    let mut stages = fs
        .vstage_copy(&[("src", "a"), ("src", "b"), ("src", "c"), ("src", "d")])
        .unwrap();
    assert!(!root.join("b").exists());
    stages.pop().unwrap().unwrap().discard().unwrap();
    drop(stages.pop());
    let b = stages.pop().unwrap().unwrap();
    assert_eq!(b.destination(), std::path::Path::new("b"));
    b.publish().unwrap();
    assert_eq!(std::fs::read(root.join("b")).unwrap(), b"source");
    std::fs::write(root.join("a"), b"concurrent").unwrap();
    let error = stages.pop().unwrap().unwrap().publish().unwrap_err();
    assert_eq!(error.cause().kind(), ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(root.join("a")).unwrap(), b"concurrent");
    assert_eq!(std::fs::read_dir(root).unwrap().count(), 3);
}

#[test]
fn staged_copy_rejects_aliases_and_retains_siblings_after_failure() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("src"), b"source").unwrap();
    let fs = Posix::new(root).unwrap();
    assert!(fs.vstage_copy(&[("src", "a"), ("src", "/a")]).is_err());
    assert!(fs.vstage_copy(&[("src", "a"), ("a", "b")]).is_err());
    assert!(fs.vstage_copy(&[("src", "a/")]).is_err());
    let mut stages = fs.vstage_copy(&[("missing", "a"), ("src", "b")]).unwrap();
    stages.pop().unwrap().unwrap().publish().unwrap();
    assert!(stages.pop().unwrap().is_err());
    assert_eq!(std::fs::read(root.join("b")).unwrap(), b"source");
    assert_eq!(std::fs::read_dir(root).unwrap().count(), 2);
}

#[test]
fn ambiguous_stage_publication_does_not_unlink_a_new_occupant() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("src"), b"source").unwrap();
    let fs = Posix::new(root).unwrap();
    let stage = fs
        .vstage_copy(&[("src", "dst")])
        .unwrap()
        .pop()
        .unwrap()
        .unwrap();
    let mut reused = None;
    let err = stage
        .publish_with(|temp, dest| {
            let temp = root.join(temp);
            std::fs::rename(&temp, root.join(dest)).unwrap();
            std::fs::write(&temp, b"other writer").unwrap();
            reused = Some(temp);
            Err(vnfs::error::OpError::unknown(
                ErrorKind::TimedOut.into(),
                None,
            ))
        })
        .unwrap_err();
    assert_eq!(err.state(), vnfs::error::FailureState::Unknown);
    assert_eq!(std::fs::read(reused.unwrap()).unwrap(), b"other writer");
    assert_eq!(std::fs::read(root.join("dst")).unwrap(), b"source");
}

#[test]
fn tree_import_defers_writes_and_preserves_empty_dirs_and_dangling_links() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("in/empty")).unwrap();
    std::fs::write(root.join("in/source"), b"source").unwrap();
    std::os::unix::fs::symlink("../missing", root.join("in/link")).unwrap();
    let fs = Posix::new(root).unwrap();
    let plan = fs
        .tree_builder("out")
        .add_tree("", "in")
        .add_file("extra", b"extra");
    plan.status().unwrap();
    assert!(!root.join("out").exists());
    plan.build().unwrap();
    assert!(root.join("out/empty").is_dir());
    assert_eq!(std::fs::read(root.join("out/source")).unwrap(), b"source");
    assert_eq!(
        std::fs::read_link(root.join("out/link")).unwrap(),
        std::path::Path::new("../missing")
    );
    assert_eq!(std::fs::read(root.join("out/extra")).unwrap(), b"extra");
}

#[test]
fn tree_import_filters_and_preserves_hard_links_across_roots() {
    use std::os::unix::fs::MetadataExt;
    use vnfs::directory::{Attributes, TreeImport, TreeImportOptions};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join("a")).unwrap();
    std::fs::create_dir(root.join("b")).unwrap();
    std::fs::write(root.join("a/keep"), b"data").unwrap();
    std::fs::write(root.join("a/skip"), b"skip").unwrap();
    std::fs::hard_link(root.join("a/keep"), root.join("b/other")).unwrap();
    let fs = Posix::new(root).unwrap();
    fs.tree_builder("out")
        .add_trees_with(
            &[("one", "a"), ("two", "b")],
            TreeImportOptions::new()
                .with_fields(Attributes::SIZE)
                .with_hard_links(true),
            |name, entry| {
                if entry.attrs().is_file() {
                    assert_eq!(entry.attrs().len(), Some(4));
                }
                Ok(if name.ends_with("skip") {
                    TreeImport::Skip
                } else {
                    TreeImport::Copy
                })
            },
        )
        .build()
        .unwrap();
    assert!(!root.join("out/one/skip").exists());
    let inode = |path| std::fs::metadata(root.join(path)).unwrap().ino();
    assert_eq!(inode("out/one/keep"), inode("out/two/other"));
    assert_ne!(inode("out/one/keep"), inode("a/keep"));
}

#[test]
fn tree_import_refuses_overlaps_and_bad_inputs_before_build() {
    use vnfs::directory::{TreeImport, TreeImportOptions};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("in/empty")).unwrap();
    std::fs::write(root.join("in/source"), b"source").unwrap();
    std::os::unix::fs::symlink("in", root.join("link")).unwrap();
    let fs = Posix::new(root).unwrap();
    for plan in [
        fs.tree_builder("out").add_tree("nested", "link"),
        fs.tree_builder("out").add_tree("nested", "in/source"),
        fs.tree_builder("out").add_tree("../invalid", "in"),
        fs.tree_builder("in/sub").add_tree("", "in"),
        fs.tree_builder("out")
            .with_options(TreeOptions::new().with_max_entries(1))
            .add_tree("nested", "in"),
        fs.tree_builder("out").add_trees_with(
            &[("a", "in"), ("b", "out/a/sub")],
            TreeImportOptions::default(),
            |_, _| Ok(TreeImport::Copy),
        ),
        fs.tree_builder("out").add_trees_with(
            &[("a", "in")],
            TreeImportOptions::default(),
            |_, _| Err(ErrorKind::Unsupported.into()),
        ),
    ] {
        assert!(plan.status().is_err());
        assert!(plan.build().is_err());
        assert!(!root.join("out").exists());
        assert!(!root.join("in/sub").exists());
    }
}

#[test]
fn empty_import_locks_build_mode_and_options_before_destructive_changes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("out/src")).unwrap();
    let fs = Posix::new(root).unwrap();
    let plan = fs.tree_builder("out").add_tree("dst", "out/src");
    plan.status().unwrap();
    assert!(plan.with_mode(TreeBuildMode::Replace).build().is_err());
    assert!(root.join("out/src").is_dir());
    assert!(!root.join("out/dst").exists());

    let empty = fs.tree_builder("other").add_tree("", "out/src");
    empty.status().unwrap();
    assert!(empty.with_options(TreeOptions::new()).build().is_err());
    assert!(!root.join("other").exists());
}

#[test]
fn batch_publication_is_exclusive_and_respects_staging_namespaces() {
    let left = tempfile::tempdir().unwrap();
    let right = tempfile::tempdir().unwrap();
    let mut copies = Vec::new();
    for (root, data) in [(left.path(), "left"), (right.path(), "right")] {
        std::fs::write(root.join("source"), data).unwrap();
        let fs = Posix::new(root).unwrap();
        copies.extend(
            fs.vstage_copy(&[("source", "a"), ("source", "b")])
                .unwrap()
                .into_iter()
                .map(Result::unwrap),
        );
    }
    std::fs::write(left.path().join("b"), "winner").unwrap();
    let results = vnfs::files::StagedCopy::publish_all(copies);
    assert!(
        matches!(&results[..],[Ok(()),Err(e),Ok(()),Ok(())] if e.cause().kind()==ErrorKind::AlreadyExists)
    );
    assert_eq!(std::fs::read(left.path().join("a")).unwrap(), b"left");
    assert_eq!(std::fs::read(left.path().join("b")).unwrap(), b"winner");
    assert_eq!(std::fs::read(right.path().join("b")).unwrap(), b"right");
    assert_eq!(std::fs::read_dir(left.path()).unwrap().count(), 3);
}
