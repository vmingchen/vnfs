#![cfg(windows)]
mod support;
use vfsi_ioring::{Options, rooted_client};
use vfsi_sync::test_support;

#[test]
fn exclusive_create_ioring() {
    let root = support::tempdir().unwrap();
    let (client, _) = rooted_client(root.path(), Options::default()).unwrap();
    test_support::exclusive_create_shortcuts(&client);
}

#[test]
fn shared_backend_contracts_run_through_the_ring() {
    let root = support::tempdir().unwrap();
    let (client, stats) = rooted_client(root.path(), Options::default()).unwrap();
    let mut backend = client.into_inner().unwrap();
    test_support::run_suite(&mut backend, "/suite");
    test_support::raw_file_path_intent(&mut backend, std::path::Path::new("/"));
    test_support::read_vector_outcomes(&mut backend, std::path::Path::new("/reads"));
    let counts = stats.snapshot();
    assert!(counts.submissions > 0);
    assert_eq!(counts.submissions, counts.completions);
    assert_eq!(counts.poisoned_executors, 0);
}

#[test]
fn public_outcomes_are_isolated_across_clients() {
    let root = support::tempdir().unwrap();
    let (client, _) = rooted_client(root.path(), Options::default()).unwrap();
    let (other, _) = rooted_client(root.path(), Options::default()).unwrap();
    for name in ["reads", "writes", "close", "sync"] {
        std::fs::create_dir(root.path().join(name)).unwrap();
    }
    test_support::public_read_outcomes(&client, &other, "/reads");
    test_support::public_write_outcomes(
        &client,
        &other,
        "/writes",
        vfsi_sync::FailureState::Failed,
    );
    test_support::public_close_outcomes(&client, &other, "/close");
    test_support::public_sync_outcomes(&client, &other, "/sync");
    test_support::run_pruning_suite(&client, &other, "/prune", true);
}

#[test]
fn create_tree_mode_mixed_ring_outcomes() {
    use vfsi_sync::{TreeCreateMode, TreeEntry, TreeOptions, VfsiExt};
    let temp = support::tempdir().unwrap();
    let (client, _) = rooted_client(temp.path(), Options::default()).unwrap();
    client
        .create_tree(
            "out",
            [TreeEntry::dir("dir"), TreeEntry::file("old", b"long")],
        )
        .unwrap();
    let results = client
        .create_tree_each_with(
            "out",
            [
                TreeEntry::file("dir", b"bad"),
                TreeEntry::file("old", b"x"),
                TreeEntry::file("new", b"y"),
            ],
            TreeOptions::new().with_mode(TreeCreateMode::MergeOverwrite),
        )
        .unwrap();
    assert!(results[0].is_err());
    assert!(results[1..].iter().all(Result::is_ok));
    assert_eq!(std::fs::read(temp.path().join("out/old")).unwrap(), b"x");
    assert_eq!(std::fs::read(temp.path().join("out/new")).unwrap(), b"y");
}

#[test]
fn create_tree_and_stream_through_ring() {
    use vfsi_sync::{TreeEntry, TreeOptions, VfsiExt};
    let root = support::tempdir().unwrap();
    let (client, stats) = rooted_client(root.path(), Options::default()).unwrap();
    client
        .create_tree(
            "out",
            [
                TreeEntry::file("a/x", b"one"),
                TreeEntry::file("b/y", b"two"),
            ],
        )
        .unwrap();
    let mut writer = client.tree_writer("out", TreeOptions::new()).unwrap();
    let mut file = writer.create_file("a/z").unwrap();
    std::io::copy(&mut &b"stream"[..], &mut file).unwrap();
    file.finish().unwrap();
    writer.finish().unwrap();
    for (path, data) in [("a/x", "one"), ("b/y", "two"), ("a/z", "stream")] {
        assert_eq!(
            std::fs::read_to_string(root.path().join("out").join(path)).unwrap(),
            data
        );
    }
    let counts = stats.snapshot();
    assert!(counts.submissions > 0);
    assert_eq!(counts.submissions, counts.completions);
}

#[test]
fn create_tree_unified_ring() {
    let root = support::tempdir().unwrap();
    let (client, _) = rooted_client(root.path(), Options::default()).unwrap();
    test_support::public_tree_sources(&client);
}

#[test]
fn create_tree_atomic_ring() {
    let tmp = support::tempdir().unwrap();
    let (client, _) = rooted_client(tmp.path(), Options::default()).unwrap();
    test_support::public_atomic_trees(&client);
}

#[test]
fn create_tree_retry_ring() {
    let tmp = support::tempdir().unwrap();
    let (client, _) = rooted_client(tmp.path(), Options::default()).unwrap();
    test_support::public_tree_retries(&client);
}
