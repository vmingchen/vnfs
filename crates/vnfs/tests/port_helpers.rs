#![cfg(all(feature = "auto", target_os = "linux"))]
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
};
use vfsi_sync::test_support::test_native_code;
use vnfs::IoResult;
use vnfs::helpers::{PathMapper, ResolvePath};
use vnfs::{directory::*, files::*, helpers::*, posix::*};

#[test]
fn mapping_preserves_final_links_and_rejects_escapes_and_destructive_dot_paths() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("file"), b"outside").unwrap();
    std::os::unix::fs::symlink(outside.path().join("file"), root.path().join("link")).unwrap();
    let session = PathMapper::new(root.path()).unwrap();
    assert_eq!(
        session
            .map(root.path().join("new"), ResolvePath::NoFollow)
            .unwrap(),
        Path::new("/new")
    );
    assert_eq!(
        session
            .map(root.path().join("link"), ResolvePath::NoFollow)
            .unwrap(),
        Path::new("/link")
    );
    assert_eq!(
        test_native_code(
            &(session
                .map(root.path().join("link"), ResolvePath::Follow)
                .unwrap_err())
        ),
        libc::EXDEV as u32
    );
    for suffix in ["/.", "/..", "/"] {
        let spelling = PathBuf::from(format!("{}{suffix}", root.path().display()));
        assert_eq!(
            session
                .map(spelling, ResolvePath::NoFollow)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
    }
    assert_eq!(session.local_path("/new").unwrap(), root.path().join("new"));
    assert!(session.local_path("/../outside").is_err());
}

#[test]
fn reverse_mapping_preserves_directory_only_spellings() {
    let root = tempfile::tempdir().unwrap();
    let mapper = PathMapper::new(root.path()).unwrap();
    std::fs::write(root.path().join("file"), b"data").unwrap();
    for prefix in ["", "/", "///"] {
        for suffix in ["/", "/."] {
            let spelling = format!("file{suffix}");
            let mapped = mapper.local_path(format!("{prefix}{spelling}")).unwrap();
            assert_eq!(
                mapped.as_os_str(),
                mapper.local_root().join(spelling).as_os_str()
            );
            assert_eq!(
                std::fs::metadata(mapped).unwrap_err().raw_os_error(),
                Some(libc::ENOTDIR)
            );
        }
    }
}

#[test]
fn mapping_rejects_nul_without_requiring_utf8() {
    use std::os::unix::ffi::OsStrExt;

    let root = tempfile::tempdir().unwrap();
    let mapper = PathMapper::new(root.path()).unwrap();
    let valid = mapper
        .local_root()
        .join(std::ffi::OsStr::from_bytes(b"name-\xff"));
    let invalid = root.path().join("bad\0name");
    let mapped = mapper.map(&valid, ResolvePath::NoFollow).unwrap();
    assert_eq!(mapper.local_path(mapped).unwrap(), valid);
    assert_eq!(
        mapper
            .map(&invalid, ResolvePath::NoFollow)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        mapper
            .map_many(&[valid, invalid], ResolvePath::NoFollow)
            .unwrap_err()
            .index(),
        Some(1)
    );
    assert_eq!(
        mapper.local_path("/bad\0name").unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn mount_discovery_and_auto_report_the_root_they_tried_to_resolve() {
    struct Root(PathBuf, std::cell::Cell<bool>);
    impl AsRef<Path> for Root {
        fn as_ref(&self) -> &Path {
            if self.1.replace(true) {
                Path::new("/")
            } else {
                &self.0
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let root = Root(dir.path().join("missing"), false.into());
    let error = vnfs::mounted::Auto::new(&root).unwrap_err();
    assert_eq!(
        vfsi_core::internal::errors::path(&error),
        Some(root.0.as_path())
    );
    for path in [root.0, PathBuf::from("relative")] {
        let expected = if path.is_absolute() {
            io::ErrorKind::NotFound
        } else {
            io::ErrorKind::InvalidInput
        };
        let root = Root(path, false.into());
        let error = vnfs::nfs::mount::NfsMount::discover(&root).unwrap_err();
        assert_eq!(error.kind(), expected);
        assert_eq!(
            vfsi_core::internal::errors::path(&error),
            Some(root.0.as_path())
        );
    }
}

#[test]
fn local_path_setup_errors_retain_the_original_io_source() {
    let root = tempfile::tempdir().unwrap();
    let missing = root.path().join("missing");
    for error in [
        PathMapper::new(&missing).unwrap_err(),
        vnfs::mounted::Auto::new(&missing).unwrap_err(),
        vnfs::nfs::mount::NfsMount::discover(&missing).unwrap_err(),
    ] {
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(
            vfsi_core::internal::errors::path(&(error)),
            Some(missing.as_path())
        );
        let source = std::error::Error::source(&error)
            .unwrap()
            .downcast_ref::<io::Error>()
            .unwrap();
        assert_eq!(source.raw_os_error(), Some(libc::ENOENT));
    }
}

#[test]
fn writer_bridge_preserves_custom_error_kind_and_source_without_replay() {
    struct Writer(io::ErrorKind, usize);
    impl Write for Writer {
        fn write(&mut self, _: &[u8]) -> IoResult<usize> {
            self.1 += 1;
            Err(io::Error::new(self.0, "writer-specific diagnostic"))
        }
        fn flush(&mut self) -> IoResult<()> {
            panic!("helper must not flush caller's writer")
        }
    }
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    fs.write("/source", b"data").unwrap();
    for kind in [io::ErrorKind::TimedOut, io::ErrorKind::PermissionDenied] {
        let mut writer = Writer(kind, 0);
        let error = copy_to_writer(&fs, "/source", &mut writer, StreamOptions::new()).unwrap_err();
        assert_eq!(error.kind(), kind);
        assert_eq!(
            vfsi_core::native_status(&(error)),
            None,
            "do not fabricate an OS errno"
        );
        assert_eq!(
            vfsi_core::internal::errors::operation(&(error)),
            Some("copy_to_writer")
        );
        assert_eq!(
            vfsi_core::internal::errors::path(&(error)),
            Some(Path::new("/source"))
        );
        let source = std::error::Error::source(&error)
            .unwrap()
            .downcast_ref::<io::Error>()
            .unwrap();
        assert_eq!(source.kind(), kind);
        assert_eq!(source.to_string(), "writer-specific diagnostic");
        assert_eq!(writer.1, 1, "failed output must not be replayed");
    }
}

#[test]
fn writer_bridge_handles_short_writes_and_never_replays_failed_output() {
    struct Writer {
        bytes: Vec<u8>,
        fail_after: usize,
        calls: usize,
    }
    impl Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> IoResult<usize> {
            self.calls += 1;
            if self.bytes.len() == self.fail_after {
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            }
            let n = bytes.len().min(2).min(self.fail_after - self.bytes.len());
            self.bytes.extend_from_slice(&bytes[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> IoResult<()> {
            panic!("helper must not flush caller's writer")
        }
    }
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    fs.write("/source", b"0123456789").unwrap();
    let mut ok = Writer {
        bytes: vec![],
        fail_after: usize::MAX,
        calls: 0,
    };
    assert_eq!(
        copy_to_writer(
            &fs,
            "/source",
            &mut ok,
            StreamOptions::new().with_chunk_size(std::num::NonZeroUsize::new(3).unwrap())
        )
        .unwrap(),
        10
    );
    assert_eq!(ok.bytes, b"0123456789");
    let mut bad = Writer {
        bytes: vec![],
        fail_after: 4,
        calls: 0,
    };
    let err = copy_to_writer(
        &fs,
        "/source",
        &mut bad,
        StreamOptions::new().with_chunk_size(std::num::NonZeroUsize::new(3).unwrap()),
    )
    .unwrap_err();
    assert_eq!(test_native_code(&(err)), libc::ENOSPC as u32);
    assert_eq!(bad.bytes, b"0123");
    assert_eq!(bad.calls, 4);
}

#[test]
fn ordered_recovery_retains_only_undelivered_subtrees_in_visit_order() {
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    for p in ["/a", "/a/first", "/a/last", "/b"] {
        fs.mkdir(p).unwrap();
    }
    fs.write("/a/first/file", b"x").unwrap();
    let mut visited = vec![];
    let failure = fs
        .walk_ordered_recoverable(
            "/",
            ListDirOptions::new()
                .with_max_entries(5)
                .with_fields(Attributes::MODE),
            |a, b| a.path().cmp(b.path()),
            |_| true,
            |listing, _| {
                visited.push(listing.path);
                Ok(WalkControl::Continue)
            },
        )
        .unwrap_err();
    assert_eq!(visited, [Path::new("/"), Path::new("/a")]);
    assert_eq!(failure.error.kind(), io::ErrorKind::FileTooLarge);
    assert_eq!(
        failure.remaining,
        [Path::new("/a/first"), Path::new("/a/last"), Path::new("/b")]
    );

    let failure = fs
        .walk_ordered_recoverable(
            "/",
            ListDirOptions::new().with_fields(Attributes::MODE),
            |a, b| a.path().cmp(b.path()),
            |_| true,
            |_, _| Err(io::Error::other("output failed")),
        )
        .unwrap_err();
    assert!(failure.remaining.is_empty());
}

#[test]
fn ordered_walk_preserves_sorting_prunes_before_io_and_callbacks_are_unlocked() {
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    for p in ["/a", "/b", "/b/skipped", "/prune", "/empty"] {
        fs.mkdir(p).unwrap();
    }
    fs.write("/a/file", b"x").unwrap();
    fs.symlink("/a", "/link").unwrap();
    let mut paths = Vec::new();
    let completion = fs
        .walk_ordered(
            "/",
            ListDirOptions::new().with_fields(Attributes::MODE),
            |a, b| b.path().cmp(a.path()),
            |entry| {
                if entry.path() == Path::new("/prune") {
                    // A prefetch would fail if it tried to list this now-missing child.
                    std::fs::remove_dir(root.path().join("prune")).unwrap();
                    false
                } else {
                    true
                }
            },
            |listing, depth| {
                assert!(fs.attrs(&listing.path).unwrap().is_dir());
                assert_eq!(depth, usize::from(listing.path != Path::new("/")));
                // Skipping /b must discard its staged child but retain /a.
                let skip = listing.path == Path::new("/b");
                paths.push(listing.path);
                Ok(if skip {
                    WalkControl::SkipSubtree
                } else {
                    WalkControl::Continue
                })
            },
        )
        .unwrap();
    assert_eq!(completion, TraversalCompletion::Complete);
    assert_eq!(paths, ["/", "/empty", "/b", "/a"].map(PathBuf::from));
}

#[test]
fn ordered_walk_stop_skip_and_limits_are_not_silent_truncation() {
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    fs.mkdir("/child").unwrap();
    fs.write("/child/file", b"x").unwrap();
    fs.symlink("/child", "/link").unwrap();
    assert!(
        fs.walk_ordered(
            "/link",
            ListDirOptions::new()
                .with_recursive(true)
                .with_fields(Attributes::MODE),
            |a, b| a.path().cmp(b.path()),
            |_| true,
            |_, _| panic!("symlink root must not be followed")
        )
        .is_err()
    );
    fs.remove_file("/link").unwrap();
    for control in [WalkControl::Stop, WalkControl::SkipSubtree] {
        let mut calls = 0;
        let status = fs
            .walk_ordered(
                "/",
                ListDirOptions::new()
                    .with_recursive(true)
                    .with_fields(Attributes::MODE),
                |a, b| a.path().cmp(b.path()),
                |_| true,
                |listing, _| {
                    calls += 1;
                    assert_eq!(listing.path, Path::new("/"));
                    std::fs::remove_file(root.path().join("child/file")).ok();
                    std::fs::remove_dir(root.path().join("child")).unwrap();
                    Ok(control)
                },
            )
            .unwrap();
        assert_eq!(calls, 1);
        assert_eq!(
            status,
            if control == WalkControl::Stop {
                TraversalCompletion::Stopped
            } else {
                TraversalCompletion::Complete
            }
        );
        fs.mkdir("/child").unwrap();
    }
    let mut calls = 0;
    assert_eq!(
        test_native_code(
            &(fs.walk_ordered(
                "/",
                ListDirOptions::new()
                    .with_recursive(true)
                    .with_max_entries(1)
                    .with_fields(Attributes::MODE),
                |a, b| a.path().cmp(b.path()),
                |_| false,
                |_, _| {
                    calls += 1;
                    Ok(WalkControl::Continue)
                }
            )
            .unwrap_err())
        ),
        libc::EFBIG as u32
    );
    assert_eq!(calls, 0);
    assert_eq!(
        test_native_code(
            &(fs.walk_ordered(
                "/",
                ListDirOptions::new()
                    .with_recursive(true)
                    .with_max_path_bytes(1)
                    .with_fields(Attributes::MODE),
                |a, b| a.path().cmp(b.path()),
                |_| false,
                |_, _| panic!("over-budget snapshot must not be delivered")
            )
            .unwrap_err())
        ),
        libc::EFBIG as u32
    );
}

#[test]
fn ordered_walk_depth_zero_delivers_root_and_limits_descent_only() {
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    fs.write("/file", b"x").unwrap();

    for truncate in [false, true] {
        let mut listings = Vec::new();
        let completion = fs
            .walk_ordered(
                "/",
                ListDirOptions::new()
                    .with_recursive(true)
                    .with_max_depth(vfsi_core::api::DepthLimit::new(0).expect("finite depth"))
                    .with_truncate_at_max_depth(truncate)
                    .with_fields(Attributes::MODE),
                |a, b| a.path().cmp(b.path()),
                |_| true,
                |listing, depth| {
                    listings.push((listing.path, depth, listing.entries));
                    Ok(WalkControl::Continue)
                },
            )
            .unwrap();
        assert_eq!(completion, TraversalCompletion::Complete);
        assert_eq!(listings.len(), 1);
        assert_eq!(listings[0].0, Path::new("/"));
        assert_eq!(listings[0].1, 0);
        assert_eq!(listings[0].2.len(), 1);
        assert_eq!(listings[0].2[0].path(), Path::new("/file"));
    }

    fs.mkdir("/child").unwrap();
    let mut strict_listings = Vec::new();
    let error = fs
        .walk_ordered(
            "/",
            ListDirOptions::new()
                .with_recursive(true)
                .with_max_depth(vfsi_core::api::DepthLimit::new(0).expect("finite depth"))
                .with_fields(Attributes::MODE),
            |a, b| a.path().cmp(b.path()),
            |_| true,
            |listing, depth| {
                strict_listings.push((listing.path, depth, listing.entries));
                Ok(WalkControl::Continue)
            },
        )
        .unwrap_err();
    assert_eq!(test_native_code(&(error)), libc::EFBIG as u32);
    assert_eq!(strict_listings.len(), 1);
    assert_eq!(strict_listings[0].1, 0);

    let mut truncated_listings = Vec::new();
    let completion = fs
        .walk_ordered(
            "/",
            ListDirOptions::new()
                .with_recursive(true)
                .with_max_depth(vfsi_core::api::DepthLimit::new(0).expect("finite depth"))
                .with_truncate_at_max_depth(true)
                .with_fields(Attributes::MODE),
            |a, b| a.path().cmp(b.path()),
            |_| true,
            |listing, depth| {
                truncated_listings.push((listing.path, depth, listing.entries));
                Ok(WalkControl::Continue)
            },
        )
        .unwrap();
    assert_eq!(completion, TraversalCompletion::Complete);
    assert_eq!(truncated_listings.len(), 1);
    assert_eq!(truncated_listings[0].1, 0);
    assert_eq!(truncated_listings[0].2.len(), 2);
}

#[test]
fn ordered_walk_rejects_replaced_children_and_ancestors() {
    for (victim, target, outside) in [
        ("/tree/child", "../outside", "/outside"),
        ("/tree", "outside", "/outside/child"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let fs = Posix::new(root.path()).unwrap();
        fs.create_dir_all("/tree/child").unwrap();
        fs.create_dir_all(outside).unwrap();
        fs.write(format!("{outside}/secret"), b"must not traverse")
            .unwrap();
        let mut changed = false;
        let mut escaped = false;
        let result = fs.walk_ordered(
            "/tree",
            ListDirOptions::new(),
            |a, b| a.path().cmp(b.path()),
            |_| true,
            |listing, _| {
                for entry in &listing.entries {
                    if entry.path() == Path::new("/tree/child") && !changed {
                        fs.rename(victim, "/saved")?;
                        fs.symlink(target, victim)?;
                        changed = true;
                    }
                    escaped |= entry.path().ends_with("secret");
                }
                Ok(WalkControl::Continue)
            },
        );
        assert!(changed);
        assert!(!escaped, "followed replacement of {victim}");
        assert!(result.is_err());
    }
}

#[test]
fn ordered_walk_preserves_the_input_roots_component_policy() {
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    fs.create_dir_all("/real/tree").unwrap();
    fs.write("/real/tree/file", b"x").unwrap();
    fs.symlink("real", "/alias").unwrap();
    for allow in [false, true] {
        let mut pages = Vec::new();
        let result = fs.walk_ordered(
            "/alias/tree",
            ListDirOptions::new().with_allow_symlink_components(allow),
            |a, b| a.path().cmp(b.path()),
            |_| true,
            |listing, depth| {
                assert_eq!(depth, 0);
                pages.push(listing);
                Ok(WalkControl::Continue)
            },
        );
        if allow {
            assert_eq!(result.unwrap(), TraversalCompletion::Complete);
            assert_eq!(pages.len(), 1);
            assert_eq!(pages[0].path, Path::new("/alias/tree"));
            assert_eq!(pages[0].entries[0].path(), Path::new("/alias/tree/file"));
        } else {
            assert!(result.is_err());
            assert!(pages.is_empty());
        }
    }
}

#[test]
fn nofollow_batches_reuse_mapped_parents_without_admitting_root_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("mount");
    std::fs::create_dir_all(root.join("nested")).unwrap();
    std::os::unix::fs::symlink("nested", root.join("alias")).unwrap();
    let mapper = PathMapper::new(&root).unwrap();
    let paths = [
        root.clone(),
        root.join("alias/a"),
        root.join("top"),
        root.join("alias/b"),
        temp.path().join("outside"),
    ];
    assert_eq!(
        mapper.map_many(&paths[..4], ResolvePath::NoFollow).unwrap(),
        ["/", "/nested/a", "/top", "/nested/b"].map(PathBuf::from)
    );
    let error = mapper.map_many(&paths, ResolvePath::NoFollow).unwrap_err();
    assert_eq!(error.index(), Some(4));
    assert_eq!(error.cause().raw_os_error(), Some(libc::EXDEV));
}

#[test]
fn cohort_mapping_matches_scalar_mapping_and_rejects_links_escapes_and_dot_operands() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("file"), b"x").unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
    let mapper = PathMapper::new(root.path()).unwrap();
    let paths = [
        root.path().join("file"),
        root.path().join("new"),
        root.path().join("file"),
    ];
    let expected: Vec<_> = paths
        .iter()
        .map(|p| mapper.map(p, ResolvePath::NoFollow).unwrap())
        .collect();
    assert_eq!(
        mapper.map_many(&paths, ResolvePath::NoFollow).unwrap(),
        expected
    );
    let roots = [root.path().to_path_buf(), root.path().join("escape")];
    assert_eq!(
        mapper.map_many(&roots, ResolvePath::NoFollow).unwrap(),
        [PathBuf::from("/"), PathBuf::from("/escape")]
    );
    assert_eq!(
        mapper.map(root.path(), ResolvePath::NoFollow).unwrap(),
        Path::new("/")
    );
    for bad in [root.path().join("escape/child"), root.path().join("file/.")] {
        let error = mapper
            .map_many(&[paths[0].clone(), bad], ResolvePath::NoFollow)
            .unwrap_err();
        assert_eq!(error.index(), Some(1));
    }
    assert!(
        mapper
            .map_many(&[root.path().join("new")], ResolvePath::Follow)
            .is_err()
    );
}

#[test]
fn multiple_writers_stream_heterogeneous_files_through_one_vector() {
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    let payloads = [vec![], vec![3; 7], vec![5; 31]];
    for (index, payload) in payloads.iter().enumerate() {
        fs.write(format!("/f{index}"), payload).unwrap();
    }
    let mut writers = [Vec::new(), Vec::new(), Vec::new()];
    let sizes = copy_to_writers(
        &fs,
        &["/f0", "/f1", "/f2"],
        &mut writers,
        StreamOptions::new().with_chunk_size(std::num::NonZeroUsize::new(3).unwrap()),
    )
    .unwrap();
    assert_eq!(sizes, [0, 7, 31]);
    assert_eq!(writers, payloads);

    let error =
        copy_to_writers(&fs, &["/missing"], &mut writers, StreamOptions::new()).unwrap_err();
    assert_eq!(
        test_native_code(error.cause()),
        libc::EINVAL as u32,
        "shape validation must precede opening sources"
    );
    assert!(
        copy_to_writers(
            &fs,
            &[] as &[&str],
            &mut [] as &mut [Vec<u8>],
            StreamOptions::new()
        )
        .unwrap()
        .is_empty()
    );
}

#[test]
fn writer_errors_name_the_opened_source_for_both_schedules() {
    struct Source(std::cell::Cell<bool>);
    impl AsRef<Path> for Source {
        fn as_ref(&self) -> &Path {
            Path::new(if self.0.replace(true) {
                "/wrong"
            } else {
                "/source"
            })
        }
    }
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    fs.write("/source", b"data").unwrap();
    let ordered = WriterCopyOptions::new();
    for options in [
        ordered,
        ordered.with_round_robin(std::num::NonZeroUsize::new(4).unwrap()),
    ] {
        let error = copy_to_writers(
            &fs,
            &[Source(false.into())],
            &mut [&mut [0u8; 1][..]],
            options,
        )
        .unwrap_err();
        assert_eq!(error.index(), Some(0));
        assert_eq!(
            vfsi_core::internal::errors::path(error.cause()),
            Some(Path::new("/source"))
        );
        assert_eq!(error.cause().kind(), io::ErrorKind::WriteZero);
    }
}

#[test]
fn multiple_writers_preserve_write_error_and_never_replay_partial_output() {
    struct Limited {
        bytes: Vec<u8>,
        remaining: usize,
    }
    impl Write for Limited {
        fn write(&mut self, data: &[u8]) -> IoResult<usize> {
            if self.remaining == 0 {
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            }
            let count = data.len().min(self.remaining);
            self.bytes.extend_from_slice(&data[..count]);
            self.remaining -= count;
            Ok(count)
        }
        fn flush(&mut self) -> IoResult<()> {
            panic!("helper must not flush");
        }
    }
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    fs.write("/a", b"first").unwrap();
    fs.write("/b", b"second").unwrap();
    let mut writers = [
        Limited {
            bytes: Vec::new(),
            remaining: 20,
        },
        Limited {
            bytes: Vec::new(),
            remaining: 2,
        },
    ];
    let error = copy_to_writers(
        &fs,
        &["/a", "/b"],
        &mut writers,
        StreamOptions::new().with_chunk_size(std::num::NonZeroUsize::new(3).unwrap()),
    )
    .unwrap_err();
    assert_eq!(test_native_code(error.cause()), libc::ENOSPC as u32);
    assert_eq!(error.index(), Some(1));
    assert_eq!(
        vfsi_core::internal::errors::operation(error.cause()),
        Some("copy_to_writers")
    );
    assert_eq!(writers[0].bytes, b"first");
    assert_eq!(writers[1].bytes, b"se");
}

#[test]
fn partial_mapping_keeps_slots_and_skips_empty_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let mapper = PathMapper::new(root.path()).unwrap();
    let valid = root.path().join("item");
    let bad = root.path().join("..");
    let result = mapper
        .map_each(&[&bad, &valid, &bad, &valid, &bad], ResolvePath::NoFollow)
        .dispatch(|paths| {
            assert_eq!(paths, [Path::new("/item"), Path::new("/item")]);
            Ok(vec![Ok(7), Ok(9)])
        })
        .unwrap();
    assert_eq!(result.len(), 5);
    for i in [0, 2, 4] {
        assert_eq!(
            result[i].as_ref().unwrap_err().state(),
            vfsi_core::FailureState::NotAttempted
        );
    }
    assert_eq!(result[1].as_ref().unwrap(), &7);
    assert_eq!(result[3].as_ref().unwrap(), &9);
    assert!(
        mapper
            .map_each(&[&bad], ResolvePath::NoFollow)
            .dispatch::<()>(|_| panic!())
            .unwrap()[0]
            .is_err()
    );
    for count in [0, 1, 3] {
        let slots = mapper
            .map_each(&[&bad, &valid, &bad, &valid], ResolvePath::NoFollow)
            .dispatch(|_| Ok((0..count).map(|_| Ok(7)).collect()))
            .unwrap();
        assert_eq!(slots.len(), 4);
        for (i, slot) in slots.into_iter().enumerate() {
            if i % 2 == 0 {
                assert_eq!(
                    slot.unwrap_err().state(),
                    vfsi_core::FailureState::NotAttempted
                );
            } else if count == 1 && i == 1 {
                assert_eq!(slot.unwrap(), 7);
            } else {
                let error = slot.unwrap_err();
                assert_eq!(error.state(), vfsi_core::FailureState::Unknown);
                assert_eq!(
                    vfsi_core::transport_kind(error.cause()),
                    Some(vfsi_core::TransportKind::InvalidReply)
                );
            }
        }
    }
    assert!(
        mapper
            .map_each(&[&valid, &bad], ResolvePath::NoFollow)
            .dispatch::<()>(|_| Err(io::Error::other("global")))
            .is_err()
    );
}

#[test]
fn operand_paths_keep_raw_spelling_and_final_symlink_policy() {
    use std::os::unix::ffi::OsStrExt;
    let root = tempfile::tempdir().unwrap();
    let link = root.path().join("link");
    std::os::unix::fs::symlink(root.path(), &link).unwrap();
    assert_eq!(
        ResolvePath::NoFollow.split_operand(&link).unwrap().1,
        Path::new("/link")
    );
    assert_eq!(
        ResolvePath::Follow.split_operand(&link).unwrap().1,
        Path::new("/")
    );
    let typed = Path::new("./a//");
    let paths = OperandPaths::new(typed, Path::new("/a"));
    assert_eq!(
        paths.render(Path::new("/a")).unwrap().as_os_str(),
        typed.as_os_str()
    );
    let raw = std::ffi::OsStr::from_bytes(b"\xff");
    assert_eq!(
        paths
            .render(&Path::new("/a").join(raw))
            .unwrap()
            .as_os_str(),
        typed.join(raw).as_os_str()
    );
    for (root, child) in [("/", "/file"), ("/a/", "/a/file"), ("/a", "/a//file")] {
        let paths = OperandPaths::new(typed, Path::new(root));
        assert_eq!(
            paths.render(Path::new(child)).unwrap().as_os_str(),
            typed.join("file").as_os_str()
        );
    }
    for path in ["/b", "/aa", "/aa/file", "/a/..", "/a/../a", "/a/b\0"] {
        assert!(paths.render(Path::new(path)).is_err());
    }
}

#[test]
fn lazy_writers_create_empty_outputs_and_retain_global_indices_without_replay() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("data"), b"x").unwrap();
    std::fs::write(root.path().join("empty"), b"").unwrap();
    let fs = Posix::new(root.path()).unwrap();
    for options in [
        WriterCopyOptions::new(),
        WriterCopyOptions::new().with_round_robin(std::num::NonZeroUsize::new(1).unwrap()),
    ] {
        let opened = std::cell::RefCell::new(Vec::new());
        let open = |i: usize| {
            opened.borrow_mut().push(i);
            if i == 33 {
                return Err(io::ErrorKind::Interrupted.into());
            }
            Ok(Vec::<u8>::new())
        };
        let mut finished = Vec::new();
        let result = copy_with_writers(&fs, &["empty", "data"], options, open, |i, w| {
            finished.push((i, w));
            Ok(())
        });
        assert_eq!(result.unwrap(), [0, 1]);
        assert_eq!(finished, [(0, Vec::new()), (1, b"x".to_vec())]);
        opened.borrow_mut().clear();
        assert!(copy_with_writers(&fs, &["missing"], options, open, |_, _| Ok(())).is_err());
        assert!(opened.borrow().is_empty());
        let err = copy_with_writers(&fs, &["data"; 34], options, open, |_, _| Ok(())).unwrap_err();
        assert_eq!(err.index(), Some(33));
        assert_eq!(*opened.borrow(), (0..34).collect::<Vec<_>>());
    }
}
