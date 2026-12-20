use vnfs::ScalarExt;
use vnfs::directory::{RemoveMode, RemoveOptions};
use vnfs::files::{Vfsi, VfsiExt};

pub fn check(fs: &impl Vfsi, base: &str) {
    mixed_and_directory_roots(fs, base);
    remove_one_entry(fs, base);
    terminal_components(fs, base);
    assert!(
        fs.vremove_each(
            &[] as &[&str],
            RemoveOptions::default().with_mode(RemoveMode::EntryOrTree)
        )
        .unwrap()
        .is_empty()
    );
    for mode in [
        RemoveMode::Entry,
        RemoveMode::EntryOrTree,
        RemoveMode::Contents,
    ] {
        let dir = format!("{base}/{mode:?}");
        fs.create_dir_all(&dir).unwrap();
        let roots = [
            format!("{dir}/first"),
            format!("{dir}/missing"),
            format!("{dir}/last"),
        ];
        for root in [&roots[0], &roots[2]] {
            if mode == RemoveMode::Entry {
                fs.write(root, b"data").unwrap();
            } else {
                fs.create_dir_all(format!("{root}/nested")).unwrap();
                fs.write(format!("{root}/nested/file"), b"data").unwrap();
            }
        }
        let results = fs
            .vremove_each(&roots, RemoveOptions::default().with_mode(mode))
            .unwrap();
        assert_eq!(results.len(), roots.len());
        assert!(results[0].is_ok(), "{mode:?}: {:?}", results[0]);
        let error = results[1].as_ref().unwrap_err();

        assert_eq!(error.cause().kind(), std::io::ErrorKind::NotFound);
        assert!(results[2].is_ok(), "{mode:?}: {:?}", results[2]);
        for root in [&roots[0], &roots[2]] {
            if mode == RemoveMode::Contents {
                assert!(fs.attrs(root).unwrap().is_dir());
                assert!(fs.list(root).unwrap().is_empty());
            } else {
                assert_eq!(
                    fs.attrs(root).unwrap_err().kind(),
                    std::io::ErrorKind::NotFound
                );
            }
        }
        fs.remove_tree(&dir).unwrap();
    }

    let outside = format!("{base}/outside");
    let keep = format!("{outside}/keep");
    let link = format!("{base}/link");
    let healthy = format!("{base}/healthy");
    fs.create_dir_all(&outside).unwrap();
    fs.write(&keep, b"must remain").unwrap();
    fs.symlink("outside", &link).unwrap();
    fs.create_dir_all(&healthy).unwrap();
    fs.write(format!("{healthy}/file"), b"remove").unwrap();
    let outcomes = fs
        .vremove_each(
            &[&link, &healthy],
            RemoveOptions::default().with_mode(RemoveMode::Contents),
        )
        .unwrap();
    assert_eq!(outcomes.len(), 2);
    assert!(
        outcomes[0].is_err(),
        "contents must not follow a final symlink"
    );
    assert!(
        outcomes[1].is_ok(),
        "wrong-type root must not suppress a sibling"
    );
    assert_eq!(fs.read(&keep).unwrap(), b"must remain");
    assert!(fs.list(&healthy).unwrap().is_empty());
    fs.remove_file(&link).unwrap();
    fs.remove_tree(&outside).unwrap();
    fs.remove_dir(&healthy).unwrap();
}

fn mixed_and_directory_roots(fs: &impl Vfsi, base: &str) {
    use vnfs::directory::SetAttrs;
    let file = format!("{base}/file");
    let link = format!("{base}/alias");
    let tree = format!("{base}/tree");
    let keep = format!("{base}/keep");
    fs.mkdir(&keep).unwrap();
    fs.symlink("keep", &link).unwrap();
    fs.write(&file, b"file").unwrap();
    fs.set_attrs(&file, SetAttrs::new().len(2)).unwrap();
    fs.create_dir_all(format!("{tree}/sub")).unwrap();
    let attrs = fs.vattrs_nofollow(&[&link, &file]).unwrap();
    assert!(attrs[0].is_symlink());
    assert_eq!(attrs[1].len(), Some(2));
    for path in [&file, &link] {
        assert!(fs.remove_with(path, RemoveMode::Tree).is_err());
    }
    assert!(fs.attrs_nofollow(&link).unwrap().is_symlink());
    assert_eq!(fs.read(&file).unwrap(), b"fi");
    fs.vremove_with(&[&file, &link, &tree], RemoveMode::EntryOrTree)
        .unwrap();
    for path in [&file, &link, &tree] {
        assert_eq!(
            fs.attrs_nofollow(path).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }
    assert!(fs.attrs(&keep).unwrap().is_dir());
    fs.remove_with(&keep, RemoveOptions::new().with_mode(RemoveMode::Tree))
        .unwrap();
    assert!(fs.vremove_each(&[&keep], RemoveMode::Directory).unwrap()[0].is_err());
}

fn remove_one_entry(fs: &impl Vfsi, base: &str) {
    let dir = format!("{base}/single");
    let file = format!("{dir}/data");
    let link = format!("{base}/single-link");
    fs.mkdir(&dir).unwrap();
    fs.write(&file, b"keep").unwrap();
    fs.symlink("single", &link).unwrap();

    assert!(fs.remove(&dir).is_err(), "remove must not recurse");
    assert!(fs.remove_dir(&link).is_err());
    assert!(fs.remove_tree(&link).is_err());
    fs.remove(&link).unwrap();
    assert_eq!(fs.read(&file).unwrap(), b"keep");
    assert_eq!(
        fs.attrs_nofollow(&link).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );

    assert!(fs.remove_dir(&file).is_err());
    fs.remove(&file).unwrap();
    assert_eq!(
        fs.remove(&file).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert!(fs.remove_file(&dir).is_err());
    fs.remove(&dir).unwrap();
    assert_eq!(
        fs.attrs(&dir).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
}

fn terminal_components(fs: &impl Vfsi, base: &str) {
    use vnfs::files::{OpenFlags, OpenOp};

    let p = |name: &str| format!("{base}/{name}");
    fs.write(p("file"), b"keep").unwrap();
    let file = p("file");
    let reads = fs
        .vread_ops_each(
            ["/", file.as_str(), "/child/..", &p("file/.")].map(vnfs::files::ReadOp::whole),
            Default::default(),
        )
        .unwrap();
    for index in [0, 2, 3] {
        let error = reads[index].as_ref().unwrap_err();
        assert_eq!(
            error.state(),
            vfsi_core::FailureState::NotAttempted,
            "{index}: {error:?}"
        );
        assert_eq!(
            vfsi_core::internal::errors::to_errno(error.cause()),
            if index == 3 {
                libc::ENOTDIR
            } else {
                libc::EISDIR
            }
        );
    }
    assert_eq!(reads[1].as_ref().unwrap().data(), Some(&b"keep"[..]));
    for alias in ["/", "/child/..", ""] {
        let error = fs.write(alias, b"invalid").unwrap_err();
        assert_eq!(
            vfsi_core::internal::errors::to_errno(&error),
            libc::EISDIR,
            "{alias:?}: {error:?}"
        );
    }
    let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE;
    let opens = fs
        .vopen_ops_each(&[
            OpenOp::new(&p("file/"), flags),
            OpenOp::new(&p("missing/."), flags),
            OpenOp::new(&p("sibling"), flags),
        ])
        .unwrap();
    assert!(opens[0].is_err() && opens[1].is_err() && opens[2].is_ok());
    drop(opens);
    assert!(fs.write(p("file/./"), b"bad").is_err());
    assert!(fs.attrs(p("missing")).is_err());
    assert_eq!(fs.read(p("file")).unwrap(), b"keep");

    assert!(fs.mkdir(p("missing/.")).is_err());
    assert!(fs.attrs(p("missing")).is_err());
    assert!(fs.hard_link(p("file"), p("bad/")).is_err());
    assert!(fs.symlink("target", p("bad/.")).is_err());
    for file in ["file/", "file/."] {
        assert!(fs.attrs(p(file)).is_err());
        assert!(fs.attrs_nofollow(p(file)).is_err());
        assert!(fs.read(p(file)).is_err(), "read {file}");
        assert!(fs.truncate(p(file), 1).is_err(), "truncate {file}");
        assert!(fs.hard_link(p(file), p("bad")).is_err());
        assert!(fs.copy(p(file), p("bad")).is_err());
        assert!(fs.copy(p("sibling"), p(file)).is_err());
        assert_eq!(fs.read(p("file")).unwrap(), b"keep");
    }
    let copies = fs
        .vcopy_each(
            &[
                (p("file/"), p("bad")),
                (p("file"), p("copied")),
                (p("sibling"), p("file/.")),
            ],
            Default::default(),
        )
        .unwrap();
    assert!(
        copies[0].is_err() && copies[1].is_ok() && copies[2].is_err(),
        "{copies:?}"
    );
    assert_eq!(fs.read(p("copied")).unwrap(), b"keep");
    fs.remove_file(p("copied")).unwrap();
    fs.symlink("target/", p("literal")).unwrap();
    assert_eq!(fs.read_link(p("literal")).unwrap().as_os_str(), "target/");
    assert!(fs.read_link(p("literal/")).is_err());
    fs.remove_file(p("literal")).unwrap();
    fs.mkdir(p("dir/")).unwrap();
    let stats = fs
        .vfilesystem_stats_each(&[p("file/"), p("file"), p("file/."), p("dir/")])
        .unwrap();
    assert_eq!(stats.len(), 4);
    for index in [0, 2] {
        let error = stats[index].as_ref().unwrap_err();
        assert_eq!(
            vfsi_core::internal::errors::to_errno(error.cause()),
            libc::ENOTDIR
        );
    }
    assert!(stats[1].is_ok() && stats[3].is_ok());
    assert!(fs.attrs(p("dir/.")).unwrap().is_dir());
    assert!(fs.attrs_nofollow(p("dir/")).unwrap().is_dir());
    fs.mkdir(p("protected")).unwrap();
    fs.write(p("protected/child"), b"preserved").unwrap();
    fs.symlink("protected", p("link")).unwrap();
    for (from, to) in [
        ("file/", "bad"),
        ("file", "bad/"),
        ("file/.", "bad"),
        ("file", "bad/."),
        ("link/", "bad"),
        ("protected/.", "bad"),
    ] {
        assert!(fs.rename(p(from), p(to)).is_err(), "{from} -> {to}");
    }
    let renames = fs
        .vrename_each(
            &[
                (p("file/"), p("bad")),
                (p("sibling"), p("renamed")),
                (p("dir/"), p("moved/")),
            ],
            Default::default(),
        )
        .unwrap();
    assert!(
        renames[0].is_err() && renames[1].is_ok() && renames[2].is_ok(),
        "{renames:?}"
    );
    assert!(fs.attrs(p("moved")).unwrap().is_dir());
    assert!(fs.attrs(p("bad")).is_err());

    for (mode, sibling) in [
        (RemoveMode::Entry, "moved/"),
        (RemoveMode::EntryOrTree, "renamed"),
    ] {
        let removals = fs
            .vremove_each(
                &[
                    p("file/"),
                    p("file/."),
                    p("protected/./"),
                    p("link/"),
                    p(sibling),
                ],
                RemoveOptions::default().with_mode(mode),
            )
            .unwrap();
        assert!(
            removals[..4].iter().all(Result::is_err) && removals[4].is_ok(),
            "{mode:?} {removals:?}"
        );
        assert_eq!(fs.read(p("protected/child")).unwrap(), b"preserved");
        assert_eq!(fs.read(p("file")).unwrap(), b"keep");
        assert!(fs.attrs_nofollow(p("link")).is_ok());
    }
    assert!(fs.remove_tree(p("protected/child/..")).is_err());
    assert_eq!(fs.read(p("protected/child")).unwrap(), b"preserved");
    fs.remove_file(p("link")).unwrap();
    fs.remove_file(p("file")).unwrap();
    fs.remove_tree(p("protected/")).unwrap();
}
