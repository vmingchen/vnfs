#![cfg(target_os = "linux")]
use std::{
    fs,
    io::{Read, Seek, SeekFrom, Write},
    num::NonZeroUsize,
    path::Path,
};
use vfsi_cache::{Cache, Consistency};
use vfsi_core::api::*;

fn builder(root: &Path) -> vfsi_cache::Builder {
    Cache::builder()
        .directory(root.join("cache"))
        .max_disk_bytes(8 << 20)
        .allow_tmpfs_for_tests()
        .consistency(Consistency::Immutable)
}
fn range<F: Vfsi>(fs: &F, h: &F::File, off: u64, n: usize) -> ReadOutput {
    fs.vread_ops([ReadOp::range(h, off, n)], ReadOptions::new())
        .unwrap()
        .pop()
        .unwrap()
}

#[test]
fn authorization_and_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let path = root.join("f");
    let alias = root.join("link");
    fs::write(&path, vec![8; 8192]).unwrap();
    fs::hard_link(&path, &alias).unwrap();
    let local = vfsi_posix::local();
    assert_eq!(local.read(&path).unwrap().len(), 8192);
    assert!(!root.join("cache").exists());
    let fs = builder(root).build(local).unwrap();
    let mut files = fs.vopen([&path, &alias].as_slice()).unwrap();
    assert_eq!(fs.stats().validation_batches, 1);
    assert_eq!(fs.stats().validations, 2);
    assert_eq!(fs.stats().reuses, 1);
    let mut into = [0; 4096];
    let rows = fs
        .vread_ops(
            [
                ReadOp::range(&files[0], 0, 4096),
                ReadOp::into(&files[1], 0, &mut into),
            ],
            Default::default(),
        )
        .unwrap();
    assert_eq!(into, [8; 4096]);
    assert_eq!(rows[0].data().unwrap(), into);
    assert_eq!(fs.stats().source_reads, 1);
    assert_eq!(fs.stats().local_read_bytes, 4096);
    fs.vclose(&mut files).unwrap();
    assert!(files.iter().all(OpenedFile::is_closed));
    let rows = fs
        .vread_ops_each([ReadOp::range(&files[0], 0, 3)], Default::default())
        .unwrap();
    assert!(rows[0].is_err());
    let other = builder(root).build(vfsi_posix::local()).unwrap();
    assert!(other.stats().busy_store);
    let file = fs.open(&alias).unwrap();
    let before = fs.stats();
    let r = range(&fs, &file, 10, 1024);
    assert_eq!(r.data().unwrap(), [8; 1024]);
    assert!(!r.eof());
    assert_eq!(fs.stats().source_reads, before.source_reads);
    assert_eq!(fs.stats().local_read_bytes - before.local_read_bytes, 1024);
    assert!(
        other
            .vread_ops([ReadOp::range(&file, 0, 10)], ReadOptions::new())
            .is_err()
    );
    assert_eq!(fs.stats().validations, 3);
    assert!(
        fs.vread_ops_each(
            [ReadOp::range(&file, 0, 1024), ReadOp::range(&file, 0, 1024)],
            ReadOptions::new().with_max_total_bytes(NonZeroUsize::new(2047).unwrap())
        )
        .is_err()
    );
    assert_eq!(fs.stats().local_read_bytes - before.local_read_bytes, 1024);
    file.close().unwrap();
}

#[test]
fn matches_posix_on_boundaries_and_subranges() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let path = root.join("a");
    let bytes = (0..(1 << 20) + 123)
        .map(|n| (n % 251) as u8)
        .collect::<Vec<_>>();
    fs::write(&path, &bytes).unwrap();
    let plain = vfsi_posix::local();
    let original = plain.open(&path).unwrap();
    let fs = builder(root).build(vfsi_posix::local()).unwrap();
    let file = fs.open(&path).unwrap();
    let len = bytes.len() as u64;
    for (off, n) in [
        (0, 4096),
        (0, 4096),
        (550, 41),
        (len - 123, 123),
        (len - 123, 123),
        (len - 10, 50),
        (len, 1),
        (len + 3, 1),
        (0, 0),
        (0, 1 << 20),
        (0, 1 << 20),
        (1, 4096),
    ] {
        assert_eq!(range(&plain, &original, off, n), range(&fs, &file, off, n));
    }
    assert_eq!(fs.stats().validations, 1);
    assert!(fs.stats().hits >= 5);
    assert_eq!(fs.stats().stored_bytes, len);
    let mut cursor = fs.std_io(&file);
    cursor.seek(SeekFrom::Start(70)).unwrap();
    let mut buf = [0; 32];
    cursor.read_exact(&mut buf).unwrap();
    assert_eq!(buf, bytes[70..102]);
    assert_eq!(cursor.stream_position().unwrap(), 102);
}
#[test]
fn write_through_an_alias_preserves_unrelated_hits() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let a = root.join("a");
    let b = root.join("b");
    let link = root.join("link");
    for p in [&a, &b] {
        fs::write(p, vec![1; 4096]).unwrap()
    }
    fs::hard_link(&a, &link).unwrap();
    let fs = builder(root).build(vfsi_posix::local()).unwrap();
    let files = fs.vopen(&[&a, &b]).unwrap();
    for h in &files {
        range(&fs, h, 0, 4096);
    }
    let writer = fs
        .open_with(&link, OpenOptions::new().with_write(true))
        .unwrap();
    fs.std_io(&writer).write_all(b"changed").unwrap();
    assert_eq!(fs.stats().invalidations, 1);
    assert_eq!(range(&fs, &files[0], 0, 7).data().unwrap(), b"changed");
    assert_eq!(range(&fs, &files[1], 0, 1).data().unwrap(), [1]);
    assert_eq!(fs.stats().hits, 1);
    fs.truncate(Target::opened(&writer), 3).unwrap();
    assert_eq!(fs.read(&a).unwrap(), b"cha");
    let next = fs.open(&a).unwrap();
    range(&fs, &next, 0, 3);
    range(&fs, &next, 0, 3);
    assert_eq!(fs.stats().hits, 1);
}
#[test]
fn whole_files_bypass_and_partial_misses_stay_vectorized() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let path = root.join("a");
    fs::write(&path, vec![4; 16384]).unwrap();
    let fs = builder(root).build(vfsi_posix::local()).unwrap();
    assert_eq!(fs.vread(&[&path, &path]).unwrap()[0].len(), 16384);
    assert_eq!(fs.stats().validations, 0);
    let file = fs.open(&path).unwrap();
    range(&fs, &file, 4096, 4096);
    assert_eq!(range(&fs, &file, 0, 16384).data().unwrap(), [4; 16384]);
    assert_eq!(fs.stats().source_reads, 3);
    assert_eq!(fs.stats().source_batches, 2);
    assert_eq!(fs.stats().source_bytes, 16384);
    assert_eq!(range(&fs, &file, 0, 16384).bytes_read(), 16384);
    assert_eq!(fs.stats().hits, 1);
}

#[test]
fn store_permissions_overlap_and_limits() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let path = root.join("huge");
    assert!(
        builder(root)
            .dataset_root(root)
            .build(vfsi_posix::local())
            .is_err()
    );
    assert!(
        builder(root)
            .consistency(Consistency::CloseToOpen)
            .build(vfsi_posix::local())
            .is_err()
    );
    std::os::unix::fs::symlink(root, root.join("bad")).unwrap();
    assert!(
        builder(root)
            .directory(root.join("bad"))
            .build(vfsi_posix::local())
            .is_err()
    );
    let size = 1u64 << 40;
    fs::File::create(&path).unwrap().set_len(size).unwrap();
    let fs = builder(root)
        .max_objects(1)
        .max_disk_bytes(4096)
        .build(vfsi_posix::local())
        .unwrap();
    let file = fs.open(&path).unwrap();
    for _ in 0..2 {
        assert_eq!(
            range(&fs, &file, size - 4096, 4096).data().unwrap(),
            [0; 4096]
        );
    }
    assert_eq!(fs.stats().hits, 1);
    assert!(fs.stats().metadata_bytes < 4096);
    assert_eq!(fs.stats().disk_bytes, 4096);
    range(&fs, &file, 0, 4096);
    assert_eq!(fs.stats().pressure, 1);
    let b = root.join("b");
    fs::write(&b, b"hello").unwrap();
    let h = fs.open(&b).unwrap();
    range(&fs, &h, 0, 5);
    assert_eq!(fs.stats().evictions, 1);
    range(&fs, &file, size - 4096, 4096);
    assert_eq!(fs.stats().hits, 1);
}
#[test]
fn reopened_path_tracks_replacement_while_original_open_keeps_its_file() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let path = root.join("entry");
    let saved = root.join("original");
    fs::write(&path, vec![3; 8192]).unwrap();
    let fs = builder(root).build(vfsi_posix::local()).unwrap();
    let old = fs.open(&path).unwrap();
    range(&fs, &old, 0, 4096);
    fs::rename(&path, &saved).unwrap();
    fs::write(&path, vec![7; 8192]).unwrap();
    assert_eq!(range(&fs, &old, 4096, 4096).data().unwrap(), [3; 4096]);
    assert_eq!(
        range(&fs, &fs.open(&path).unwrap(), 4096, 4096)
            .data()
            .unwrap(),
        [7; 4096]
    );
    fs::rename(&saved, &path).unwrap();
    assert_eq!(
        range(&fs, &fs.open(&path).unwrap(), 0, 8192)
            .data()
            .unwrap(),
        [3; 8192]
    );
    fs.mkdir(root.join("new")).unwrap();
    assert_eq!(fs.stats().hits, 1);
    fs.replace(&path, b"replacement").unwrap();
    assert_eq!(fs.read(&path).unwrap(), b"replacement");
    assert_eq!(range(&fs, &old, 0, 4).data().unwrap(), [3; 4]);
    assert_eq!(fs.stats().hits, 1);
}

#[test]
fn small_reads_sparse_budget_and_low_space() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let path = root.join("file");
    fs::write(&path, vec![42; 9900]).unwrap();
    for (builder, should_hit) in [
        (builder(root).max_speculative_bytes(8192), true),
        (
            builder(root)
                .max_speculative_bytes(8192)
                .min_free_bytes(u64::MAX),
            false,
        ),
        (
            builder(root)
                .max_speculative_bytes(8192)
                .max_metadata_bytes(1),
            false,
        ),
        (
            builder(root)
                .max_speculative_bytes(8192)
                .max_inflight_bytes(1),
            false,
        ),
    ] {
        let fs = builder.build(vfsi_posix::local()).unwrap();
        let file = fs.open(&path).unwrap();
        for _ in 0..2 {
            let r = range(&fs, &file, 3900, 1024);
            assert_eq!(r.data().unwrap(), [42; 1024]);
            assert_eq!(r.offset(), 3900);
            assert!(!r.eof());
        }
        assert_eq!(fs.stats().hits, u64::from(should_hit));
        if should_hit {
            assert_eq!(fs.stats().source_bytes, 8192);
        }
        assert_eq!(fs.stats().inflight_bytes, 0);
    }
}

#[test]
fn explicit_bypass_and_write_handles_issue_no_admission_probes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let path = root.join("file");
    fs::write(&path, b"123").unwrap();
    let fs = builder(root).build(vfsi_posix::local()).unwrap();
    let writer = fs
        .open_with(&path, OpenOptions::new().with_write(true).with_append(true))
        .unwrap();
    assert_eq!(fs.stats().validations, 0);
    assert!(
        fs.vread_ops([ReadOp::range(&writer, 0, 3)], Default::default())
            .is_err()
    );
    let f = fs.open(&path).unwrap();
    range(&fs, &f, 0, 3);
    range(&fs, &f, 0, 3);
    assert_eq!(fs.stats().hits, 1);
    let fs = fs.bypass(true);
    fs.std_io(&writer).write_all(b"4").unwrap();
    fs.vfsync_each(&[&writer], SyncMode::All)
        .unwrap()
        .pop()
        .unwrap()
        .unwrap();
    writer.close().unwrap();
    assert_eq!(fs.read(&path).unwrap(), b"1234");
    let skipped = fs.open(&path).unwrap();
    assert_eq!(fs.stats().validations, 1);
    let fs = fs.bypass(false);
    for file in [&skipped, &f] {
        assert_eq!(range(&fs, file, 0, 4).data().unwrap(), b"1234");
    }
    assert_eq!(fs.stats().hits, 1);
}

#[test]
fn symlink_retarget_never_redirects_an_open_miss() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let alias = root.join("current");
    fs::write(root.join("a"), [1; 8192]).unwrap();
    fs::write(root.join("b"), [2; 8192]).unwrap();
    symlink("a", &alias).unwrap();
    let fs = builder(root).build(vfsi_posix::local()).unwrap();
    let first = fs.open(&alias).unwrap();
    assert_eq!(range(&fs, &first, 0, 4096).data().unwrap(), [1; 4096]);
    std::fs::remove_file(&alias).unwrap();
    symlink("b", &alias).unwrap();
    let second = fs.open(&alias).unwrap();
    for (file, expected) in [(&first, 1), (&second, 2)] {
        assert_eq!(
            range(&fs, file, 4096, 4096).data().unwrap(),
            [expected; 4096]
        );
    }
    std::fs::remove_file(&alias).unwrap();
    symlink("a", &alias).unwrap();
    let reopened = fs.open(&alias).unwrap();
    assert_eq!(range(&fs, &reopened, 4096, 4096).data().unwrap(), [1; 4096]);
    assert_eq!(fs.stats().hits, 1);
}

#[test]
fn sparse_offsets_do_not_charge_holes_or_alias_low_blocks() {
    use std::os::unix::fs::FileExt;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let path = root.join("sparse");
    let high = 1_u64 << 40;
    fs::File::create(&path)
        .unwrap()
        .write_all_at(b"end", high)
        .unwrap();
    let fs = builder(root).build(vfsi_posix::local()).unwrap();
    let f = fs.open(&path).unwrap();
    for _ in 0..2 {
        assert_eq!(range(&fs, &f, 0, 4096).data().unwrap(), [0; 4096]);
        let end = range(&fs, &f, high, 3);
        assert!(!end.eof());
        assert!(range(&fs, &f, high + 3, 1).eof());
        assert_eq!(end.data().unwrap(), b"end");
    }
    let stats = fs.stats();
    assert_eq!(stats.hits, 2);
    assert!(stats.disk_bytes <= 8 << 20);
    assert!(stats.metadata_bytes <= 4096);
}

#[test]
fn disk_pressure_preserves_unfilled_opens_and_prefers_probation() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = (0..4)
        .map(|i| tmp.path().join(i.to_string()))
        .collect::<Vec<_>>();
    for (i, path) in paths.iter().enumerate() {
        fs::write(path, [i as u8; 4096]).unwrap();
    }
    let cache = builder(tmp.path())
        .max_disk_bytes(8192)
        .build(vfsi_posix::local())
        .unwrap();
    let files = cache.vopen(&paths).unwrap();
    assert_eq!(cache.stats().objects, 0);
    range(&cache, &files[0], 0, 512);
    assert_eq!(cache.stats().objects, 0);
    // Protect file 1 with a real hit. File 2 has only been filled.
    for i in [1, 1, 2, 3] {
        assert_eq!(
            range(&cache, &files[i], 0, 4096).data().unwrap(),
            [i as u8; 4096]
        );
    }
    assert_eq!(cache.stats().objects, 2);
    assert_eq!(cache.stats().evictions, 1);
    let before = cache.stats();
    range(&cache, &files[1], 0, 4096);
    assert_eq!(cache.stats().hits, before.hits + 1);
    // The older empty entry retained its admission throughout eviction.
    range(&cache, &files[0], 0, 4096);
    range(&cache, &files[0], 0, 4096);
    assert_eq!(cache.stats().hits, before.hits + 2);
    assert_eq!(cache.stats().evictions, 2);
}

#[test]
fn oversized_scan_keeps_resident_hits_without_refilling_on_reopen() {
    const N: usize = 1 << 20;
    let tmp = tempfile::tempdir().unwrap();
    let paths = (0..6)
        .map(|i| tmp.path().join(i.to_string()))
        .collect::<Vec<_>>();
    for (i, path) in paths.iter().enumerate() {
        fs::write(path, vec![i as u8; N]).unwrap();
    }
    let cache = builder(tmp.path())
        .max_disk_bytes(2 * N as u64)
        .build(vfsi_posix::local())
        .unwrap();
    for pass in 0..3 {
        let files = cache.vopen(&paths).unwrap();
        // The first pass plans every miss before any fill is charged.
        if pass == 0 {
            let results = cache
                .vread_ops(
                    files.iter().map(|f| ReadOp::range(f, 0, N)),
                    Default::default(),
                )
                .unwrap();
            for (i, row) in results.iter().enumerate() {
                assert_eq!(row.data().unwrap(), vec![i as u8; N]);
            }
        } else {
            for (i, f) in files.iter().enumerate() {
                assert_eq!(range(&cache, f, 0, N).data().unwrap(), vec![i as u8; N]);
            }
        }
        cache.vclose(files).unwrap();
        let stats = cache.stats();
        assert_eq!(stats.hits, pass * 2);
        assert_eq!(stats.evictions, 0);
        assert_eq!(stats.stored_bytes, 2 * N as u64);
        assert_eq!(stats.objects, 2);
        assert_eq!(stats.scan_bypasses, 4 * (pass + 1));
        assert_eq!(stats.inflight_bytes, 0);
    }
}

#[test]
fn contiguous_reads_bypass_pressure_but_random_misses_can_still_fill() {
    const N: usize = 64 << 10;
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("scan");
    let resident = tmp.path().join("resident");
    fs::write(&path, vec![9; 12 * N]).unwrap();
    fs::write(&resident, vec![7; N]).unwrap();
    let cache = builder(tmp.path())
        .max_disk_bytes(4 * N as u64)
        .build(vfsi_posix::local())
        .unwrap();
    let f = cache.open(path).unwrap();
    let h = cache.open(resident).unwrap();
    range(&cache, &h, 0, N);
    for i in 0..6 {
        assert_eq!(
            range(&cache, &f, (i * N) as u64, N).data().unwrap(),
            vec![9; N]
        );
    }
    assert_eq!(cache.stats().scan_bypasses, 3);
    assert_eq!(cache.stats().evictions, 0);
    assert_eq!(range(&cache, &h, 0, N).data().unwrap(), vec![7; N]);
    // Noncontiguous demand can displace the resident entry.
    for _ in 0..2 {
        range(&cache, &f, (10 * N) as u64, N);
    }
    assert_eq!(cache.stats().evictions, 1);
    assert_eq!(cache.stats().hits, 2);
}

#[test]
fn oversized_buffer_does_not_make_a_small_file_a_scan() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("small");
    fs::write(&path, [3; 4096]).unwrap();
    let cache = builder(tmp.path())
        .max_disk_bytes(4096)
        .build(vfsi_posix::local())
        .unwrap();
    let file = cache.open(path).unwrap();
    assert_eq!(range(&cache, &file, 0, 1 << 20).data().unwrap(), [3; 4096]);
    range(&cache, &file, 0, 4096);
    assert_eq!(cache.stats().scan_bypasses, 0);
    assert_eq!(cache.stats().hits, 1);
}

#[test]
fn large_cache_blocks_do_not_charge_small_files_for_unused_space() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("small");
    fs::write(&path, [5; 4096]).unwrap();
    let cache = builder(tmp.path())
        .block_size(1 << 20)
        .max_disk_bytes(128 << 10)
        .build(vfsi_posix::local())
        .unwrap();
    let file = cache.open(path).unwrap();
    for _ in 0..2 {
        assert_eq!(range(&cache, &file, 0, 4096).data().unwrap(), [5; 4096]);
    }
    assert_eq!(cache.stats().hits, 1);
    assert!(cache.stats().disk_bytes <= 128 << 10);
}

#[test]
fn simultaneous_first_opens_share_one_directory_but_only_one_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let gate = std::sync::Barrier::new(8);
    let open = || {
        gate.wait();
        builder(tmp.path()).build(vfsi_posix::local()).unwrap()
    };
    let clients = std::thread::scope(|scope| {
        let jobs: Vec<_> = (0..8).map(|_| scope.spawn(open)).collect();
        jobs.into_iter()
            .map(|job| job.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(
        clients.iter().filter(|fs| !fs.stats().busy_store).count(),
        1
    );
}

#[test]
fn fill_spanning_segments_marks_only_the_requested_blocks() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("span");
    fs::write(&path, vec![6; 1026 * 4096]).unwrap();
    let cache = builder(tmp.path()).build(vfsi_posix::local()).unwrap();
    let file = cache.open(path).unwrap();
    for _ in 0..2 {
        assert_eq!(
            range(&cache, &file, 511 * 4096, 514 * 4096).data().unwrap(),
            vec![6; 514 * 4096]
        );
    }
    for block in [510, 1025] {
        assert_eq!(
            range(&cache, &file, block * 4096, 4096).data().unwrap(),
            [6; 4096]
        );
    }
    assert_eq!(cache.stats().hits, 1);
    assert_eq!(cache.stats().source_reads, 3);
}
