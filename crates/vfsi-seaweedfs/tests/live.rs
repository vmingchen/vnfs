#![cfg(target_os = "linux")]
use std::io::ErrorKind;
use vfsi_seaweedfs::{ScalarExt, SeaweedFs, VfsiExt, api::*};
type Result = std::result::Result<(), Box<dyn std::error::Error>>;
fn fixture(case: &str) -> (vfsi_seaweedfs::Client, String) {
    let address = std::env::var("VFSI_SEAWEEDFS")
        .expect("set VFSI_SEAWEEDFS to a disposable filer gRPC endpoint");
    let fs = SeaweedFs::connect(address).unwrap();
    let path = format!("/vfsi-{case}-{}", std::process::id());
    fs.mkdir(&path).unwrap();
    (fs, path)
}
#[test]
#[ignore = "requires a live filer"]
fn read_only_clients_reject_mutations_and_allow_mixed_reads() -> Result {
    use vfsi_seaweedfs::Vfsi;
    let (admin, root) = fixture("read-only");
    let source = format!("{root}/source");
    admin.write(&source, b"original")?;
    let reader = SeaweedFs::builder(std::env::var("VFSI_SEAWEEDFS")?)
        .root(&root)
        .read_only()
        .cache(1 << 20, std::time::Duration::from_secs(30))
        .connect()?;
    assert_eq!(reader.read("source")?, b"original");
    assert_eq!(reader.attrs("source")?.len(), Some(8));
    let mut opened = reader
        .vopen_ops_each(&[
            OpenOp::new("source", OpenFlags::WRITE | OpenFlags::TRUNCATE),
            OpenOp::new("source", OpenFlags::READ),
            OpenOp::new("created", OpenFlags::WRITE | OpenFlags::CREATE),
        ])?
        .into_iter();
    assert_eq!(
        opened.next().unwrap().err().unwrap().cause().kind(),
        ErrorKind::ReadOnlyFilesystem
    );
    let file = opened.next().unwrap().map_err(|e| e.into_cause())?;
    assert_eq!(
        opened.next().unwrap().err().unwrap().cause().kind(),
        ErrorKind::ReadOnlyFilesystem
    );
    let mut ranges = reader.vread_ops([ReadOp::range(&file, 2, 4)], Default::default())?;
    assert_eq!(ranges.pop().unwrap().into_data().unwrap(), b"igin");
    assert!(
        reader
            .vwrite_ops([WriteOp::at(&file, 0, b"x")], Default::default())
            .is_err()
    );
    reader.vclose([file])?;
    assert!(reader.hard_link("source", "alias").is_err());
    assert!(reader.touch("source").is_err());
    assert!(reader.truncate("source", 0).is_err());
    assert!(
        reader
            .chmod("source", Permissions::from_mode(0o600))
            .is_err()
    );
    assert!(reader.replace("source", b"changed").is_err());
    for mode in [
        TreeBuildMode::MergeStrict,
        TreeBuildMode::MergeReplace,
        TreeBuildMode::MergeSkip,
        TreeBuildMode::MergeOverwrite,
        TreeBuildMode::Fresh,
        TreeBuildMode::Atomic,
        TreeBuildMode::Replace,
    ] {
        assert!(
            reader
                .tree_builder("new-root")
                .with_mode(mode)
                .add_file("new", b"data")
                .build()
                .is_err()
        );
    }
    assert!(reader.clone().write("source", b"overwrite").is_err());
    assert!(reader.symlink("source", "link").is_err());
    assert!(reader.mkdir("new").is_err());
    assert!(reader.copy("source", "copy").is_err());
    assert!(reader.rename("source", "new").is_err());
    assert!(reader.remove("source").is_err());
    assert!(reader.remove_tree("/").is_err());
    assert_eq!(admin.read(&source)?, b"original");
    assert_eq!(admin.list(&root)?.len(), 1);
    admin.remove_tree(root)?;
    Ok(())
}
#[test]
#[ignore = "requires a live filer"]
fn ordered_batches_and_handles() -> Result {
    let (fs, root) = fixture("io");
    let paths = ["a", "empty", "b"].map(|n| format!("{root}/{n}"));
    let [a, empty, b] = &paths;
    fs.vwrite(&[(a, "hello"), (empty, ""), (b, "world")])?;
    let got = fs.vread(&paths)?;
    assert_eq!(got, [b"hello".to_vec(), vec![], b"world".to_vec()]);
    let attrs = fs.vattrs(&paths)?;
    assert_eq!(attrs[0].len(), Some(5));
    let missing = format!("{root}/missing");
    let mixed = fs.vread_each(&[b, &missing, a, b])?;
    assert_eq!(
        mixed[1].as_ref().unwrap_err().cause().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(mixed[3].as_ref().unwrap(), b"world");
    assert!(fs.vread(&["../escape"]).is_err());
    let files = fs.vopen_with(&[a], OpenOptions::new().with_read(true).with_write(true))?;
    let moved = format!("{root}/moved");
    fs.rename(a, &moved)?;
    fs.vwrite_ops([WriteOp::at(&files[0], 1, b"i")], Default::default())?;
    let mut range = fs.vread_ops([ReadOp::range(&files[0], 1, 3)], Default::default())?;
    assert_eq!(range.pop().unwrap().into_data().unwrap(), b"ill");
    fs.vclose(files)?;
    assert_eq!(fs.read(&moved)?, b"hillo");
    assert!(fs.rename_with(&moved, b, RenameMode::NoReplace).is_err());
    assert_eq!(fs.read(b)?, b"world");
    fs.remove_tree(root)?;
    Ok(())
}
#[test]
#[ignore = "requires a live filer"]
fn rename_does_not_rebind_a_replaced_empty_file() -> Result {
    let (fs, root) = fixture("rebind");
    let a = format!("{root}/a");
    let b = format!("{root}/b");
    fs.write(&a, b"")?;
    let handles = fs.vopen_with(&[&a], OpenOptions::new().with_write(true))?;
    let other = SeaweedFs::connect(std::env::var("VFSI_SEAWEEDFS")?)?;
    other.remove(&a)?;
    other.write(&a, b"")?;
    fs.rename(&a, &b)?;
    assert!(
        fs.vwrite_ops([WriteOp::at(&handles[0], 0, b"x")], Default::default())
            .is_err()
    );
    fs.vclose(handles)?;
    assert!(fs.read(&b)?.is_empty());
    fs.remove_tree(root)?;
    Ok(())
}
#[test]
#[ignore = "requires a live filer"]
fn extent_copy_drops_the_old_tail_and_keeps_the_prefix() -> Result {
    use vfsi_sync::{ExtentPair, backend::VectorBackend};
    let (fs, root) = fixture("extent");
    let src = format!("{root}/src");
    let dst = format!("{root}/dst");
    fs.write(&src, b"abc")?;
    fs.write(&dst, b"0123456789")?;
    let mut backend = fs.into_inner().ok().unwrap();
    let pair = ExtentPair::new(&src, 1, &dst, 3, Some(4));
    backend
        .vcopy_data_impl(&[pair])?
        .pop()
        .unwrap()
        .map_err(|e| e.into_cause())?;
    let fs = SeaweedFs::connect(std::env::var("VFSI_SEAWEEDFS")?)?;
    assert_eq!(fs.read(&dst)?, b"012bc");
    fs.remove_tree(root)?;
    Ok(())
}
#[test]
#[ignore = "requires a live filer"]
fn tree_copy_and_paging() -> Result {
    let (_, root) = fixture("tree");
    let fs = SeaweedFs::builder(std::env::var("VFSI_SEAWEEDFS")?)
        .root(root.clone())
        .connect()?;
    fs.write("src", b"copied")?;
    fs.tree_builder("report")
        .add_directory("empty")
        .add_file("docs/title", b"hello")
        .add_copy("docs/copied", "src")
        .add_stream("stream", &b"abc"[..])
        .build()?;
    assert_eq!(fs.read("report/docs/copied")?, b"copied");
    assert_eq!(fs.read("/report/stream")?, b"abc");
    assert_eq!(fs.tree("report")?.len(), 3);
    let dirs = fs.vlist_with(
        &["report/docs", "report"],
        ListDirOptions::new().with_page_size(std::num::NonZeroUsize::MIN),
    )?;
    assert_eq!(dirs[0].entries.len(), 2);
    assert_eq!(dirs[1].entries.len(), 3);
    fs.copy("src", "copy")?;
    assert_eq!(fs.read("copy")?, b"copied");
    assert!(
        fs.tree_builder("report")
            .add_file("stream", b"x")
            .build()
            .is_err()
    );
    fs.tree_builder("report")
        .with_mode(TreeBuildMode::MergeSkip)
        .add_file("stream", b"x")
        .build()?;
    assert_eq!(fs.read("report/stream")?, b"abc");
    fs.tree_builder("report")
        .with_mode(TreeBuildMode::MergeReplace)
        .add_file("stream", b"new")
        .build()?;
    assert_eq!(fs.read("report/stream")?, b"new");
    assert!(fs.remove_tree("/").is_err());
    SeaweedFs::connect(std::env::var("VFSI_SEAWEEDFS")?)?.remove_tree(root)?;
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn ranges_and_concurrent_replacement() -> Result {
    let (fs, root) = fixture("chunks");
    let path = format!("{root}/data");
    let n = 4 << 20;
    let data: Vec<_> = (0..n + 25).map(|i| (i + i / n) as u8).collect();
    fs.write(&path, &data)?;
    assert_eq!(fs.read(&path)?, data);
    assert!(
        fs.vread_with(
            &[&path],
            ReadOptions::new().with_max_total_bytes(std::num::NonZeroUsize::MIN)
        )
        .is_err()
    );
    assert!(fs.remove(format!("{path}/.")).is_err());
    assert!(fs.remove(format!("{path}/")).is_err());
    let files = fs.vopen_with(
        &[&path],
        OpenOptions::new().with_read(true).with_write(true),
    )?;
    let mut ranges = fs.vread_ops(
        [
            ReadOp::range(&files[0], n as u64 - 100_000, 200_000),
            ReadOp::range(&files[0], n as u64 - 3, 10),
            ReadOp::range(&files[0], n as u64 + 21, 10),
        ],
        Default::default(),
    )?;
    assert_eq!(ranges.pop().unwrap().into_data().unwrap(), data[n + 21..]);
    assert_eq!(
        ranges.pop().unwrap().into_data().unwrap(),
        data[n - 3..n + 7]
    );
    assert_eq!(
        ranges.pop().unwrap().into_data().unwrap(),
        data[n - 100_000..]
    );
    let other = SeaweedFs::connect(std::env::var("VFSI_SEAWEEDFS")?)?;
    other.write(&path, b"replacement")?;
    assert!(
        fs.vwrite_ops([WriteOp::at(&files[0], 0, b"x")], Default::default())
            .is_err()
    );
    fs.vclose(files)?;
    assert_eq!(fs.read(&path)?, b"replacement");
    for (name, mode) in [
        ("fresh", TreeBuildMode::Fresh),
        ("atomic", TreeBuildMode::Atomic),
    ] {
        fs.tree_builder(format!("{root}/{name}"))
            .with_mode(mode)
            .add_file("a/b", b"file")
            .build()?;
        assert_eq!(fs.read(format!("{root}/{name}/a/b"))?, b"file");
    }
    fs.remove_tree(root)?;
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn cached_reads_and_namespace_changes() -> Result {
    use std::time::Duration;
    let (other, root) = fixture("cache");
    let fs = SeaweedFs::builder(std::env::var("VFSI_SEAWEEDFS")?)
        .root(&root)
        .cache(1 << 20, Duration::from_secs(60))
        .connect()?;
    fs.write("a", b"old")?;
    assert_eq!(fs.read("a")?, b"old");
    assert_eq!(fs.list(".")?.len(), 1);
    other.write(format!("{root}/a"), b"external")?;
    other.write(format!("{root}/b"), b"sibling")?;
    let mixed = fs.vread_each(&["a", "missing", "b", "/a"])?;
    assert_eq!(mixed[0].as_ref().unwrap(), b"old");
    assert_eq!(
        mixed[1].as_ref().unwrap_err().cause().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(mixed[2].as_ref().unwrap(), b"sibling");
    assert_eq!(mixed[3].as_ref().unwrap(), b"old");
    assert_eq!(fs.attrs("a")?.len(), Some(3));
    assert_eq!(fs.list(".")?.len(), 1);
    assert!(
        fs.vread_with(
            &["a"],
            ReadOptions::new().with_max_total_bytes(std::num::NonZeroUsize::MIN)
        )
        .is_err()
    );
    let opened = fs.open("a")?;
    let mut result = fs.vread_ops([ReadOp::range(&opened, 0, 20)], Default::default())?;
    assert_eq!(result.pop().unwrap().into_data().unwrap(), b"external");
    fs.vclose([opened])?;
    fs.clone().write("a", b"new")?;
    assert_eq!(fs.read("a")?, b"new");
    assert_eq!(fs.list(".")?.len(), 2);
    fs.rename("a", "renamed")?;
    assert!(fs.read("a").is_err());
    assert_eq!(fs.read("renamed")?, b"new");
    fs.remove("renamed")?;
    assert!(fs.read("renamed").is_err());
    fs.mkdir("dir")?;
    assert!(fs.list("dir")?.is_empty());
    other.write(format!("{root}/dir/extra"), b"late")?;
    fs.remove_tree("dir")?;
    assert!(other.attrs(format!("{root}/dir")).is_err());
    other.remove_tree(root)?;
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn cursor_crosses_filer_page() -> Result {
    let (fs, root) = fixture("pages");
    let names: Vec<_> = (0..1031).map(|i| format!("{root}/f{i:04}")).collect();
    fs.vwrite(&names.iter().map(|p| (p, b"")).collect::<Vec<_>>())?;
    let attrs = fs.vattrs(&names)?;
    assert_eq!(attrs.len(), names.len());
    assert!(attrs.iter().all(|a| a.len() == Some(0)));
    let mut mixed = names.clone();
    for i in [0, 255, 256, 511, 512, 1023, 1024] {
        mixed[i].push_str("-missing");
    }
    mixed.insert(10, "../escape".to_string());
    let result = fs.vread_each(&mixed)?;
    assert_eq!(result.len(), mixed.len());
    for (path, r) in mixed.iter().zip(result) {
        if path.ends_with("-missing") {
            assert_eq!(r.unwrap_err().cause().kind(), ErrorKind::NotFound);
        } else if path == "../escape" {
            assert!(r.is_err());
        } else {
            assert!(r.unwrap().is_empty());
        }
    }
    for n in [1, 7, 128, 256] {
        let rows = fs.list_with(
            &root,
            ListDirOptions::new().with_page_size(std::num::NonZeroUsize::new(n).unwrap()),
        )?;
        assert_eq!(rows.len(), names.len());
        for (row, name) in rows.iter().zip(&names) {
            assert_eq!(row.path(), std::path::Path::new(name));
        }
    }
    fs.remove_tree(root)?;
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn sibling_metadata_and_directory_errors() -> Result {
    let (fs, root) = fixture("siblings");
    let names: Vec<_> = (0..20).map(|i| format!("{root}/f{i:03}")).collect();
    let data: Vec<_> = (0..20).map(|i| vec![i as u8; i + 1]).collect();
    fs.vwrite(&names.iter().zip(&data).collect::<Vec<_>>())?;
    for indexes in [
        (4..16).collect::<Vec<_>>(),
        (0..20).step_by(2).collect(),
        vec![1, 1, 4, 3, 5, 8, 7, 19],
    ] {
        let paths = indexes.iter().map(|&i| &names[i]).collect::<Vec<_>>();
        let attrs = fs.vattrs(&paths)?;
        for (attr, i) in attrs.iter().zip(indexes) {
            assert_eq!(attr.len(), Some(i as u64 + 1));
        }
    }
    let mut mixed = names.clone();
    mixed[7] = format!("{root}/f007-missing");
    let attrs = fs.vattrs_each(&mixed, Default::default())?;
    assert_eq!(
        attrs[7].as_ref().unwrap_err().cause().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(attrs[8].as_ref().unwrap().len(), Some(9));
    assert_eq!(fs.attrs(&mixed[7]).unwrap_err().kind(), ErrorKind::NotFound);
    assert_eq!(fs.attrs(&names[7])?.len(), Some(8));
    assert_eq!(fs.list(&mixed[7]).unwrap_err().kind(), ErrorKind::NotFound);
    assert_eq!(
        fs.list(&names[0]).unwrap_err().kind(),
        ErrorKind::NotADirectory
    );
    fs.mkdir(format!("{root}/empty"))?;
    assert!(fs.list(format!("{root}/empty"))?.is_empty());
    fs.remove_tree(root)?;
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn mixed_size_reads_across_threads() -> Result {
    let (fs, root) = fixture("handoff");
    let small = format!("{root}/small");
    let large = format!("{root}/large");
    let bytes = vec![42; 1 << 20];
    fs.write(&small, b"first")?;
    fs.write(&large, &bytes)?;
    assert_eq!(fs.read(&small)?, b"first");
    let other = fs.clone();
    let paths = [&small, &large, &small];
    std::thread::scope(|s| {
        s.spawn(|| {
            assert_eq!(
                other.vread(&paths).unwrap(),
                [b"first".to_vec(), bytes.clone(), b"first".to_vec()]
            )
        })
        .join()
        .unwrap();
    });
    fs.write(&small, b"last")?;
    assert_eq!(fs.read(&small)?, b"last");
    assert_eq!(fs.read(&large)?, bytes);
    fs.remove_tree(root)?;
    tokio::runtime::Builder::new_current_thread()
        .build()?
        .block_on(async move {
            assert!(fs.read("missing").is_err());
            drop(other);
            drop(fs);
        });
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn failover_after_primary_connection_loss() -> Result {
    failover(false)?;
    failover(true)
}

fn failover(during_listing: bool) -> Result {
    use std::{
        io::{Read, Write},
        net::{Shutdown, TcpListener, TcpStream},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };
    let (admin, root) = fixture("failover");
    let file = format!("{root}/a");
    admin.write(&file, b"persist")?;
    let address = std::env::var("VFSI_SEAWEEDFS")?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let primary = listener.local_addr()?.to_string();
    let backend = address.clone();
    let (stop, done) = std::sync::mpsc::channel();
    let armed = Arc::new(AtomicBool::new(false));
    let drop_reply = armed.clone();
    let reset = stop.clone();
    // Proxy exactly one gRPC connection, then close both halves and stop
    // accepting. Both addresses are verified against the same real store.
    let proxy = std::thread::spawn(move || -> std::io::Result<()> {
        let (client, _) = listener.accept()?;
        drop(listener);
        let server = TcpStream::connect(backend)?;
        let mut src = client.try_clone()?;
        let mut dst = server.try_clone()?;
        let up = std::thread::spawn(move || std::io::copy(&mut src, &mut dst));
        let mut src = server.try_clone()?;
        let mut dst = client.try_clone()?;
        let down = std::thread::spawn(move || -> std::io::Result<()> {
            let mut buf = [0; 8192];
            loop {
                let n = src.read(&mut buf)?;
                if n == 0 {
                    return Ok(());
                }
                if drop_reply.load(Ordering::Acquire) {
                    let _ = reset.send(());
                    return Ok(());
                }
                dst.write_all(&buf[..n])?;
            }
        });
        let _ = done.recv_timeout(Duration::from_secs(60));
        let _ = client.shutdown(Shutdown::Both);
        let _ = server.shutdown(Shutdown::Both);
        let _ = up.join().unwrap();
        let _ = down.join().unwrap();
        Ok(())
    });
    let reader = SeaweedFs::builder(primary)
        .read_only()
        .fallback_filer(address)
        .root(&root)
        .connect()?;
    assert_eq!(reader.read("a")?, b"persist");
    if during_listing {
        armed.store(true, Ordering::Release);
        assert_eq!(reader.list("/")?.len(), 1);
    } else {
        stop.send(())?;
    }
    proxy.join().unwrap()?;
    assert_eq!(reader.read("a")?, b"persist");
    assert_eq!(reader.list("/")?.len(), 1);
    assert_eq!(
        reader.attrs("missing").unwrap_err().kind(),
        ErrorKind::NotFound
    );
    admin.remove_tree(&root)?;
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn policy_limits_are_per_file_and_preserve_batch_order() -> Result {
    use vfsi_seaweedfs::ReadPolicy;
    let (admin, root) = fixture("budgets");
    admin.vwrite(&[
        (format!("{root}/big"), b"long".as_slice()),
        (format!("{root}/ok"), b"ok".as_slice()),
    ])?;
    let fs = SeaweedFs::builder(std::env::var("VFSI_SEAWEEDFS")?)
        .root(&root)
        .read_only()
        .read_policy(ReadPolicy {
            max_bytes: 2,
            concurrency: 1,
            max_refreshes: 3,
            ..Default::default()
        })
        .connect()?;
    let results = fs.vread_each(&["big", "ok", "missing", "ok"])?;
    assert_eq!(
        results[0].as_ref().unwrap_err().cause().kind(),
        ErrorKind::FileTooLarge
    );
    assert_eq!(results[1].as_ref().unwrap(), b"ok");
    assert_eq!(
        results[2].as_ref().unwrap_err().cause().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(results[3].as_ref().unwrap(), b"ok");
    admin.remove_tree(root)?;
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn metadata_watch_invalidates_complete_reads_and_listings() -> Result {
    use std::time::{Duration, Instant};
    let (admin, root) = fixture("watch");
    let source = format!("{root}/data");
    admin.write(&source, b"original")?;
    let fs = SeaweedFs::builder(std::env::var("VFSI_SEAWEEDFS")?)
        .read_only()
        .root(&root)
        .cache(1 << 20, Duration::from_secs(300))
        .watch_metadata()
        .connect()?;
    assert_eq!(fs.read("data")?, b"original");
    assert_eq!(fs.list("/")?.len(), 1);
    admin.write(&source, b"new")?;
    admin.write(format!("{root}/other"), b"second")?;
    let deadline = Instant::now() + Duration::from_secs(20);
    while fs.read("data")? != b"new" || fs.list("/")?.len() != 2 {
        assert!(Instant::now() < deadline, "metadata changes not observed");
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(fs);
    admin.remove_tree(root)?;
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn request_counters_exclude_cache_hits() -> Result {
    let (admin, root) = fixture("counts");
    admin.write(format!("{root}/first"), b"1")?;
    admin.write(format!("{root}/second"), b"2")?;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let metrics = vfsi_seaweedfs::Metrics::with_events(tx);
    let fs = SeaweedFs::builder(std::env::var("VFSI_SEAWEEDFS")?)
        .read_only()
        .root(&root)
        .metrics(metrics.clone())
        .cache(1024 * 1024, std::time::Duration::from_secs(60))
        .connect()?;
    let before = metrics.filer_calls();
    for _ in 0..2 {
        assert_eq!(fs.vread(&["first", "second"])?, [b"1", b"2"]);
        assert_eq!(metrics.filer_calls() - before, 1);
        assert_eq!(metrics.volume_gets(), 2);
    }
    let first = rx.try_recv()?;
    assert_eq!((first.items, first.errors, first.bytes), (2, 0, 2));
    let snapshot = metrics.snapshot();
    assert_eq!(
        (
            snapshot.read_bytes,
            snapshot.read_items,
            snapshot.path_hits,
            snapshot.dropped_events
        ),
        (4, 4, 2, 1)
    );
    let rows = fs.vread_each(&["first", "missing"])?;
    assert!(rows[1].is_err());
    let event = rx.try_recv()?;
    assert_eq!((event.items, event.errors, event.bytes), (2, 1, 1));
    drop(rx);
    assert_eq!(
        fs.vread_ops(
            [ReadOp::range(&fs.open("first")?, 0, 1)],
            Default::default()
        )?[0]
            .data()
            .unwrap(),
        b"1"
    );
    let snapshot = metrics.snapshot();
    assert_eq!(
        (
            snapshot.read_batches,
            snapshot.read_errors,
            snapshot.read_bytes,
            snapshot.dropped_events
        ),
        (4, 1, 6, 2)
    );
    admin.remove_tree(root)?;
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn patch_keeps_unmodified_chunks_and_sparse_holes() -> Result {
    let (admin, root) = fixture("patch");
    let path = format!("{root}/data");
    let metrics = vfsi_seaweedfs::Metrics::default();
    let fs = SeaweedFs::builder(std::env::var("VFSI_SEAWEEDFS")?)
        .metrics(metrics.clone())
        .connect()?;
    let mut data = vec![1; (4 << 20) + 4];
    fs.write(&path, &data)?;
    let opened = fs.vopen_with(
        &[&path],
        OpenOptions::new().with_read(true).with_write(true),
    )?;
    let at = (4 << 20) - 2;
    for bytes in [b"abcd", b"efgh"] {
        fs.vwrite_ops([WriteOp::at(&opened[0], at, bytes)], Default::default())?;
        data[at as usize..][..4].copy_from_slice(bytes);
    }
    assert_eq!(metrics.volume_gets(), 0);
    assert!(admin.read(&path)? == data);
    let append = fs.vopen_with(
        &[&path],
        OpenOptions::new().with_write(true).with_append(true),
    )?;
    fs.vwrite_ops([WriteOp::at(&append[0], 0, b"end")], Default::default())?;
    fs.vclose(append)?;
    data.extend_from_slice(b"end");
    assert!(admin.read(&path)? == data);
    let far = 128_u64 << 20;
    fs.vwrite_ops([WriteOp::at(&opened[0], far, b"tail")], Default::default())?;
    assert_eq!(metrics.volume_gets(), 0);
    let size = admin.attrs(&path)?.len();
    assert_eq!(size, Some(far + 4));
    let listed = admin.list(&root)?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].attrs().len(), size);
    let mut reads = fs.vread_ops([ReadOp::range(&opened[0], far - 2, 10)], Default::default())?;
    assert_eq!(reads.pop().unwrap().into_data().unwrap(), b"\0\0tail");
    fs.vclose(opened)?;
    admin.remove_tree(root)?;
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn parallel_upload_preserves_order_across_groups() -> Result {
    let (fs, root) = fixture("parallel");
    let path = format!("{root}/file");
    let mut bytes = vec![0; (16 << 20) + 11];
    for (index, part) in bytes.chunks_mut(4 << 20).enumerate() {
        part.fill(index as u8 + 1);
    }
    fs.write(&path, &bytes)?;
    let opts =
        ReadOptions::new().with_max_total_bytes(std::num::NonZeroUsize::new(bytes.len()).unwrap());
    assert!(fs.read_with(&path, opts)? == bytes);
    fs.remove_tree(root)?;
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn tree_modes_producers_and_cleanup() -> Result {
    let (_, root) = fixture("tree-policies");
    let fs = SeaweedFs::builder(std::env::var("VFSI_SEAWEEDFS")?)
        .root(&root)
        .connect()?;
    fs.write("input", b"copied")?;
    fs.tree_builder("report")
        .add_reader("read", &b"old"[..])
        .add_empty_file("empty")
        .add_writer("generated", |w| {
            w.write_all(b"first")?;
            w.write_all(b" second")
        })
        .add_symlink("nested/ref", "../read")
        .build()?;
    assert_eq!(fs.read("report/generated")?, b"first second");
    assert_eq!(
        fs.read_link("report/nested/ref")?,
        std::path::Path::new("../read")
    );
    assert!(fs.read("report/nested/ref").is_err());
    assert_eq!(
        fs.symlink("é".repeat(2048), "too-long").unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(
        fs.attrs_nofollow("too-long").unwrap_err().kind(),
        ErrorKind::NotFound
    );
    assert!(fs.symlink("other", "report/read").is_err());
    fs.tree_builder("report")
        .with_mode(TreeBuildMode::MergeSkip)
        .add_writer("generated", |_| panic!("skipped producer called"))
        .add_copy("read", "input")
        .build()?;
    assert_eq!(fs.read("report/read")?, b"old");
    fs.tree_builder("report")
        .with_mode(TreeBuildMode::MergeOverwrite)
        .add_file("generated", b"x")
        .add_copy("read", "input")
        .build()?;
    assert_eq!(fs.read("report/generated")?, b"x");
    assert_eq!(fs.read("report/read")?, b"copied");
    assert!(
        fs.tree_builder("report")
            .with_mode(TreeBuildMode::MergeReplace)
            .add_writer("read", |w| {
                w.write_all(b"oops")?;
                Err(std::io::Error::other("producer"))
            })
            .build()
            .is_err()
    );
    assert_eq!(fs.read("report/read")?, b"copied");
    assert_eq!(fs.list("report")?.len(), 4);
    assert!(
        fs.tree_builder("broken")
            .with_mode(TreeBuildMode::Atomic)
            .add_writer("generated", |_| Err(std::io::Error::other("producer")))
            .build()
            .is_err()
    );
    assert_eq!(fs.attrs("broken").unwrap_err().kind(), ErrorKind::NotFound);
    assert_eq!(fs.list("/")?.len(), 2);
    fs.tree_builder("report")
        .with_mode(TreeBuildMode::Replace)
        .add_stream("new", &b"only"[..])
        .build()?;
    assert_eq!(fs.list("report")?.len(), 1);
    assert_eq!(fs.read("report/new")?, b"only");
    let admin = SeaweedFs::connect(std::env::var("VFSI_SEAWEEDFS")?)?;
    admin.remove_tree(root)?;
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn cache_policies_follow_external_namespace_changes() -> Result {
    use std::time::{Duration, Instant};
    let (admin, root) = fixture("external-cache");
    let file = format!("{root}/a");
    let moved = format!("{root}/b");
    for watch in [false, true] {
        admin.write(&file, b"original")?;
        let ttl = if watch {
            Duration::from_secs(300)
        } else {
            Duration::from_millis(500)
        };
        let builder = SeaweedFs::builder(std::env::var("VFSI_SEAWEEDFS")?)
            .read_only()
            .root(&root)
            .cache(1 << 20, ttl);
        let reader = if watch {
            builder.watch_metadata()
        } else {
            builder
        }
        .connect()?;
        assert_eq!(reader.read("a")?, b"original");
        assert_eq!(reader.list("/")?.len(), 1);
        admin.write(&file, b"x")?;
        let until = |check: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(if watch { 10 } else { 3 });
            while !check() {
                assert!(
                    Instant::now() < deadline,
                    "cache did not converge, watch={watch}"
                );
                std::thread::sleep(Duration::from_millis(25));
            }
        };
        until(&|| reader.read("a").unwrap() == b"x");
        admin.rename(&file, &moved)?;
        until(&|| matches!(reader.read("a"),Err(e) if e.kind()==ErrorKind::NotFound));
        assert_eq!(reader.read("b")?, b"x");
        until(
            &|| matches!(reader.list("/").unwrap().as_slice(), [entry] if entry.path().ends_with("b")),
        );
        admin.remove(&moved)?;
        until(&|| {
            reader.list("/").unwrap().is_empty()
                && matches!(reader.read("b"),Err(e) if e.kind()==ErrorKind::NotFound)
        });
    }
    admin.remove_tree(root)?;
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn all_build_modes_preserve_supported_entries_and_reject_unsupported_ones() -> Result {
    let (admin, root) = fixture("tree-layouts");
    let fs = SeaweedFs::builder(std::env::var("VFSI_SEAWEEDFS")?)
        .root(&root)
        .connect()?;
    fs.write("input", b"data")?;
    for mode in [
        TreeBuildMode::MergeStrict,
        TreeBuildMode::MergeSkip,
        TreeBuildMode::MergeOverwrite,
        TreeBuildMode::MergeReplace,
        TreeBuildMode::Fresh,
        TreeBuildMode::Atomic,
        TreeBuildMode::Replace,
    ] {
        let dir = format!("{mode:?}");
        fs.tree_builder(&dir)
            .with_mode(mode)
            .add_file("file", b"bytes")
            .add_copy("copy", "input")
            .add_stream("stream", &b"stream"[..])
            .add_writer("writer", |sink| sink.write_all(b"writer"))
            .add_symlink("link", "file")
            .build()?;
        assert_eq!(
            fs.vread(&["file", "copy", "stream", "writer"].map(|p| format!("{dir}/{p}")))?,
            [
                b"bytes".to_vec(),
                b"data".to_vec(),
                b"stream".to_vec(),
                b"writer".to_vec()
            ]
        );
        assert_eq!(
            fs.read_link(format!("{dir}/link"))?,
            std::path::Path::new("file")
        );
        let alias = format!("{dir}-alias");
        let err = fs
            .tree_builder(&alias)
            .with_mode(mode)
            .add_file("file", b"data")
            .add_hard_link("link", "file")
            .build()
            .unwrap_err();
        // MergeSkip forbids linking to a possibly skipped primary before backend dispatch.
        let expected = if mode == TreeBuildMode::MergeSkip {
            ErrorKind::InvalidInput
        } else {
            ErrorKind::Unsupported
        };
        assert_eq!(err.cause().kind(), expected, "{mode:?}");
        assert_eq!(
            fs.attrs(format!("{alias}/link")).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        let attr_dir = format!("{dir}-attrs");
        let attrs = SetAttrs::new().permissions(Permissions::from_mode(0o600));
        fs.tree_builder(&attr_dir)
            .with_mode(mode)
            .add_entry(TreeEntry::file("file", b"bytes").with_attrs(attrs))
            .build()?;
        assert_eq!(
            fs.attrs(format!("{attr_dir}/file"))?.mode().unwrap() & 0o7777,
            0o600,
            "{mode:?}"
        );
    }
    admin.remove_tree(root)?;
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn conditional_attributes_and_sparse_resize() -> Result {
    use std::time::{Duration, UNIX_EPOCH};
    let (fs, root) = fixture("attr");
    let p = format!("{root}/file");
    let d = format!("{root}/dir");
    fs.mkdir(&d)?;
    fs.write(&p, b"abcdef")?;
    let time = UNIX_EPOCH + Duration::new(1_777_777_777, 234_567_890);
    fs.vset_attrs(
        &[&p, &d],
        SetAttrs::new()
            .permissions(Permissions::from_mode(0o751))
            .uid(500)
            .gid(600)
            .accessed(time)
            .modified(time),
    )?;
    for item in [&d, &p] {
        let a = fs.attrs_with(item, Attributes::all())?;
        assert_eq!(a.mode().unwrap() & 0o7777, 0o751);
        assert_eq!((a.uid(), a.gid()), (Some(500), Some(600)));
        assert_eq!(a.modified(), Some(time));
        assert_eq!(a.accessed(), Some(time));
    }
    assert!(fs.truncate(&d, 0).is_err());
    let file = fs.open(&p)?;
    assert!(fs.truncate(Target::Opened(&file), 2).is_err());
    fs.vclose([file])?;
    let opened = fs.open_with(&p, OpenOptions::new().with_write(true))?;
    fs.truncate(Target::Opened(&opened), 3)?;
    fs.truncate(Target::Opened(&opened), 7)?;
    assert_eq!(fs.read(&p)?, b"abc\0\0\0\0");
    fs.truncate(Target::Opened(&opened), 1 << 35)?;
    assert_eq!(fs.attrs(Target::Opened(&opened))?.len(), Some(1 << 35));
    let peer = SeaweedFs::connect(std::env::var("VFSI_SEAWEEDFS")?)?;
    peer.write(&p, b"peer")?;
    assert!(fs.truncate(Target::Opened(&opened), 0).is_err());
    fs.vclose([opened])?;
    assert_eq!(fs.read(&p)?, b"peer");
    fs.truncate(&p, 0)?;
    assert!(fs.read(&p)?.is_empty());
    fs.remove_tree(root)?;
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn copy_windows_publish_once_and_preserve_sparse_prefix() -> Result {
    use vfsi_sync::{ExtentPair, backend::VectorBackend};
    let (admin, root) = fixture("copy-window");
    let stats = vfsi_seaweedfs::Metrics::default();
    let fs = SeaweedFs::builder(std::env::var("VFSI_SEAWEEDFS")?)
        .metrics(stats.clone())
        .root(&root)
        .connect()?;
    fs.write("source", b"start")?;
    let far = (64_u64 << 20) + 3;
    let opened = fs.open_with("source", OpenOptions::new().with_write(true))?;
    fs.vwrite_ops([WriteOp::at(&opened, far, b"end")], Default::default())?;
    fs.vclose([opened])?;
    let before = stats.snapshot();
    fs.copy("source", "dest")?;
    let after = stats.snapshot();
    assert_eq!(after.publications - before.publications, 1);
    assert_eq!(after.upload_bytes - before.upload_bytes, far + 3);
    fs.remove("source")?;
    let file = fs.open("dest")?;
    let mut ranges = fs.vread_ops(
        [ReadOp::range(&file, 0, 6), ReadOp::range(&file, far - 1, 6)],
        Default::default(),
    )?;
    assert_eq!(ranges.pop().unwrap().into_data().unwrap(), b"\0end");
    assert_eq!(ranges.pop().unwrap().into_data().unwrap(), b"start\0");
    fs.vclose([file])?;
    fs.write("tail", b"last")?;
    let mut backend = fs.into_inner().ok().unwrap();
    let pair = ExtentPair::new("tail", 0, "dest", far, None);
    let before = stats.snapshot();
    backend
        .vcopy_data_impl(&[pair])?
        .pop()
        .unwrap()
        .map_err(|e| e.into_cause())?;
    let after = stats.snapshot();
    assert_eq!(after.volume - before.volume, 1);
    assert_eq!(after.upload_bytes - before.upload_bytes, 4);
    let file = admin.open(format!("{root}/dest"))?;
    let mut ranges = admin.vread_ops([ReadOp::range(&file, far - 1, 6)], Default::default())?;
    assert_eq!(ranges.pop().unwrap().into_data().unwrap(), b"\0last");
    admin.vclose([file])?;
    admin.remove_tree(root)?;
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn native_write_offsets_and_path_only_truncation() -> Result {
    use vfsi_sync::{FileOperand, VfOffset, WriteOp, backend::HandleBackend};
    let (fs, root) = fixture("native-flags");
    let name = format!("{root}/data");
    fs.write(&name, b"abc")?;
    let mut backend = SeaweedFs::connect(std::env::var("VFSI_SEAWEEDFS")?)?
        .into_inner()
        .ok()
        .unwrap();
    let fd = backend.open_impl(&OpenOp::new(&name, OpenFlags::WRITE))?;
    backend.write_impl(WriteOp::at(&fd, 1, b"Z".as_slice()).with_truncate())?;
    backend.close_impl(&fd)?;
    assert_eq!(fs.read(&name)?, b"aZc");
    let path = FileOperand::from_path_buf(name.clone().into());
    let result =
        backend.write_impl(WriteOp::new(&path, VfOffset::End, b"X".as_slice()).with_truncate())?;
    assert_eq!(result.offset, 0);
    assert_eq!(fs.read(&name)?, b"X");
    assert!(
        backend
            .write_impl(WriteOp::new(&path, VfOffset::Cur, b"Y".as_slice()).with_truncate())
            .is_err()
    );
    assert_eq!(fs.read(&name)?, b"X");
    fs.remove_tree(root)?;
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn append_snapshot_binds_the_prefix_to_publication() -> Result {
    let (fs, root) = fixture("append-snapshot");
    let path = std::path::Path::new(&root).join("file");
    let mut writer = SeaweedFs::connect(std::env::var("VFSI_SEAWEEDFS")?)?
        .into_inner()
        .ok()
        .unwrap();
    let (absent, prefix) = writer.snapshot_for_append(&path)?;
    assert!(prefix.is_empty());
    fs.write(&path, b"original")?;
    assert_eq!(
        writer
            .publish_snapshot(&path, absent, b"new")
            .unwrap_err()
            .cause()
            .kind(),
        ErrorKind::AlreadyExists
    );
    let (present, mut prefix) = writer.snapshot_for_append(&path)?;
    fs.write(&path, b"concurrent")?;
    assert_eq!(prefix, b"original");
    prefix.extend_from_slice(b" tail");
    assert_eq!(
        writer
            .publish_snapshot(&path, present, &prefix)
            .unwrap_err()
            .cause()
            .kind(),
        ErrorKind::WouldBlock
    );
    assert_eq!(fs.read(&path)?, b"concurrent");
    fs.truncate(&path, (64 << 20) + 1)?;
    assert_eq!(
        writer.snapshot_for_append(&path).err().unwrap().kind(),
        ErrorKind::FileTooLarge
    );
    fs.remove_tree(root)?;
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn tree_preflight_bypasses_stale_metadata() -> Result {
    let (other, root) = fixture("tree-cache");
    let fs = SeaweedFs::builder(std::env::var("VFSI_SEAWEEDFS")?)
        .root(&root)
        .cache(1 << 20, std::time::Duration::from_secs(60))
        .connect()?;
    fs.write("a", b"x")?;
    assert_eq!(fs.read("a")?, b"x");
    other.write(format!("{root}/a"), b"larger")?;
    fs.tree_builder("budget")
        .with_options(TreeOptions::new().with_max_bytes(1))
        .add_copy("copy", "a")
        .build()
        .unwrap_err();
    assert_eq!(
        other
            .attrs(format!("{root}/budget/copy"))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    fs.mkdir("skip")?;
    fs.write("skip/item", b"old")?;
    assert_eq!(fs.read("skip/item")?, b"old");
    other.remove(format!("{root}/skip/item"))?;
    fs.tree_builder("skip")
        .with_options(TreeOptions::new().with_mode(TreeBuildMode::MergeSkip))
        .add_copy("item", "a")
        .build()?;
    assert_eq!(other.read(format!("{root}/skip/item"))?, b"larger");
    other.remove_tree(root)?;
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn vector_pages_preserve_errors_duplicate_roots_and_continuations() -> Result {
    let (fs, root) = fixture("pages");
    let full = format!("{root}/full");
    let empty = format!("{root}/empty");
    fs.vmkdir(&[&full, &empty])?;
    fs.vwrite(&[(format!("{full}/a"), b"1"), (format!("{full}/b"), b"2")])?;
    assert!(fs.directory_page_batch_size()? > 1);
    let rows = fs.vlist_each(
        &[&full, &format!("{root}/missing"), &empty, &full],
        ListDirOptions::new().with_page_size(std::num::NonZeroUsize::MIN),
    )?;
    assert_eq!(rows.len(), 4);
    for index in [0, 3] {
        let names = rows[index]
            .as_ref()
            .unwrap()
            .entries
            .iter()
            .map(|e| e.path().to_path_buf())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            ["a", "b"].map(|n| std::path::Path::new(&full).join(n))
        );
    }
    assert_eq!(
        rows[1].as_ref().unwrap_err().cause().kind(),
        ErrorKind::NotFound
    );
    assert!(rows[2].as_ref().unwrap().entries.is_empty());
    fs.remove_tree(root)?;
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn overlapping_windows_and_relative_reads_keep_logical_order() -> Result {
    use vfsi_sync::{
        ReadOp, VfOffset, VfPathBase,
        backend::{HandleBackend, VectorBackend},
    };
    let (admin, root) = fixture("windows");
    admin.write(format!("{root}/data"), b"abcdefgh")?;
    let metrics = vfsi_seaweedfs::Metrics::default();
    let mut fs = SeaweedFs::builder(std::env::var("VFSI_SEAWEEDFS")?)
        .metrics(metrics.clone())
        .read_only()
        .root(&root)
        .connect()?
        .into_inner()
        .ok()
        .unwrap();
    let a = fs.open_path_impl(
        VfPathBase::Abs,
        std::path::Path::new("/data"),
        libc::O_RDONLY,
        0,
    )?;
    let b = fs.open_path_impl(
        VfPathBase::Abs,
        std::path::Path::new("/data"),
        libc::O_RDONLY,
        0,
    )?;
    let requests = [
        ReadOp::at(a.clone(), 1, 4),
        ReadOp::at(a.clone(), 1, 4),
        ReadOp::at(a.clone(), 3, 1),
        ReadOp::at(a.clone(), 4, 4),
        ReadOp::new(a.clone(), VfOffset::Cur, 2),
        ReadOp::new(a.clone(), VfOffset::Cur, 3),
        ReadOp::new(b.clone(), VfOffset::Cur, 1),
        ReadOp::new(a.clone(), VfOffset::Cur, 20),
        ReadOp::new(a.clone(), VfOffset::Cur, 1),
    ];
    let result = fs.vread_impl(&requests)?;
    let expected = ["bcde", "bcde", "d", "efgh", "ab", "cde", "a", "fgh", ""];
    assert_eq!(result.len(), expected.len());
    for (i, (row, text)) in result.into_iter().zip(expected).enumerate() {
        let row = row.unwrap();
        assert_eq!(row.data, text.as_bytes());
        assert_eq!(row.eof, matches!(i, 3 | 7 | 8));
    }
    assert!(metrics.volume_gets() <= 5);
    fs.close_impl(&a)?;
    fs.close_impl(&b)?;
    admin.remove_tree(root)?;
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn interleaved_bulk_and_small_batches_scatter_around_over_limit_slots() -> Result {
    use vfsi_seaweedfs::ReadPolicy;
    let (admin, root) = fixture("mixed-limit");
    let sizes = [150000, 160000, 210000, 3, 6, 9];
    let paths: Vec<_> = (0..sizes.len()).map(|i| format!("{root}/{i}")).collect();
    let bytes: Vec<_> = sizes
        .iter()
        .enumerate()
        .map(|(i, n)| vec![i as u8; *n])
        .collect();
    admin.vwrite(&paths.iter().zip(&bytes).collect::<Vec<_>>())?;
    let reader = SeaweedFs::builder(std::env::var("VFSI_SEAWEEDFS")?)
        .read_only()
        .read_policy(ReadPolicy {
            concurrency: 2,
            max_bytes: 200000,
            ..Default::default()
        })
        .connect()?;
    let result = reader.vread_each(&paths)?;
    assert_eq!(result.len(), sizes.len());
    for (i, row) in result.into_iter().enumerate() {
        if i == 2 {
            assert_eq!(row.unwrap_err().cause().kind(), ErrorKind::FileTooLarge);
        } else {
            assert_eq!(row.unwrap(), bytes[i]);
        }
    }
    admin.remove_tree(root)?;
    Ok(())
}

#[test]
#[ignore = "requires a live filer"]
fn recursive_inventory_matches_directory_pages() -> Result {
    let (admin, root) = fixture("inventory");
    admin
        .tree_builder(format!("{root}/reports"))
        .add_directory("a/nested/empty")
        .add_directory("a-b")
        .add_file("a/nested/file", b"payload")
        .add_symlink("link", "a")
        .build()?;
    let metrics = vfsi_seaweedfs::Metrics::default();
    let reader = SeaweedFs::builder(std::env::var("VFSI_SEAWEEDFS")?)
        .root(&root)
        .read_only()
        .metrics(metrics.clone())
        .connect()?;
    // Exclude connection setup from the operation count.
    reader.attrs("reports")?;
    let calls = metrics.filer_calls();
    let mut native = reader.tree("reports")?;
    if std::env::var_os("VFSI_EXPECT_RECURSIVE").is_some() {
        assert_eq!(metrics.filer_calls() - calls, 2);
    }
    let mut paged = reader.tree_with(
        "reports",
        ListDirOptions::new().with_page_size(std::num::NonZeroUsize::MIN),
    )?;
    for tree in [&mut native, &mut paged] {
        tree.sort_by(|l, r| l.path.cmp(&r.path));
    }
    assert_eq!(native, paged);
    assert_eq!(native.len(), 5);
    if std::env::var_os("VFSI_EXPECT_RECURSIVE_NEVER").is_some() {
        let calls = metrics.filer_calls();
        reader.tree("reports")?;
        let ordinary = metrics.filer_calls();
        reader.tree_with("reports", Attributes::stat())?;
        assert_eq!(ordinary - calls, metrics.filer_calls() - ordinary);
    }
    assert!(reader.tree("reports/a-b")?[0].entries.is_empty());
    assert_eq!(
        reader.tree("absent").unwrap_err().kind(),
        ErrorKind::NotFound
    );
    for path in ["reports/link", "reports/a/nested/file"] {
        assert_eq!(
            reader.tree(path).unwrap_err().kind(),
            ErrorKind::NotADirectory
        );
    }
    for limits in [
        ResourceLimits::default().with_max_directory_entries(2),
        ResourceLimits::default().with_max_directory_path_bytes(15),
        ResourceLimits::default().with_max_walk_depth(DepthLimit::new(1).unwrap()),
    ] {
        let bounded = reader.clone().with_limits(limits);
        assert_eq!(
            bounded.tree("reports").unwrap_err().kind(),
            ErrorKind::FileTooLarge
        );
    }
    if std::env::var_os("VFSI_EXPECT_RECURSIVE").is_some() {
        // Force an exclusive full-path continuation within a nested directory.
        let paths: Vec<_> = (0..513)
            .map(|i| format!("{root}/reports/a/nested/{i:03}"))
            .collect();
        admin.vwrite(
            &paths
                .iter()
                .map(|p| (p, b"".as_slice()))
                .collect::<Vec<_>>(),
        )?;
        let calls = metrics.filer_calls();
        let mut native = reader.tree("reports")?;
        assert_eq!(metrics.filer_calls() - calls, 3);
        let mut paged = reader.tree_with("reports", Attributes::stat())?;
        for tree in [&mut native, &mut paged] {
            tree.sort_by(|l, r| l.path.cmp(&r.path));
        }
        assert_eq!(native, paged);
    }
    admin.remove_tree(root)?;
    Ok(())
}
