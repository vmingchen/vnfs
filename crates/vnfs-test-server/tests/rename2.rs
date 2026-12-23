//! Exercise the real client, XDR codec, session and server on a private loopback export.
use std::{
    fs,
    io::{BufRead, BufReader, ErrorKind},
    path::PathBuf,
    process::{Child, Command, Stdio},
};
use vfsi_nfs::{
    FsClient, NfsVecFs, ScalarExt, Vfsi, VfsiExt,
    api::{Capabilities, RenameMode, TreeBuildMode},
};

struct Server {
    child: Child,
    path: PathBuf,
    host: String,
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.path);
    }
}
impl Server {
    fn start(args: &[&str]) -> Self {
        let path = std::env::temp_dir().join(format!(
            "vnfs-rename2-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&path).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_vnfs-test-server"))
            .args(args)
            .arg(&path)
            .arg("127.0.0.1:0")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut server = Self {
            child,
            path,
            host: String::new(),
        };
        let mut line = String::new();
        BufReader::new(server.child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        server.host = line.trim().strip_prefix("LISTEN ").unwrap().to_owned();
        server
    }
    fn client(&self) -> FsClient<NfsVecFs> {
        FsClient::new(
            NfsVecFs::builder(&self.host)
                .experimental_rename2(true)
                .connect()
                .unwrap(),
        )
    }
}

#[test]
fn explicit_opt_in_on_both_peers() {
    let server = Server::start(&["--rw"]);
    assert_eq!(
        NfsVecFs::builder(&server.host)
            .experimental_rename2(true)
            .connect()
            .err()
            .unwrap()
            .kind(),
        ErrorKind::Unsupported
    );
    let server = Server::start(&["--rw", "--rename2"]);
    assert_eq!(
        NfsVecFs::builder(&server.host)
            .minor_version(Some(1))
            .experimental_rename2(true)
            .connect()
            .err()
            .unwrap()
            .kind(),
        ErrorKind::Unsupported
    );
    let standard = FsClient::new(NfsVecFs::builder(&server.host).connect().unwrap());
    assert!(
        !standard
            .capabilities()
            .unwrap()
            .contains(Capabilities::RENAME_EXCHANGE)
    );
    standard.write("data", b"original").unwrap();
    assert_eq!(
        standard
            .rename_with("data", "new", RenameMode::NoReplace)
            .unwrap_err()
            .kind(),
        ErrorKind::Unsupported
    );
    standard.rename("data", "ordinary").unwrap();
    assert_eq!(standard.read("ordinary").unwrap(), b"original");
}

#[test]
fn read_only_probe_does_not_grant_write_access() {
    let server = Server::start(&["--rename2"]);
    fs::write(server.path.join("original"), b"data").unwrap();
    let client = server.client();
    let error = client
        .rename_with("original", "new", RenameMode::NoReplace)
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::ReadOnlyFilesystem);
    assert_eq!(fs::read(server.path.join("original")).unwrap(), b"data");
    assert!(!server.path.join("new").exists());
}

#[test]
fn exchange_noreplace_and_guarded_rename() {
    let server = Server::start(&["--rw", "--rename2"]);
    let fs = server.client();
    fs.vwrite(&[("a", b"A"), ("b", b"B"), ("c", b"C")]).unwrap();
    let guard = fs.rename_guard("b").unwrap();
    assert!(!guard.is_dir());
    assert_eq!(
        fs.rename_with("a", "missing", RenameMode::ReplaceIf(&guard))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    let results = fs
        .vrename_each(&[("a", "b"), ("c", "d")], RenameMode::NoReplace)
        .unwrap();
    assert_eq!(
        results[0].as_ref().unwrap_err().cause().kind(),
        ErrorKind::AlreadyExists
    );
    assert!(results[1].is_ok());
    fs.rename_with("a", "b", RenameMode::ExchangeIf(&guard))
        .unwrap();
    assert_eq!(fs.read("a").unwrap(), b"B");
    assert_eq!(fs.read("b").unwrap(), b"A");
    let err = fs
        .rename_with("d", "b", RenameMode::ReplaceIf(&guard))
        .unwrap_err();
    assert_eq!(
        vfsi_nfs::native_status(&err),
        Some(vfsi_nfs::api::StatusCode::Nfs(
            nfsv41_sys::nfsstat4_NFS4ERR_NOT_SAME
        ))
    );
    assert_eq!(fs.read("b").unwrap(), b"A");
    fs.rename_with("d", "a", RenameMode::ReplaceIf(&guard))
        .unwrap();
    assert_eq!(fs.read("a").unwrap(), b"C");
    fs.rename_with("a", "b", RenameMode::Exchange).unwrap();
    assert_eq!(fs.read("a").unwrap(), b"A");
    assert_eq!(
        fs.rename_with("a", "absent", RenameMode::Exchange)
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
}

#[test]
fn tree_publication_preserves_a_concurrent_winner() {
    let server = Server::start(&["--rw", "--rename2"]);
    let fs = server.client();
    let other = server.client();
    let publish = |mode| fs.tree_builder("live").with_mode(mode);
    publish(TreeBuildMode::Atomic)
        .add_file("dir/a", b"original")
        .build()
        .unwrap();
    assert!(
        publish(TreeBuildMode::Atomic)
            .add_file("b", b"ignored")
            .build()
            .is_err()
    );
    publish(TreeBuildMode::Replace)
        .add_file("dir/b", b"replacement")
        .build()
        .unwrap();
    assert_eq!(fs.read("live/dir/b").unwrap(), b"replacement");
    let plan = publish(TreeBuildMode::Replace).add_stream("data", &b"loser"[..]);
    plan.status().unwrap();
    other.rename("live", "previous").unwrap();
    other
        .tree_builder("live")
        .with_mode(TreeBuildMode::Fresh)
        .add_file("winner", b"keep")
        .build()
        .unwrap();
    let error = plan.build().unwrap_err();
    assert_eq!(
        vfsi_nfs::native_status(error.cause()),
        Some(vfsi_nfs::api::StatusCode::Nfs(
            nfsv41_sys::nfsstat4_NFS4ERR_NOT_SAME
        ))
    );
    assert_eq!(fs.read("live/winner").unwrap(), b"keep");
    assert_eq!(fs.read("previous/dir/b").unwrap(), b"replacement");
    assert_eq!(fs::read_dir(&server.path).unwrap().count(), 2);
}

#[test]
fn publish_without_links_and_race_a_missing_root() {
    let server = Server::start(&["--rw", "--rename2", "--no-link-support"]);
    let fs = server.client();
    fs.tree_builder("merged")
        .add_file("item", b"first")
        .build()
        .unwrap();
    fs.tree_builder("merged")
        .with_mode(TreeBuildMode::MergeSkip)
        .add_file("item", b"second")
        .add_file("new", b"added")
        .build()
        .unwrap();
    assert_eq!(fs.read("merged/item").unwrap(), b"first");
    assert_eq!(fs.read("merged/new").unwrap(), b"added");
    let other = server.client();
    for mode in [TreeBuildMode::Atomic, TreeBuildMode::Replace] {
        let root = format!("missing-{mode:?}");
        let plan = fs
            .tree_builder(&root)
            .with_mode(mode)
            .add_stream("data", &b"loser"[..]);
        plan.status().unwrap();
        other.write(&root, b"winner").unwrap();
        assert_eq!(
            plan.build().unwrap_err().cause().kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(fs.read(&root).unwrap(), b"winner");
    }
    assert_eq!(fs::read_dir(&server.path).unwrap().count(), 3);
}

#[test]
fn follow_parent_symlinks_but_compare_the_final_link_itself() {
    let server = Server::start(&["--rw", "--rename2"]);
    let fs = server.client();
    fs.tree_builder("tree")
        .with_mode(TreeBuildMode::Fresh)
        .add_file("dir/a", b"A")
        .add_file("dir/b", b"B")
        .add_symlink("dir/link", "b")
        .add_symlink("alias", "dir")
        .build()
        .unwrap();
    let target = fs.rename_guard("tree/dir/b").unwrap();
    let link = fs.rename_guard("tree/alias/link").unwrap();
    assert_ne!(link, target);
    let rename = |mode| fs.rename_with("tree/dir/a", "tree/alias/link", mode);
    assert_eq!(
        rename(RenameMode::NoReplace).unwrap_err().kind(),
        ErrorKind::AlreadyExists
    );
    assert!(rename(RenameMode::ReplaceIf(&target)).is_err());
    rename(RenameMode::ReplaceIf(&link)).unwrap();
    assert_eq!(fs.read("tree/dir/link").unwrap(), b"A");
    assert_eq!(fs.read("tree/dir/b").unwrap(), b"B");
}

#[test]
fn exchange_across_directories_checks_slashes_on_each_entry() {
    let server = Server::start(&["--rw", "--rename2"]);
    let fs = server.client();
    fs.tree_builder("root")
        .with_mode(TreeBuildMode::Fresh)
        .add_file("left/file", b"first")
        .add_file("right/dir/child", b"second")
        .build()
        .unwrap();
    let guard = fs.rename_guard("root/right/dir").unwrap();
    assert_eq!(
        fs.rename_with("root/right/dir", "root/left/file/", RenameMode::Exchange)
            .unwrap_err()
            .kind(),
        ErrorKind::NotADirectory
    );
    fs.rename_with(
        "root/left/file",
        "root/right/dir/",
        RenameMode::ExchangeIf(&guard),
    )
    .unwrap();
    assert_eq!(fs.read("root/left/file/child").unwrap(), b"second");
    assert_eq!(fs.read("root/right/dir").unwrap(), b"first");
}

#[test]
fn lost_exchange_reply_preserves_both_trees_for_inspection() {
    let server = Server::start(&["--rw", "--rename2", "--drop-reply-on", "RENAME2:1"]);
    let fs = FsClient::new(
        NfsVecFs::builder(&server.host)
            .request_timeout(std::time::Duration::from_secs(1))
            .experimental_rename2(true)
            .connect()
            .unwrap(),
    );
    fs.tree_builder("live")
        .with_mode(TreeBuildMode::Fresh)
        .add_file("data", b"old")
        .build()
        .unwrap();
    let error = fs
        .tree_builder("live")
        .with_mode(TreeBuildMode::Replace)
        .add_file("data", b"new")
        .build()
        .unwrap_err();
    assert!(
        vfsi_nfs::transport_kind(error.cause()).is_some(),
        "{error:?}"
    );
    let mut entries = fs::read_dir(&server.path)
        .unwrap()
        .map(|e| e.unwrap().path());
    let live = server.path.join("live");
    assert_eq!(fs::read(live.join("data")).unwrap(), b"new");
    let displaced = entries.find(|p| *p != live).unwrap();
    assert_eq!(fs::read(displaced.join("data")).unwrap(), b"old");
}
