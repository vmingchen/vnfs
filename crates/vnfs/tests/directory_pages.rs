#![cfg(all(feature = "auto", target_os = "linux"))]
use std::ops::ControlFlow;
use std::path::Path;
use vfsi_sync::test_support::test_native_code;
use vnfs::directory::{ListDirOptions, TraversalCompletion, WalkControl, WalkEventKind};
use vnfs::files::{Vfsi, VfsiExt};
use vnfs::posix::Posix;

#[test]
fn strict_walk_checks_ancestors_before_exposing_root_metadata() {
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    fs.create_dir_all("/real/dir").unwrap();
    fs.write("/real/file", b"data").unwrap();
    std::os::unix::fs::symlink("real", root.path().join("alias")).unwrap();
    let options = vnfs::directory::WalkOptions::new(
        ListDirOptions::tree().with_allow_symlink_components(false),
    )
    .with_enter_leave(true);
    for path in ["/alias/dir", "/alias/file"] {
        let mut visited = false;
        let result = fs.walk(path, options, |_| {
            visited = true;
            Ok(WalkControl::Stop)
        });
        assert!(!visited && result.is_err(), "{path}: {result:?}");
    }
    // The strict directory open must reject the ancestor before looking up
    // a missing descendant, in both shallow and recursive modes.
    let strict = ListDirOptions::new().with_allow_symlink_components(false);
    let shallow = fs.list_with_options("/alias/missing", strict).unwrap_err();
    let recursive = fs.tree_with_options("/alias/missing", strict).unwrap_err();
    assert_ne!(shallow.kind(), std::io::ErrorKind::NotFound);
    assert_eq!(recursive.kind(), shallow.kind());
    let limited = Posix::new(root.path())
        .unwrap()
        .with_limits(vnfs::files::ResourceLimits::new().with_max_directory_entries(0));
    let options = vnfs::directory::WalkOptions::new(options.listing_options().with_max_entries(1))
        .with_enter_leave(true);
    assert_eq!(
        limited
            .walk("/real/dir", options, |_| Ok(WalkControl::Stop))
            .unwrap(),
        TraversalCompletion::Stopped
    );
}

#[test]
fn strict_walk_only_needs_search_permission_on_the_parent() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    fs.create_dir_all("/parent").unwrap();
    fs.write("/parent/file", b"x").unwrap();
    let parent = root.path().join("parent");
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o111)).unwrap();
    let options = vnfs::directory::WalkOptions::new(
        ListDirOptions::tree().with_allow_symlink_components(false),
    )
    .with_enter_leave(true);
    let result = fs.walk("/parent/file", options, |event| {
        assert_eq!(event.kind, WalkEventKind::Entry);
        Ok(WalkControl::Stop)
    });
    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(result.unwrap(), TraversalCompletion::Stopped);
}

#[test]
fn field_masks_preserve_collector_scope_and_walk_options() {
    use vnfs::directory::{Attributes, WalkOptions};
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    fs.create_dir_all("/dir/sub").unwrap();
    fs.write("/dir/sub/file", b"test").unwrap();
    let mask = Attributes::SIZE;
    assert_eq!(fs.list_with_options("/dir", mask).unwrap().len(), 1);
    assert_eq!(fs.list_dirs_with_options(&["/dir"], mask).unwrap().len(), 1);
    let tree = fs.tree_with_options("/dir", mask).unwrap();
    assert_eq!(tree.len(), 2);
    assert_eq!(tree[1].entries[0].attrs().len(), Some(4));
    assert_eq!(
        fs.tree_dirs_with_options(&["/dir"], mask).unwrap()[0].len(),
        2
    );
    let each = fs.list_dirs_each(&["/missing", "/dir/sub"], mask).unwrap();
    assert!(each[0].is_err());
    assert_eq!(each[1].as_ref().unwrap().entries[0].attrs().len(), Some(4));
    let opts = WalkOptions::tree()
        .with_fields(mask)
        .require_all()
        .with_max_entries(4)
        .with_max_path_bytes(128)
        .with_allow_symlink_components(false);
    assert_eq!(
        WalkOptions::shallow().with_recursive(true),
        WalkOptions::tree()
    );
    for recursive in [true, false] {
        let mut names = Vec::new();
        fs.walk("/dir", opts.with_recursive(recursive), |event| {
            names.push(event.entry.path().to_owned());
            Ok(WalkControl::Continue)
        })
        .unwrap();
        assert_eq!(names.len(), if recursive { 2 } else { 1 });
    }
}

#[test]
fn cursor_fallback_can_reject_a_child_replaced_by_a_symlink() {
    use vnfs::directory::Attributes;

    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    fs.create_dir_all("/data/child").unwrap();
    fs.create_dir("/other").unwrap();
    fs.write("/other/file", b"other").unwrap();

    // Discard any retained cursor to exercise a path-only child lookup.
    let entries = fs
        .list_from_cursor("/data", None, Attributes::MODE)
        .unwrap()
        .into_entries();
    let child = &entries[0];
    assert!(child.attrs().is_dir());
    fs.remove_dir(child.path()).unwrap();
    fs.symlink("/other", child.path()).unwrap();

    let options = ListDirOptions::new().with_fields(Attributes::SIZE);
    let followed = fs.list_from_cursor(child.path(), None, options).unwrap();
    assert_eq!(followed.entries[0].attrs().len(), Some(5));
    let strict = options.with_allow_symlink_components(false);
    assert!(fs.list_from_cursor(child.path(), None, strict).is_err());
}

#[test]
fn collect_with_cursors_resumes_and_charges_all_pages() {
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    fs.create_dir_all("/tree/child").unwrap();
    fs.write("/tree/child/data", b"x").unwrap();
    for i in 0..130 {
        fs.write(format!("/tree/f{i}"), b"x").unwrap();
    }
    let options = ListDirOptions::new().with_allow_symlink_components(false);
    let mut listing = fs.list_from_cursor("/tree", None, options).unwrap();
    let entries = &listing.entries;
    assert_eq!(entries.len(), 131);
    let bytes: usize = entries.iter().map(|e| e.path().as_os_str().len()).sum();
    let exact = options
        .with_max_entries(entries.len())
        .with_max_path_bytes(bytes);
    let (all, _) = fs.list_with_cursors("/tree", None, exact).unwrap();
    assert_eq!(all.len(), entries.len());
    let error = fs
        .list_with_cursors("/tree", None, exact.with_max_path_bytes(bytes - 1))
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::FileTooLarge);
    let first = fs
        .vlistdir_pages(
            &["/tree"],
            vec![None],
            options.with_page_size(std::num::NonZeroUsize::MIN),
        )
        .unwrap()
        .remove(0)
        .unwrap();
    let next = first.continuation.unwrap();
    let rest = fs
        .list_from_cursor("/tree", Some(next), options)
        .unwrap()
        .into_entries();
    assert_eq!(rest.len(), 130);
    assert!(
        rest.iter()
            .all(|e| e.path() != first.listing.entries[0].path())
    );
    // POSIX may omit seeds. The caller then opens the child by path.
    let child = listing.take_cursor("/tree/child");
    let files = fs
        .list_from_cursor("/tree/child", child, options)
        .unwrap()
        .into_entries();
    assert_eq!(files[0].path(), Path::new("/tree/child/data"));
    let error = fs
        .list_with_cursors("/tree", None, options.with_max_entries(130))
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::FileTooLarge);
    assert_eq!(
        fs.list_with_cursors("/tree", None, options.with_recursive(true))
            .unwrap()
            .0
            .len(),
        131
    );
}

#[test]
fn blanket_collection_preserves_empty_roots_children_duplicates_and_multi_page_entries() {
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    fs.create_dir_all("/tree/empty").unwrap();
    fs.create_dir("/empty").unwrap();
    for i in 0..300 {
        fs.write(format!("/tree/f{i:03}"), b"x").unwrap();
    }
    let listings = fs.list_dirs(&["/tree", "/empty", "/tree"]).unwrap();
    assert_eq!(listings.len(), 3);
    assert_eq!(listings[0].entries.len(), 301);
    assert!(listings[1].entries.is_empty());
    assert_eq!(listings[0].entries, listings[2].entries);
    let trees = fs.tree_dirs(&["/tree", "/empty"]).unwrap();
    assert_eq!(trees[0].len(), 2);
    assert_eq!(trees[0][1].path, Path::new("/tree/empty"));
    assert!(trees[0][1].entries.is_empty());
    assert!(trees[1][0].entries.is_empty());

    let empty = fs.tree("/empty").unwrap();
    assert_eq!(empty.len(), 1);
    assert_eq!(empty[0].path, Path::new("/empty"));
    assert!(empty[0].entries.is_empty());
    let error = fs.tree("/missing").unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
}

#[test]
fn page_delivery_is_bounded_reentrant_and_reports_empty_directory_cancellation() {
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    fs.create_dir("/empty").unwrap();
    assert_eq!(
        fs.walk_pages(
            &["/empty", "/missing"],
            ListDirOptions::new(),
            |index, page| {
                assert_eq!(index, 0);
                assert!(page.entries.is_empty());
                assert!(fs.attrs(&page.path).unwrap().is_dir());
                Ok(ControlFlow::Break(()))
            }
        )
        .unwrap(),
        [TraversalCompletion::Stopped; 2]
    );
    for i in 0..300 {
        fs.write(format!("/empty/f{i}"), b"x").unwrap();
    }
    let mut sizes = Vec::new();
    fs.walk_pages(&["/empty"], ListDirOptions::new(), |_, page| {
        sizes.push(page.entries.len());
        assert_eq!(page.path, Path::new("/empty"));
        assert!(fs.attrs(&page.path).unwrap().is_dir());
        Ok(ControlFlow::Continue(()))
    })
    .unwrap();
    assert_eq!(sizes[0], 1);
    assert!(sizes.iter().all(|&n| n <= 128));
    assert_eq!(sizes.iter().sum::<usize>(), 300);
}

#[test]
fn shallow_pages_honor_input_symlink_policy_and_pin_the_followed_directory() {
    use std::num::NonZeroUsize;

    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    fs.create_dir_all("/base/target").unwrap();
    for name in ["a", "b", "c"] {
        fs.write(format!("/base/target/{name}"), b"data").unwrap();
    }
    fs.create_dir("/replacement").unwrap();
    fs.write("/replacement/other", b"changed").unwrap();
    fs.symlink("/base/target", "/final").unwrap();
    fs.symlink("base", "/ancestor").unwrap();
    let linked = ["/final", "/ancestor/target"];
    for path in linked {
        let mut names = fs
            .list(path)
            .unwrap()
            .into_iter()
            .map(|entry| {
                assert_eq!(entry.path().parent(), Some(Path::new(path)));
                entry.file_name().unwrap().to_os_string()
            })
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, ["a", "b", "c"]);
    }
    // A recursive root may follow ancestors, but its final entry must
    // itself be a directory. The shallow operation above may follow both.
    let recursive = ListDirOptions::new().with_recursive(true);
    let roots = fs
        .vlistdirs(&["/ancestor/target", "/final"], recursive, |index, page| {
            assert_eq!(index, 0);
            assert_eq!(page.path, Path::new("/ancestor/target"));
            Ok(ControlFlow::Continue(()))
        })
        .unwrap();
    assert_eq!(roots[0].as_ref().unwrap(), &TraversalCompletion::Complete);
    assert!(roots[1].is_err());

    let nofollow = ListDirOptions::new().with_allow_symlink_components(false);
    let size = NonZeroUsize::new(1).unwrap();
    let outcomes = fs
        .vlistdir_pages(&linked, vec![None, None], nofollow.with_page_size(size))
        .unwrap();
    assert!(outcomes.iter().all(Result::is_err));

    let follow = ListDirOptions::new().with_fields(vnfs::directory::Attributes::SIZE);
    let mut entries = Vec::new();
    let mut next = None;
    loop {
        let page = fs
            .vlistdir_pages(&["/final"], vec![next], follow.with_page_size(size))
            .unwrap()
            .remove(0)
            .unwrap();
        if entries.is_empty() {
            fs.rename("/base/target", "/saved").unwrap();
            fs.create_dir("/base/target").unwrap();
            for name in ["a", "b", "c"] {
                fs.write(format!("/base/target/{name}"), b"replacement")
                    .unwrap();
            }
            fs.remove_file("/final").unwrap();
            fs.symlink("/replacement", "/final").unwrap();
        }
        entries.extend(page.listing.entries.into_iter().map(|entry| {
            assert_eq!(entry.path().parent(), Some(Path::new("/final")));
            assert_eq!(entry.attrs().len(), Some(4));
            entry.file_name().unwrap().to_os_string()
        }));
        next = page.continuation;
        if next.is_none() {
            break;
        }
    }
    entries.sort();
    assert_eq!(entries, ["a", "b", "c"]);
}

#[test]
fn recursive_roots_and_entries_never_allow_symlink_components() {
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    fs.create_dir("/target").unwrap();
    fs.write("/target/file", b"x").unwrap();
    fs.symlink("/target", "/link").unwrap();
    let error = fs.tree_dirs(&["/link"]).unwrap_err();
    assert_eq!(test_native_code(error.cause()), libc::ENOTDIR as u32);
    assert_eq!(error.index(), Some(0));
    let listings = fs.tree("/").unwrap();
    assert!(
        !listings
            .iter()
            .any(|listing| listing.path == Path::new("/link"))
    );
}

#[test]
fn collection_limits_and_errors_keep_the_input_root_index() {
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    fs.create_dir("/a").unwrap();
    fs.create_dir("/b").unwrap();
    fs.write("/a/f", b"x").unwrap();
    fs.write("/b/f", b"x").unwrap();
    assert_eq!(
        fs.list_dirs_with_options(&["/a", "/b"], ListDirOptions::new().with_max_entries(1))
            .unwrap_err()
            .index(),
        Some(1)
    );
    assert_eq!(
        fs.list_dirs_with_options(&["/a", "/a"], ListDirOptions::new().with_max_path_bytes(7))
            .unwrap_err()
            .index(),
        Some(1)
    );
    assert_eq!(
        fs.list_dirs(&["/a", "/missing"]).unwrap_err().index(),
        Some(1)
    );
    assert!(fs.tree_dirs(&[] as &[&str]).unwrap().is_empty());
}

#[test]
fn listdir_modes_preserve_scope_limits_depth_and_callback_contracts() {
    if vfsi_sync::test_support::supervise_with_deadline(
        "listdir_modes_preserve_scope_limits_depth_and_callback_contracts",
    ) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    fs.create_dir_all("/tree/sub").unwrap();
    fs.create_dir("/tree/empty").unwrap();
    fs.write("/tree/top", b"a").unwrap();
    fs.write("/tree/sub/leaf", b"b").unwrap();
    fs.symlink("sub", "/tree/link").unwrap();
    let limited = Posix::new(root.path())
        .unwrap()
        .with_limits(vnfs::files::ResourceLimits::new().with_max_directory_entries(1));
    for (name, recursive, lifecycle, sort) in [
        ("paged", false, false, false),
        ("sorted", false, false, true),
        ("lifecycle", false, true, false),
        ("sorted lifecycle", false, true, true),
        ("recursive paged", true, false, false),
        ("recursive sorted", true, false, true),
        ("recursive lifecycle", true, true, false),
        ("recursive sorted lifecycle", true, true, true),
    ] {
        let options = vfsi_core::api::WalkOptions::new(
            ListDirOptions::new()
                .with_recursive(recursive)
                .with_max_depth(
                    vfsi_core::api::DepthLimit::new(usize::from(recursive)).expect("finite depth"),
                ),
        )
        .with_enter_leave(lifecycle)
        .with_sort_by_name(sort);
        let mut expected: Vec<_> = ["/tree/empty", "/tree/link", "/tree/sub", "/tree/top"]
            .map(std::path::PathBuf::from)
            .into();
        if recursive {
            expected.push("/tree/sub/leaf".into());
        }
        if lifecycle {
            expected.push("/tree".into());
        }
        expected.sort();
        let collect =
            |options: vnfs::directory::WalkOptions| -> vnfs::Result<Vec<std::path::PathBuf>> {
                let mut paths = Vec::new();
                let completion = fs.walk("/tree", options, |event| {
                    assert_eq!(
                        event.depth,
                        event
                            .entry
                            .path()
                            .strip_prefix("/tree")
                            .unwrap()
                            .components()
                            .count(),
                        "{name}"
                    );
                    if !lifecycle || (!recursive && event.depth > 0) {
                        assert_eq!(event.kind, WalkEventKind::Entry, "{name}");
                    }
                    if event.kind != WalkEventKind::Leave {
                        paths.push(event.entry.path().to_owned());
                    }
                    Ok(WalkControl::Continue)
                })?;
                assert_eq!(completion, TraversalCompletion::Complete, "{name}");
                paths.sort();
                Ok(paths)
            };
        assert_eq!(collect(options).unwrap(), expected, "{name}");
        assert_eq!(
            collect(
                options.with_listing_options(
                    options
                        .listing_options()
                        .with_max_entries(usize::MAX)
                        .with_max_path_bytes(usize::MAX)
                )
            )
            .unwrap(),
            expected,
            "{name}: unlimited budgets"
        );
        assert_eq!(
            collect(
                options.with_listing_options(
                    options.listing_options().with_max_entries(expected.len())
                )
            )
            .unwrap(),
            expected,
            "{name}: exact entry budget"
        );
        // Expected paths are fixture literals, not another traversal's output.
        let bytes = expected.iter().map(|p| p.as_os_str().len()).sum::<usize>()
            + if recursive && !lifecycle {
                "/tree".len() + "/tree/sub".len() + "/tree/empty".len()
            } else {
                0
            };
        assert_eq!(
            collect(
                options.with_listing_options(options.listing_options().with_max_path_bytes(bytes))
            )
            .unwrap(),
            expected,
            "{name}"
        );
        for limited_options in [
            options.with_listing_options(
                options
                    .listing_options()
                    .with_max_entries(expected.len() - 1),
            ),
            options.with_listing_options(options.listing_options().with_max_path_bytes(bytes - 1)),
            options.with_listing_options(options.listing_options().with_max_path_bytes(1)),
        ] {
            let error = collect(limited_options).unwrap_err();
            assert_eq!(error.kind(), vnfs::error::ErrorKind::FileTooLarge, "{name}");
        }
        assert_eq!(
            fs.walk(
                "/tree",
                options.with_listing_options(options.listing_options().with_max_entries(0)),
                |_| panic!("zero budget")
            )
            .unwrap_err()
            .kind(),
            vnfs::error::ErrorKind::FileTooLarge,
            "{name}"
        );
        assert_eq!(
            limited
                .walk("/tree", options, |_| Ok(WalkControl::Continue))
                .unwrap_err()
                .kind(),
            vnfs::error::ErrorKind::FileTooLarge,
            "{name}: inherited limits"
        );
        let mut calls = 0;
        assert_eq!(
            fs.walk("/tree", options, |event| {
                calls += 1;
                fs.attrs_nofollow(event.entry.path())?;
                Ok(WalkControl::Stop)
            })
            .unwrap(),
            TraversalCompletion::Stopped,
            "{name}"
        );
        assert_eq!(calls, 1, "{name}");
        for fault in [
            std::io::Error::from_raw_os_error(libc::ECANCELED),
            vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Other,
                "callback failure",
            ),
        ] {
            calls = 0;
            let expected = (
                fault.kind(),
                vfsi_core::native_status(&fault),
                vfsi_core::transport_kind(&fault),
            );
            let mut fault = Some(fault);
            let error = fs
                .walk("/tree", options, |_| {
                    calls += 1;
                    Err(fault.take().expect("a failed callback must never replay"))
                })
                .unwrap_err();
            assert_eq!(
                (
                    error.kind(),
                    vfsi_core::native_status(&error),
                    vfsi_core::transport_kind(&error)
                ),
                expected,
                "{name}"
            );
            assert_eq!(calls, 1, "{name}: callbacks must not replay");
        }
        if recursive {
            assert_eq!(
                collect(
                    options.with_listing_options(
                        options.listing_options().with_max_depth(
                            vfsi_core::api::DepthLimit::new(0).expect("finite depth")
                        )
                    )
                )
                .unwrap_err()
                .kind(),
                vnfs::error::ErrorKind::FileTooLarge,
                "{name}"
            );
            let truncated = collect(
                options.with_listing_options(
                    options
                        .listing_options()
                        .with_max_depth(vfsi_core::api::DepthLimit::new(0).expect("finite depth"))
                        .with_truncate_at_max_depth(true),
                ),
            )
            .unwrap();
            let shallow: Vec<_> = expected
                .iter()
                .filter(|p| p.as_path() != Path::new("/tree/sub/leaf"))
                .cloned()
                .collect();
            assert_eq!(truncated, shallow, "{name}");
            if lifecycle {
                fs.walk(
                    "/tree",
                    options.with_listing_options(
                        options.listing_options().with_max_depth(
                            vfsi_core::api::DepthLimit::new(0).expect("finite depth"),
                        ),
                    ),
                    |event| {
                        assert_ne!(event.entry.path(), Path::new("/tree/sub/leaf"));
                        Ok(if event.depth > 0 && event.kind == WalkEventKind::Enter {
                            WalkControl::SkipSubtree
                        } else {
                            WalkControl::Continue
                        })
                    },
                )
                .unwrap();
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn buffered_local_walk_never_follows_replaced_children_or_ancestors() {
    for options in [
        vfsi_core::api::WalkOptions::new(ListDirOptions::new()).with_sort_by_name(true),
        vfsi_core::api::WalkOptions::new(ListDirOptions::new()).with_enter_leave(true),
        vfsi_core::api::WalkOptions::new(ListDirOptions::new())
            .with_sort_by_name(true)
            .with_enter_leave(true),
    ] {
        for (name, victim, target, outside) in [
            ("child", "/tree/child", "../outside", "/outside"),
            ("ancestor", "/tree", "outside", "/outside/child"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let fs = Posix::new(root.path()).unwrap();
            fs.create_dir_all("/tree/child").unwrap();
            fs.create_dir_all(outside).unwrap();
            fs.write(format!("{outside}/secret"), b"never traverse this")
                .unwrap();
            let mut changed = false;
            let mut escaped = false;
            let result = fs.walk(
                "/tree",
                options.with_listing_options(options.listing_options().with_recursive(true)),
                |event| {
                    if event.entry.path() == Path::new("/tree/child") && !changed {
                        fs.rename_paths(&[(victim, "/saved")])
                            .map_err(vfsi_core::IndexedError::into_cause)?;
                        fs.symlink(target, victim)?;
                        changed = true;
                    }
                    escaped |= event.entry.path().ends_with("secret");
                    Ok(vnfs::directory::WalkControl::Continue)
                },
            );
            assert!(changed);
            assert!(!escaped, "{options:?}, {name}");
            let error = result.unwrap_err();
            assert_eq!(test_native_code(&(error)), libc::ELOOP as u32);
        }
    }
}

#[test]
fn scalar_collectors_select_named_scope_and_respect_visit_budgets() {
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path())
        .unwrap()
        .with_limits(vnfs::files::ResourceLimits::new().with_max_directory_entries(1));
    fs.create_dir_all("/tree/sub").unwrap();
    fs.write("/tree/top", b"a").unwrap();
    fs.write("/tree/sub/leaf", b"b").unwrap();
    assert_eq!(
        fs.list_with_options("/tree", ListDirOptions::new())
            .unwrap_err()
            .kind(),
        vnfs::error::ErrorKind::FileTooLarge
    );
    assert_eq!(
        fs.tree("/tree").unwrap_err().kind(),
        vnfs::error::ErrorKind::FileTooLarge
    );
    let options = ListDirOptions::new()
        .with_max_entries(3)
        .with_fields(vnfs::directory::Attributes::MODE);
    assert_eq!(
        fs.list_with_options("/tree", options.with_recursive(true))
            .unwrap()
            .len(),
        2
    );
    let shallow = fs.list_with_options("/tree", options).unwrap();
    assert_eq!(shallow.len(), 2);
    assert!(
        !shallow
            .iter()
            .any(|entry| entry.path() == Path::new("/tree/sub/leaf"))
    );
    let tree = fs.tree_with_options("/tree", options).unwrap();
    assert_eq!(tree.len(), 2);
    assert!(
        tree.iter()
            .any(|listing| listing.path == Path::new("/tree/sub"))
    );
    assert_eq!(
        fs.tree_with_options(
            "/tree",
            options.with_max_depth(vfsi_core::api::DepthLimit::new(0).expect("finite depth"))
        )
        .unwrap_err()
        .kind(),
        vnfs::error::ErrorKind::FileTooLarge
    );
}

#[test]
fn presentation_policy_preserves_its_independent_listing_configuration() {
    let listing = ListDirOptions::new()
        .with_recursive(true)
        .with_max_entries(17);
    let walk = vnfs::directory::WalkOptions::new(listing)
        .with_enter_leave(true)
        .with_sort_by_name(true);
    assert_eq!(walk.listing_options(), listing);
    assert!(walk.enter_leave());
    assert!(walk.sort_by_name());
}

#[test]
fn recursive_paged_walk_rejects_swapped_ancestors() {
    fn check(fs: &impl Vfsi, entry_visitor: bool) {
        fs.create_dir_all("/tree/child").unwrap();
        fs.create_dir_all("/outside/child").unwrap();
        fs.write("/outside/child/secret", b"never traverse")
            .unwrap();
        let mut changed = false;
        let mut escaped = false;
        let mut entry = |entry: &vnfs::directory::DirEntry| -> vnfs::Result<()> {
            if entry.path() == Path::new("/tree/child") && !changed {
                fs.rename("/tree", "/saved")?;
                fs.symlink("outside", "/tree")?;
                changed = true;
            }
            escaped |= entry.path().ends_with("secret");
            Ok(())
        };
        let options = ListDirOptions::new().with_recursive(true);
        let result = if entry_visitor {
            fs.walk("/tree", options, |event| {
                entry(&event.entry)?;
                Ok(WalkControl::Continue)
            })
            .map(|_| ())
        } else {
            fs.walk_pages(&["/tree"], options, |_, page| {
                for item in &page.entries {
                    entry(item)?;
                }
                Ok(ControlFlow::Continue(()))
            })
            .map(|_| ())
            .map_err(vfsi_core::IndexedError::into_cause)
        };
        assert!(changed);
        assert!(!escaped, "recursive traversal followed a swapped ancestor");
        assert!(result.is_err());
    }
    for routed in [false, true] {
        for entry_visitor in [false, true] {
            let root = tempfile::tempdir().unwrap();
            if routed {
                check(
                    &vnfs::mounted::Auto::new(root.path()).unwrap(),
                    entry_visitor,
                );
            } else {
                check(&Posix::new(root.path()).unwrap(), entry_visitor);
            }
        }
    }
}

#[test]
fn shared_pruning_contract_on_posix_and_auto() {
    if vfsi_sync::test_support::supervise_with_deadline("shared_pruning_contract_on_posix_and_auto")
    {
        return;
    }
    for auto in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let fixture = Posix::new(root.path()).unwrap();
        if auto {
            vfsi_sync::test_support::run_pruning_suite(
                &vnfs::mounted::Auto::new(root.path()).unwrap(),
                &fixture,
                "/pruning",
                true,
            );
        } else {
            vfsi_sync::test_support::run_pruning_suite(&fixture, &fixture, "/pruning", true);
        }
    }
}

#[test]
fn recovering_lifecycle_walk_skips_a_vanished_directory_without_replay() {
    for recover in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let fs = Posix::new(root.path()).unwrap();
        fs.create_dir("/a-vanished").unwrap();
        fs.create_dir("/z-readable").unwrap();
        fs.write("/z-readable/keep", b"data").unwrap();
        let options = vnfs::directory::WalkOptions::new(ListDirOptions::new().with_recursive(true))
            .with_enter_leave(true)
            .with_sort_by_name(true);
        let mut observed = Vec::new();
        let mut visitor = |event: &vnfs::directory::WalkEvent| {
            observed.push((event.kind, event.entry.path().to_path_buf()));
            if event.kind == WalkEventKind::Enter && event.entry.path() == Path::new("/a-vanished")
            {
                fs.remove_dir("/a-vanished")?;
            }
            Ok(WalkControl::Continue)
        };
        let mut errors = Vec::new();
        if recover {
            assert_eq!(
                fs.walk_with_errors("/", options, &mut visitor, |path, depth, error| {
                    errors.push((path.to_path_buf(), depth, error.kind()));
                    Ok(ControlFlow::Continue(()))
                })
                .unwrap(),
                TraversalCompletion::Complete
            );
            assert_eq!(
                errors,
                [(
                    std::path::PathBuf::from("/a-vanished"),
                    1,
                    std::io::ErrorKind::NotFound
                )]
            );
            assert!(observed.contains(&(WalkEventKind::Entry, "/z-readable/keep".into())));
            assert_eq!(
                observed
                    .iter()
                    .filter(|(kind, path)| *kind == WalkEventKind::Enter
                        && path == Path::new("/a-vanished"))
                    .count(),
                1
            );
            assert!(observed.contains(&(WalkEventKind::Leave, "/a-vanished".into())));
        } else {
            assert_eq!(
                fs.walk("/", options, visitor).unwrap_err().kind(),
                std::io::ErrorKind::NotFound
            );
            assert!(
                !observed
                    .iter()
                    .any(|(_, path)| path == Path::new("/z-readable/keep"))
            );
        }
    }
}

#[test]
fn page_size_hints_apply_to_manual_and_callback_pages_without_limiting_the_total() {
    use std::num::NonZeroUsize;

    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    for name in ["a", "b", "c", "d", "e", "f"] {
        fs.write(format!("/{name}"), b"").unwrap();
    }
    let defaults = ListDirOptions::new();
    assert_eq!(defaults.page_size(), 128);
    assert_eq!(defaults.with_page_size(NonZeroUsize::MAX).page_size(), 128);
    let options = defaults.with_page_size(NonZeroUsize::new(2).unwrap());
    let first = fs
        .vlistdir_pages(&["/"], vec![None], options)
        .unwrap()
        .remove(0)
        .unwrap();
    assert_eq!(first.listing.entries.len(), 2);
    assert!(first.continuation.is_some());
    let second = fs
        .vlistdir_pages(
            &["/"],
            vec![first.continuation],
            options.with_page_size(NonZeroUsize::MIN),
        )
        .unwrap()
        .remove(0)
        .unwrap();
    assert_eq!(second.listing.entries.len(), 1);
    assert!(second.continuation.is_some());

    let mut counts = Vec::new();
    fs.walk_pages(&["/"], options, |_, page| {
        counts.push(page.entries.len());
        Ok(ControlFlow::Continue(()))
    })
    .unwrap();
    assert_eq!(counts, [1, 2, 2, 1]);

    let error = fs
        .walk_pages(&["/"], options.with_max_entries(5), |_, _| {
            Ok(ControlFlow::Continue(()))
        })
        .unwrap_err();
    assert_eq!(error.cause().kind(), vnfs::error::ErrorKind::FileTooLarge);
}

#[test]
fn portable_page_continuations_pin_identity_and_isolate_invalid_cursors() {
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    fs.create_dir("/original").unwrap();
    for name in ["a", "b", "c"] {
        fs.write(format!("/original/{name}"), b"data").unwrap();
    }
    let options = ListDirOptions::new()
        .with_allow_symlink_components(false)
        .with_page_size(std::num::NonZeroUsize::MIN);
    let mut page = fs
        .vlistdir_pages(&["/original"], vec![None], options)
        .unwrap()
        .remove(0)
        .unwrap();
    let mut names: Vec<_> = page
        .listing
        .entries
        .into_iter()
        .map(|e| e.file_name().unwrap().to_os_string())
        .collect();
    let next = page
        .continuation
        .take()
        .expect("fixture spans multiple pages");
    let other = Posix::new(root.path()).unwrap();
    let mut outcomes = other
        .vlistdir_pages(
            &["/does-not-exist", "/original"],
            vec![None, Some(next)],
            options,
        )
        .unwrap()
        .into_iter();
    let missing = outcomes.next().unwrap().unwrap_err();
    assert_eq!(missing.cause().kind(), std::io::ErrorKind::NotFound);
    let foreign = outcomes.next().unwrap().unwrap_err();
    assert_eq!(foreign.state(), vfsi_core::FailureState::NotAttempted);

    assert_eq!(test_native_code(foreign.cause()), libc::EBADF as u32);

    let page = fs
        .vlistdir_pages(&["/original"], vec![None], options)
        .unwrap()
        .remove(0)
        .unwrap();
    names.clear();
    names.extend(
        page.listing
            .entries
            .into_iter()
            .map(|e| e.file_name().unwrap().to_os_string()),
    );
    let mut next = page.continuation;
    fs.rename("/original", "/saved").unwrap();
    fs.create_dir("/original").unwrap();
    fs.write("/original/secret", b"replacement").unwrap();
    while next.is_some() {
        let page = fs
            .vlistdir_pages(&["/original"], vec![next], options)
            .unwrap()
            .remove(0)
            .unwrap();
        names.extend(
            page.listing
                .entries
                .into_iter()
                .map(|e| e.file_name().unwrap().to_os_string()),
        );
        next = page.continuation;
    }
    names.sort();
    assert_eq!(names, ["a", "b", "c"].map(std::ffi::OsString::from));
}

#[test]
fn portable_page_quota_and_preflight_errors_do_not_start_a_path_lookup() {
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    assert!(
        fs.vlistdir_pages(&[] as &[&str], vec![], ListDirOptions::new())
            .unwrap()
            .is_empty()
    );
    for options in [
        ListDirOptions::new().with_recursive(true),
        ListDirOptions::new(),
    ] {
        let cursors = if options.recursive() {
            vec![None]
        } else {
            vec![]
        };
        let error = fs
            .vlistdir_pages(&["/does-not-exist"], cursors, options)
            .unwrap_err();
        assert_eq!(test_native_code(&error), libc::EINVAL as u32);
    }
    fs.create_dir("/empty").unwrap();
    let options = ListDirOptions::new()
        .with_max_entries(0)
        .with_max_path_bytes(0);
    assert!(
        fs.vlistdir_pages(&["/empty"], vec![None], options)
            .unwrap()
            .remove(0)
            .unwrap()
            .listing
            .entries
            .is_empty()
    );
    fs.write("/empty/file", b"").unwrap();
    assert_eq!(
        test_native_code(
            fs.vlistdir_pages(&["/empty"], vec![None], options)
                .unwrap()
                .remove(0)
                .unwrap_err()
                .cause()
        ),
        libc::EFBIG as u32
    );
}
