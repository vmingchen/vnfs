#![cfg(all(feature = "posix", target_os = "linux"))]

use std::{num::NonZeroUsize, ops::ControlFlow, path::Path};
use vnfs::ScalarExt;
use vnfs::{
    VfsiExt,
    directory::{WalkControl, WalkEventKind, WalkOptions},
    posix::Posix,
};

fn tree() -> WalkOptions {
    WalkOptions::tree()
        .with_include_root(true)
        .with_sort_by_name(true)
}

fn paths(fs: &Posix, root: &str, options: WalkOptions) -> vnfs::IoResult<Vec<String>> {
    let mut names = vec![];
    fs.walk(root, options, |e| {
        assert_eq!(e.kind, WalkEventKind::Entry);
        names.push(e.entry.path().display().to_string());
        Ok(WalkControl::Continue)
    })?;
    Ok(names)
}

#[test]
fn depth_range_postorder_and_custom_sort() {
    let tmp = tempfile::tempdir().unwrap();
    let fs = Posix::new(tmp.path()).unwrap();
    fs.create_dir_all("/r/a/b").unwrap();
    fs.write("/r/a/b/file", b"").unwrap();
    fs.write("/r/z", b"").unwrap();
    assert_eq!(
        paths(&fs, "/r", tree().with_max_entry_depth(0)).unwrap(),
        ["/r"]
    );
    assert_eq!(
        paths(&fs, "/r", tree().with_min_depth(1).with_max_entry_depth(2)).unwrap(),
        ["/r/a", "/r/a/b", "/r/z"]
    );
    assert_eq!(
        paths(&fs, "/r", WalkOptions::tree().with_min_depth(3)).unwrap(),
        ["/r/a/b/file"]
    );
    assert_eq!(
        paths(&fs, "/r", tree().with_contents_first(true)).unwrap(),
        ["/r/a/b/file", "/r/a/b", "/r/a", "/r/z", "/r"]
    );
    assert_eq!(paths(&fs, "/r/z", tree()).unwrap(), ["/r/z"]);
    let mut seen = vec![];
    fs.walk_by(
        "/r",
        tree().with_same_file_system(true),
        |a, b| b.file_name().cmp(&a.file_name()),
        |e| {
            seen.push(e.entry.path().display().to_string());
            Ok(if e.depth == 1 {
                WalkControl::SkipSiblings
            } else {
                WalkControl::Continue
            })
        },
    )
    .unwrap();
    assert_eq!(seen, ["/r", "/r/z"]);
}

#[test]
fn follow_policies_preserve_link_paths_and_detect_only_active_cycles() {
    let tmp = tempfile::tempdir().unwrap();
    let fs = Posix::new(tmp.path()).unwrap();
    fs.create_dir_all("/r/a/nested").unwrap();
    fs.write("/r/a/nested/file", b"").unwrap();
    fs.symlink("r", "/root").unwrap();
    fs.symlink("a", "/r/link").unwrap();
    assert_eq!(
        paths(&fs, "/root", tree().with_follow_links(true)).unwrap(),
        ["/root"]
    );
    let opts = tree().with_follow_root_links(true);
    assert_eq!(
        paths(&fs, "/root", opts).unwrap(),
        [
            "/root",
            "/root/a",
            "/root/a/nested",
            "/root/a/nested/file",
            "/root/link"
        ]
    );
    let opts = opts.with_follow_links(true);
    assert_eq!(
        paths(&fs, "/r", opts).unwrap(),
        [
            "/r",
            "/r/a",
            "/r/a/nested",
            "/r/a/nested/file",
            "/r/link",
            "/r/link/nested",
            "/r/link/nested/file"
        ]
    );
    fs.symlink("..", "/r/a/loop").unwrap();
    fs.symlink("missing", "/r/broken").unwrap();
    assert_eq!(
        vfsi_core::internal::errors::to_errno(&paths(&fs, "/r", opts).unwrap_err()),
        libc::ELOOP
    );
    let mut errors = vec![];
    let mut links = vec![];
    fs.walk_with_errors(
        "/r",
        opts,
        |e| {
            if e.path_is_symlink {
                assert!(e.entry.attrs().is_dir());
                links.push(e.entry.path().display().to_string());
            }
            Ok(WalkControl::Continue)
        },
        |path, depth, error| {
            errors.push((
                path.display().to_string(),
                depth,
                vfsi_core::internal::errors::to_errno(&error),
            ));
            Ok(ControlFlow::Continue(()))
        },
    )
    .unwrap();
    assert_eq!(links, ["/r/link"]);
    assert_eq!(
        errors,
        [
            ("/r/a/loop".into(), 2, libc::ELOOP),
            ("/r/broken".into(), 1, libc::ENOENT),
            ("/r/link/loop".into(), 2, libc::ELOOP)
        ]
    );
}

#[test]
fn removed_root_is_not_opened_after_pruning() {
    for skip in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let fs = Posix::new(tmp.path()).unwrap();
        fs.create_dir_all("/r").unwrap();
        let result = fs.walk("/r", tree(), |e| {
            assert_eq!(e.depth, 0);
            std::fs::remove_dir(tmp.path().join("r"))?;
            Ok(if skip {
                WalkControl::SkipSubtree
            } else {
                WalkControl::Continue
            })
        });
        if skip {
            result.unwrap();
        } else {
            assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::NotFound);
        }
    }
}

#[test]
fn replaced_child_is_never_followed_after_yield_and_errors_keep_siblings() {
    for limit in [1, 64] {
        for skip in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let fs = Posix::new(tmp.path()).unwrap();
            fs.create_dir_all("/r/a").unwrap();
            fs.create_dir_all("/r/b").unwrap();
            fs.write("/r/z", b"").unwrap();
            fs.create_dir_all("/outside").unwrap();
            fs.write("/outside/secret", b"").unwrap();
            let mut seen = vec![];
            let mut errors = Vec::new();
            fs.walk_with_errors(
                "/r",
                tree().with_max_open(NonZeroUsize::new(limit).unwrap()),
                |e| {
                    let path = e.entry.path();
                    seen.push(path.display().to_string());
                    if path == Path::new("/r/b") {
                        std::fs::remove_dir(tmp.path().join("r/b"))?;
                        std::os::unix::fs::symlink("../outside", tmp.path().join("r/b"))?;
                        if skip {
                            return Ok(WalkControl::SkipSubtree);
                        }
                    }
                    Ok(WalkControl::Continue)
                },
                |path, depth, _| {
                    errors.push((path.to_owned(), depth));
                    Ok(ControlFlow::Continue(()))
                },
            )
            .unwrap();
            assert_eq!(seen, ["/r", "/r/a", "/r/b", "/r/z"]);
            if skip {
                assert!(errors.is_empty());
            } else {
                assert_eq!(errors, [(Path::new("/r/b").to_owned(), 1)]);
            }
        }
    }
}

#[test]
fn strict_walk_rejects_conflicting_link_options_before_delivery() {
    let tmp = tempfile::tempdir().unwrap();
    let fs = Posix::new(tmp.path()).unwrap();
    for opts in [
        tree().with_follow_links(true),
        tree().with_follow_root_links(true),
    ] {
        let error = fs
            .walk("/", opts.with_allow_symlink_components(false), |_| {
                panic!("unexpected event")
            })
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }
}

#[test]
fn same_file_system_reports_a_followed_mount_without_listing_it() {
    let tmp = tempfile::tempdir().unwrap();
    let fs = Posix::new("/").unwrap();
    std::os::unix::fs::symlink("/proc", tmp.path().join("proc")).unwrap();
    let opts = tree()
        .with_follow_links(true)
        .with_same_file_system(true)
        .with_max_entries(2);
    let mut events = vec![];
    fs.walk(tmp.path(), opts, |event| {
        events.push((
            event.relative_path().to_owned(),
            event.entry.attrs().fs_id().unwrap(),
        ));
        Ok(WalkControl::Continue)
    })
    .unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].0, Path::new(""));
    assert_eq!(events[1].0, Path::new("proc"));
    assert_ne!(events[0].1, events[1].1);
}

#[test]
fn hidden_names_and_relative_paths_are_byte_preserving() {
    use std::os::unix::ffi::OsStrExt;
    let tmp = tempfile::tempdir().unwrap();
    let fs = Posix::new(tmp.path()).unwrap();
    let name = std::ffi::OsStr::from_bytes(b".hidden-\xff");
    fs.create_dir_all("/r/d").unwrap();
    let relative = Path::new("d").join(name);
    fs.write(Path::new("/r").join(&relative), b"").unwrap();
    let mut seen = 0;
    fs.walk("/r", tree().with_min_depth(2), |e| {
        assert!(e.is_hidden());
        assert_eq!(e.relative_path(), relative);
        seen += 1;
        Ok(WalkControl::Continue)
    })
    .unwrap();
    assert_eq!(seen, 1);
    assert!(paths(&fs, "/r", tree().with_min_depth(2).with_max_entries(2)).is_err());
}

#[test]
fn replacing_root_during_enter_never_redirects_descent() {
    for follow in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let fs = Posix::new(tmp.path()).unwrap();
        fs.create_dir_all("/r").unwrap();
        fs.create_dir_all("/outside").unwrap();
        fs.write("/outside/secret", b"").unwrap();
        let mut errors = vec![];
        let mut events = vec![];
        fs.walk_with_errors(
            "/r",
            tree().with_enter_leave(true).with_follow_links(follow),
            |e| {
                assert_eq!(e.depth, 0);
                events.push(e.kind);
                if e.kind == WalkEventKind::Enter {
                    std::fs::rename(tmp.path().join("r"), tmp.path().join("saved"))?;
                    std::os::unix::fs::symlink("outside", tmp.path().join("r"))?;
                }
                Ok(WalkControl::Continue)
            },
            |path, depth, _| {
                errors.push((path.to_owned(), depth));
                Ok(ControlFlow::Continue(()))
            },
        )
        .unwrap();
        assert_eq!(events, [WalkEventKind::Enter, WalkEventKind::Leave]);
        assert_eq!(errors, [(Path::new("/r").to_owned(), 0)]);
    }
}

#[test]
fn entry_only_filters_prune_before_child_io_in_both_orders() {
    for sort in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let fs = Posix::new(tmp.path()).unwrap();
        fs.create_dir_all("/r/.hidden").unwrap();
        fs.write("/r/.hidden/skip", b"").unwrap();
        fs.write("/r/show", b"").unwrap();
        let mut seen = vec![];
        fs.walk("/r", WalkOptions::tree().with_sort_by_name(sort), |e| {
            if e.is_hidden() {
                std::fs::remove_dir_all(tmp.path().join("r/.hidden"))?;
                return Ok(WalkControl::SkipSubtree);
            }
            seen.push(e.relative_path().to_owned());
            Ok(WalkControl::Continue)
        })
        .unwrap();
        assert_eq!(seen, [Path::new("show")]);
    }
}

#[test]
fn followed_directory_link_retargeted_by_visitor_does_not_redirect_descent() {
    let tmp = tempfile::tempdir().unwrap();
    let fs = Posix::new(tmp.path()).unwrap();
    fs.create_dir_all("/original").unwrap();
    fs.create_dir_all("/other").unwrap();
    fs.write("/other/unexpected", b"").unwrap();
    fs.create_dir_all("/r").unwrap();
    fs.symlink("../original", "/r/link").unwrap();
    let mut seen = vec![];
    let result = fs.walk("/r", tree().with_follow_links(true), |event| {
        seen.push(event.relative_path().to_owned());
        if event.path_is_symlink {
            fs.remove("/r/link")?;
            fs.symlink("../other", "/r/link")?;
        }
        Ok(WalkControl::Continue)
    });
    assert_eq!(seen, [Path::new(""), Path::new("link")]);
    assert_eq!(
        vfsi_core::internal::errors::to_errno(&result.unwrap_err()),
        libc::ESTALE
    );
}

#[test]
fn cursor_limit_preserves_all_children_across_pages() {
    let tmp = tempfile::tempdir().unwrap();
    let fs = Posix::new(tmp.path()).unwrap();
    let mut expected = Vec::new();
    // Buffered walks request 128 entries per page.
    for index in 0..130 {
        let dir = format!("/r/d{index:03}");
        let file = format!("{dir}/file");
        fs.create_dir_all(&dir).unwrap();
        fs.write(&file, b"").unwrap();
        expected.extend([dir, file]);
    }
    let opts = tree()
        .with_include_root(false)
        .with_max_open(NonZeroUsize::MIN);
    assert_eq!(paths(&fs, "/r", opts).unwrap(), expected);
}

#[test]
fn peak_releases_consumed_entries_and_totals_remain_independent() {
    use vnfs::directory::WalkBudget;
    let tmp = tempfile::tempdir().unwrap();
    let fs = Posix::new(tmp.path()).unwrap();
    fs.create_dir_all("/a/b").unwrap();
    fs.write("/a/b/file", b"").unwrap();
    let options = tree()
        .with_total_budget(WalkBudget::new())
        .with_peak_budget(WalkBudget::new().with_max_entries(1).with_max_path_bytes(9));
    assert_eq!(
        paths(&fs, "/", options).unwrap(),
        ["/", "/a", "/a/b", "/a/b/file"]
    );
    assert_eq!(
        paths(&fs, "/", options.with_include_root(false)).unwrap(),
        ["/a", "/a/b", "/a/b/file"]
    );
    assert_eq!(
        paths(
            &fs,
            "/a/b",
            options.with_include_root(false).with_contents_first(true)
        )
        .unwrap(),
        ["/a/b/file"]
    );
    for bounded in [
        options.with_total_budget(WalkBudget::new().with_max_entries(3)),
        options.with_peak_budget(WalkBudget::new().with_max_path_bytes(8)),
        options.with_contents_first(true),
    ] {
        assert_eq!(
            paths(&fs, "/", bounded).unwrap_err().kind(),
            std::io::ErrorKind::FileTooLarge
        );
    }
    fs.write("/a/other", b"").unwrap();
    let mut seen = Vec::new();
    let mut failed = Vec::new();
    fs.walk_with_errors(
        "/",
        options,
        |e| {
            seen.push(e.entry.path().to_owned());
            Ok(WalkControl::Continue)
        },
        |path, depth, err| {
            assert_eq!(err.kind(), std::io::ErrorKind::FileTooLarge);
            failed.push((path.to_owned(), depth));
            Ok(ControlFlow::Continue(()))
        },
    )
    .unwrap();
    assert_eq!(seen, [Path::new("/"), Path::new("/a")]);
    assert_eq!(failed, [(Path::new("/a").to_owned(), 1)]);
    let mut ordered = Vec::new();
    fs.walk_results("/", options, |item| {
        match item {
            Ok(event) => ordered.push((event.entry.path().to_owned(), false)),
            Err(issue) => {
                assert!(issue.listing_too_large);
                assert_eq!(issue.depth, 1);
                ordered.push((issue.path.to_owned(), true));
            }
        }
        Ok(WalkControl::Continue)
    })
    .unwrap();
    assert_eq!(
        ordered,
        [
            (Path::new("/").to_owned(), false),
            (Path::new("/a").to_owned(), false),
            (Path::new("/a").to_owned(), true)
        ]
    );
}

#[test]
fn prefetch_preserves_skips_duplicates_and_independent_failures() {
    use vnfs::{directory::Attributes, files::PrefetchOptions};
    let tmp = tempfile::tempdir().unwrap();
    let fs = Posix::new(tmp.path()).unwrap();
    fs.write("/a", b"hi").unwrap();
    fs.write("/big", b"large").unwrap();
    fs.write("/empty", b"").unwrap();
    std::os::unix::fs::symlink("a", tmp.path().join("link")).unwrap();
    let opts = PrefetchOptions::new()
        .with_max_bytes_per_file(2)
        .with_max_total_bytes(4)
        .with_fields(Attributes::MTIME);
    let paths = ["/big", "/a", "/missing", "/link", "/a", "/a", "/empty", "/"];
    let files = fs.vprefetch(&paths, opts).unwrap();
    assert_eq!(files.len(), paths.len());
    let file = |i: usize| files[i].as_ref().unwrap();
    assert_eq!(file(0).attrs.len(), Some(5));
    file(0).attrs.require(Attributes::MTIME).unwrap();
    assert!(file(0).data.is_none());
    assert_eq!(file(1).data.as_deref(), Some(b"hi".as_slice()));
    assert!(files[2].is_err());
    assert!(file(3).attrs.is_symlink() && file(3).data.is_none());
    assert_eq!(file(4).data, file(1).data);
    assert!(file(5).data.is_none());
    assert_eq!(file(6).data, Some(vec![]));
    assert!(file(7).attrs.is_dir() && file(7).data.is_none());
    let entries = fs
        .list_with("/", Attributes::MODE | Attributes::SIZE)
        .unwrap();
    std::fs::remove_file(tmp.path().join("a")).unwrap();
    let fetched = fs.vprefetch_entries(&entries, opts).unwrap();
    for (entry, outcome) in entries.iter().zip(fetched) {
        if entry.path() == Path::new("/a") {
            assert!(outcome.is_err());
        } else if entry.path() == Path::new("/empty") {
            assert_eq!(outcome.unwrap().data, Some(vec![]));
        }
    }
}
