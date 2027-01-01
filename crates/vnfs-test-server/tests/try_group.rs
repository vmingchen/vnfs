//! Exercise the real client, XDR codec, session and server on a private loopback export.
mod common;
use common::Server;
use std::{fs, io::ErrorKind, process::Command};
use vfsi_nfs::{FsClient, NfsVecFs, VfsiExt};

impl Server {
    fn client(&self) -> FsClient<NfsVecFs> {
        FsClient::new(
            NfsVecFs::builder(&self.host)
                .experimental_try_group(true)
                .connect()
                .unwrap(),
        )
    }
}

use vfsi_nfs::compound::thread_compound_stats;

#[test]
fn independent_misses_and_duplicate_hits_share_a_single_rpc() {
    let s = Server::start(&["--try-group"]);
    fs::write(s.path.join("a"), "A").unwrap();
    fs::create_dir(s.path.join("dir")).unwrap();
    fs::write(s.path.join("dir/b"), "B").unwrap();
    fs::write(s.path.join("empty"), "").unwrap();
    let c = s.client();
    thread_compound_stats();
    let rows = c
        .vread_each(&[
            "missing",
            "a",
            "none/b",
            "dir/missing",
            "dir/b",
            "a",
            "empty",
            "missing",
        ])
        .unwrap();
    assert_eq!(rows.len(), 8);
    for (i, expected) in [
        None,
        Some("A"),
        None,
        None,
        Some("B"),
        Some("A"),
        Some(""),
        None,
    ]
    .iter()
    .enumerate()
    {
        match expected {
            None => assert_eq!(
                rows[i].as_ref().unwrap_err().cause().kind(),
                ErrorKind::NotFound,
                "{rows:?}"
            ),
            Some(v) => assert_eq!(rows[i].as_ref().unwrap(), v.as_bytes()),
        }
    }
    assert_eq!(thread_compound_stats().0, 1);
}

#[test]
fn probe_requires_both_opt_ins_and_minor_two() {
    for (args, minor) in [(vec![], 2), (vec!["--try-group"], 1)] {
        let s = Server::start(&args);
        assert_eq!(
            NfsVecFs::builder(&s.host)
                .minor_version(Some(minor))
                .experimental_try_group(true)
                .connect()
                .err()
                .unwrap()
                .kind(),
            ErrorKind::Unsupported
        );
        let ordinary = FsClient::new(NfsVecFs::builder(&s.host).connect().unwrap());
        fs::write(s.path.join("regular"), "ok").unwrap();
        assert_eq!(ordinary.vread(&["regular"]).unwrap()[0], b"ok");
    }
}

#[test]
fn short_reads_continue_and_release_private_owners() {
    let s = Server::start(&[
        "--try-group",
        "--max-read",
        "512",
        "--max-open-states-per-client",
        "2",
    ]);
    let content = [9u8; 1301];
    fs::write(s.path.join("one"), content).unwrap();
    fs::hard_link(s.path.join("one"), s.path.join("two")).unwrap();
    let c = s.client();
    for _ in 0..3 {
        assert_eq!(
            c.vread(&["one", "two"]).unwrap(),
            [content.to_vec(), content.to_vec()]
        );
    }
}

#[test]
fn cached_replay_after_path_replacement_and_invalid_groups() {
    let s = Server::start(&["--try-group", "--drop-reply-on", "TRY_GROUP:1"]);
    run_wire_test(&s, "replay");
}

#[test]
fn exact_fit_cached_group_replies() {
    run_wire_test(&Server::start(&["--try-group"]), "limits");
}

#[test]
fn persist_only_retained_group_opens() {
    let s = Server::start_with_options(&["--try-group"], true);
    run_wire_test(&s, "recovery");
}

#[test]
fn restart_with_only_group_opens_skips_grace() {
    let mut s = Server::start_with_options(&["--try-group"], true);
    run_wire_test(&s, "seed-groups");
    s.restart();
    assert_eq!(s.client().vread(&["file"]).unwrap()[0], [b'x'; 16]);
}

#[test]
fn restart_with_oversized_private_owners_skips_grace() {
    let mut s = Server::start_with_options(&["--try-group"], true);
    run_wire_test(&s, "seed-groups");
    s.stop();
    // Before compact group IDs, private owners were padded beyond the wire limit.
    let ledger = s.path.parent().unwrap().join("state/state.json");
    let mut state: serde_json::Value = serde_json::from_slice(&fs::read(&ledger).unwrap()).unwrap();
    for grant in state["grants"].as_array_mut().unwrap() {
        let id = grant["owner"]["group"].as_u64().unwrap();
        let mut name = vec![0; nfsv41_sys::NFS4_OPAQUE_LIMIT as usize + 1];
        name[..8].copy_from_slice(&id.to_be_bytes());
        grant["owner"] = name.into();
    }
    fs::write(ledger, serde_json::to_vec(&state).unwrap()).unwrap();
    s.restart();
    assert_eq!(s.client().vread(&["file"]).unwrap()[0], [b'x'; 16]);
}

#[test]
fn restart_with_mixed_opens_waits_only_for_wire_reclaim() {
    let mut s = Server::start_with_options(&["--try-group", "--rw"], true);
    run_wire_test(&s, "seed-mixed");
    s.restart();
    run_wire_test(&s, "reclaim-mixed");
    assert_eq!(s.client().vread(&["file"]).unwrap()[0], [b'x'; 16]);
}

fn run_wire_test(s: &Server, case: &str) {
    assert!(
        Command::new("python3")
            .args([
                "-B",
                "tests/try_group.py",
                s.host.split_once(':').unwrap().1
            ])
            .arg(&s.path)
            .arg(case)
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn read_and_cleanup_faults_do_not_orphan_state_or_abort_siblings() {
    for fault in ["READ:1:IO", "CLOSE:1:IO", "OPEN:1:ACCESS"] {
        let s = Server::start(&[
            "--try-group",
            "--fail-on",
            fault,
            "--max-open-states-per-client",
            "1",
        ]);
        fs::write(s.path.join("one"), "ok").unwrap();
        let c = s.client();
        thread_compound_stats();
        let rows = c.vread_each(&["one", "one", "one"]).unwrap();
        assert!(rows[0].is_err(), "{fault}");
        assert_eq!(rows[1].as_ref().unwrap(), b"ok");
        assert_eq!(rows[2].as_ref().unwrap(), b"ok");
        assert_eq!(thread_compound_stats().0, 1);
    }
}

#[test]
fn symlinks_and_shared_byte_limits() {
    use vfsi_nfs::api::ReadOptions;
    let s = Server::start(&["--try-group"]);
    fs::write(s.path.join("file"), "data").unwrap();
    std::os::unix::fs::symlink("file", s.path.join("link")).unwrap();
    let c = s.client();
    let rows = c.vread_each(&["link", "no", "file"]).unwrap();
    assert_eq!(rows[0].as_ref().unwrap(), b"data");
    assert_eq!(rows[2].as_ref().unwrap(), b"data");
    let opts = ReadOptions::new().with_max_total_bytes(4usize.try_into().unwrap());
    let rows = c.vread_each_with(&["file", "missing"], opts).unwrap();
    assert_eq!(rows[0].as_ref().unwrap(), b"data");
    assert_eq!(
        rows[1].as_ref().unwrap_err().cause().kind(),
        ErrorKind::NotFound
    );
    assert!(
        c.vread_each_with(
            &["file"],
            ReadOptions::new().with_max_total_bytes(3usize.try_into().unwrap())
        )
        .unwrap()[0]
            .is_err()
    );
}

#[test]
fn planner_splits_without_retrying_misses() {
    let s = Server::start(&["--try-group"]);
    let mut fs = NfsVecFs::builder(&s.host)
        .experimental_try_group(true)
        .connect()
        .unwrap();
    fs.set_max_compound_bytes(4096);
    let c = FsClient::new(fs);
    let names = vec!["missing"; 128];
    thread_compound_stats();
    let rows = c.vread_each(&names).unwrap();
    assert_eq!(rows.len(), names.len());
    assert!(
        rows.iter()
            .all(|r| r.as_ref().unwrap_err().cause().kind() == ErrorKind::NotFound)
    );
    assert!(thread_compound_stats().0 > 1);
}

#[test]
fn expired_session_reprobes_before_new_groups() {
    let s = Server::start(&["--try-group", "--lease-seconds", "1"]);
    let c = s.client();
    fs::write(s.path.join("file"), "ok").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1200));
    let rows = c.vread_each(&["absent", "file"]).unwrap();
    assert_eq!(rows[1].as_ref().unwrap(), b"ok");
    thread_compound_stats();
    assert_eq!(c.vread(&["file"]).unwrap()[0], b"ok");
    assert_eq!(thread_compound_stats().0, 1);
}

#[test]
fn partial_read_failure_keeps_siblings_and_releases_both_handles() {
    let s = Server::start(&[
        "--try-group",
        "--max-read",
        "512",
        "--max-open-states-per-client",
        "2",
        "--fail-on",
        "READ:3:IO",
    ]);
    let payload = vec![5; 1024];
    fs::write(s.path.join("file"), &payload).unwrap();
    let c = s.client();
    let rows = c.vread_each(&["file", "file"]).unwrap();
    assert!(rows[0].is_err());
    assert_eq!(rows[1].as_ref().unwrap(), &payload);
    thread_compound_stats();
    assert_eq!(
        c.vread(&["file", "file"]).unwrap(),
        [payload.clone(), payload]
    );
    // Initial groups, one continuation vector, one close vector.
    assert_eq!(thread_compound_stats().0, 3);
}

#[test]
fn all_missing_and_all_present_use_identical_small_file_packing() {
    let s = Server::start(&["--try-group"]);
    let c = s.client();
    fs::write(s.path.join("yes"), [13; 4096]).unwrap();
    for (name, present) in [("yes", true), ("no", false)] {
        thread_compound_stats();
        let rows = c.vread_each(&[name; 128]).unwrap();
        assert_eq!(rows.len(), 128);
        for row in rows {
            if present {
                assert_eq!(row.unwrap(), [13; 4096]);
            } else {
                assert_eq!(row.unwrap_err().cause().kind(), ErrorKind::NotFound);
            }
        }
        assert_eq!(thread_compound_stats().0, 1);
    }
}

#[test]
fn lost_data_reply_does_not_retry_by_path() {
    // The first two groups probe v1 and v2.
    let s = Server::start(&["--try-group", "--drop-reply-on", "TRY_GROUP:3"]);
    fs::write(s.path.join("a"), "ok").unwrap();
    let metrics = vfsi_nfs::telemetry::Telemetry::default();
    let c = FsClient::new(
        NfsVecFs::builder(&s.host)
            .telemetry(metrics.clone())
            .experimental_try_group(true)
            .request_timeout(std::time::Duration::from_secs(1))
            .connect()
            .unwrap(),
    );
    let rows = c.vread_each(&["a", "missing"]).unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        let error = row.unwrap_err();
        assert!(
            vfsi_nfs::transport_kind(error.cause()).is_some(),
            "{error:?}"
        );
    }
    assert_eq!(metrics.snapshot().calls, 1);
    assert_eq!(metrics.snapshot().transport_errors, 1);
    assert_eq!(metrics.reconnect_attempts(), 0);
    fs::write(s.path.join("a"), "new").unwrap();
    assert_eq!(c.vread(&["a"]).unwrap()[0], b"new");
    assert_eq!(metrics.reconnect_attempts(), 1);
}

#[test]
fn retained_reads_resume_after_open_limit() {
    let s = Server::start(&[
        "--try-group",
        "--max-read",
        "512",
        "--max-open-states-per-client",
        "32",
    ]);
    let c = s.client();
    let names: Vec<_> = (0..33).map(|i| format!("file-{i}")).collect();
    for (i, name) in names.iter().enumerate() {
        fs::write(s.path.join(name), [i as u8; 600]).unwrap();
    }
    thread_compound_stats();
    let rows = c.vread_each(&names).unwrap();
    assert_eq!(rows.len(), 33);
    for (i, row) in rows.into_iter().enumerate() {
        assert_eq!(row.unwrap(), [i as u8; 600]);
    }
    assert_eq!(thread_compound_stats().0, 6);
}

#[test]
fn drain_failed_retained_close_before_next_open() {
    let s = Server::start(&[
        "--try-group",
        "--max-read",
        "512",
        "--max-open-states-per-client",
        "1",
        "--fail-on",
        "CLOSE:1:IO",
    ]);
    fs::write(s.path.join("big"), [1; 600]).unwrap();
    let c = s.client();
    assert!(c.vread_each(&["big"]).unwrap()[0].is_err());
    assert_eq!(c.vread(&["big"]).unwrap()[0], [1; 600]);
}

#[test]
fn inline_close_error_charges_the_confirmed_read() {
    let s = Server::start(&["--try-group", "--fail-on", "CLOSE:1:IO"]);
    fs::write(s.path.join("a"), "abc").unwrap();
    fs::write(s.path.join("b"), "defg").unwrap();
    let rows = s
        .client()
        .read_files_native(
            &["a", "b"],
            vfsi_sync::ReadAllOptions::new().with_max_total_bytes(6),
        )
        .unwrap();
    let error = rows[0].as_ref().unwrap_err();
    let Some(vfsi_core::IoProgress::Read(progress)) = error.progress() else {
        panic!("missing inline read")
    };
    assert_eq!(progress.data().unwrap(), b"abc");
    assert!(progress.eof());
    assert_eq!(
        rows[1].as_ref().unwrap_err().cause().kind(),
        ErrorKind::FileTooLarge
    );
}

#[test]
fn lost_close_promotes_read_error_without_losing_prefix() {
    let s = Server::start(&[
        "--try-group",
        "--max-read",
        "512",
        "--fail-on",
        "READ:2:IO",
        "--drop-uncached-reply-on",
        "CLOSE:1",
    ]);
    fs::write(s.path.join("a"), [7; 600]).unwrap();
    let c = FsClient::new(
        NfsVecFs::builder(&s.host)
            .experimental_try_group(true)
            .request_timeout(std::time::Duration::from_secs(1))
            .connect()
            .unwrap(),
    );
    let rows = c
        .read_files_native(&["a"], vfsi_sync::ReadAllOptions::new())
        .unwrap();
    let error = rows[0].as_ref().unwrap_err();
    assert_eq!(error.state(), vfsi_core::FailureState::Unknown);
    assert_eq!(
        vfsi_nfs::native_status(error.cause()),
        Some(vfsi_core::StatusCode::Nfs(nfsv41_sys::nfsstat4_NFS4ERR_IO))
    );
    let Some(vfsi_core::IoProgress::Read(progress)) = error.progress() else {
        panic!("missing prefix")
    };
    assert_eq!(progress.data().unwrap(), [7; 512]);
    assert!(!progress.eof());
}

#[test]
fn drain_failed_fallback_close_before_group_open() {
    let s = Server::start(&[
        "--try-group",
        "--max-open-states-per-client",
        "1",
        "--fail-on",
        "CLOSE:1:IO",
    ]);
    fs::write(s.path.join("file"), "content").unwrap();
    std::os::unix::fs::symlink("file", s.path.join("link")).unwrap();
    let c = s.client();
    let rows = c.vread_each(&["link"]).unwrap();
    let failure = rows[0].as_ref().unwrap_err();
    assert_eq!(
        vfsi_nfs::native_status(failure.cause()),
        Some(vfsi_core::StatusCode::Nfs(nfsv41_sys::nfsstat4_NFS4ERR_IO))
    );
    thread_compound_stats();
    assert_eq!(c.vread(&["file"]).unwrap()[0], b"content");
    assert_eq!(thread_compound_stats().0, 2);
}

#[test]
fn expired_initial_sequence_recovers_after_local_fallback() {
    let s = Server::start(&["--try-group", "--lease-seconds", "1"]);
    let mut fs = NfsVecFs::builder(&s.host)
        .experimental_try_group(true)
        .connect()
        .unwrap();
    // Leave room for the short group but not the first name plus root FH.
    fs.set_max_compound_bytes(1400);
    let c = FsClient::new(fs);
    let long = "x".repeat(190);
    fs::write(s.path.join("short"), "ok").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1200));
    let rows = c.vread_each(&[long.as_str(), "short"]).unwrap();
    assert_eq!(rows[1].as_ref().unwrap(), b"ok");
    assert_eq!(
        rows[0].as_ref().unwrap_err().cause().kind(),
        ErrorKind::NotFound
    );
}

#[test]
fn continuations_bound_the_cohort_and_probe_eof_one_at_a_time() {
    let s = Server::start(&["--try-group"]);
    fs::write(s.path.join("file"), "abc").unwrap();
    let c = s.client();
    for budget in [4, 5] {
        thread_compound_stats();
        let rows = c
            .read_files_native(
                &["file"; 4],
                vfsi_sync::ReadAllOptions::new().with_max_total_bytes(budget),
            )
            .unwrap();
        // Four first bytes, one optional extra byte, then four EOF probes.
        assert_eq!(thread_compound_stats().0, 1 + (budget as u64 - 4) + 4 + 1);
        for (index, row) in rows.into_iter().enumerate() {
            let error = row.unwrap_err();
            assert_eq!(error.cause().kind(), ErrorKind::FileTooLarge);
            let Some(vfsi_core::IoProgress::Read(prefix)) = error.progress() else {
                panic!("missing bounded prefix")
            };
            let len = if index == 0 { budget - 3 } else { 1 };
            assert_eq!(prefix.data().unwrap(), &b"abc"[..len]);
            assert!(!prefix.eof());
        }
    }
}

use vfsi_core::{
    Vfsi,
    api::{Attributes, AttrsOptions},
};

#[test]
fn metadata_misses_masks_and_duplicates_keep_indices() {
    let s = Server::start_with_options(&["--try-group"], true);
    fs::create_dir(s.path.join("d")).unwrap();
    fs::write(s.path.join("d/a"), "hello").unwrap();
    let c = s.client();
    for fields in [
        Attributes::empty(),
        Attributes::SIZE,
        Attributes::stat(),
        Attributes::all(),
    ] {
        thread_compound_stats();
        let rows = c
            .vattrs_each(
                &["absent", "d/a", "d/b", "d", "d/a", "missing"],
                fields.into(),
            )
            .unwrap();
        assert_eq!(thread_compound_stats().0, 1, "{rows:?}");
        assert_eq!(rows.len(), 6);
        for i in [0, 2, 5] {
            assert_eq!(
                rows[i].as_ref().unwrap_err().cause().kind(),
                ErrorKind::NotFound
            );
        }
        for i in [1, 4] {
            let attr = rows[i].as_ref().unwrap();
            assert!(attr.is_file());
            assert_eq!(attr.len(), fields.contains(Attributes::SIZE).then_some(5));
            assert_eq!(
                attr.modified().is_some(),
                fields.contains(Attributes::MTIME)
            );
        }
        assert!(rows[3].as_ref().unwrap().is_dir());
    }
    thread_compound_stats();
    let all = c.vattrs_each(&["absent"; 64], AttrsOptions::new()).unwrap();
    assert!(
        all.iter()
            .all(|r| r.as_ref().unwrap_err().cause().kind() == ErrorKind::NotFound)
    );
    assert_eq!(thread_compound_stats().0, 1);
}

#[test]
fn metadata_matches_ordinary_symlink_resolution() {
    use std::os::unix::fs::symlink;
    let s = Server::start(&["--try-group"]);
    fs::create_dir(s.path.join("d")).unwrap();
    fs::write(s.path.join("d/a"), "abc").unwrap();
    symlink("d", s.path.join("parent")).unwrap();
    symlink("d/a", s.path.join("link")).unwrap();
    symlink("missing", s.path.join("dangling")).unwrap();
    let c = s.client();
    let plain = FsClient::new(NfsVecFs::builder(&s.host).connect().unwrap());
    for follow in [false, true] {
        let query = |client: &FsClient<NfsVecFs>| {
            client
                .vattrs_each(
                    &[
                        "link", "dangling", "parent/a", "d/a/", "d/a", "/", "d/a/sub",
                    ],
                    AttrsOptions::new().with_follow_final_symlink(follow),
                )
                .unwrap()
                .into_iter()
                .map(|r| {
                    r.map(|a| (a.file_type(), a.len()))
                        .map_err(|e| e.cause().kind())
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(query(&c), query(&plain));
    }
}

#[test]
fn metadata_readlink_and_statfs_preserve_fallbacks() {
    use std::os::unix::fs::symlink;
    let s = Server::start(&["--try-group"]);
    fs::create_dir(s.path.join("d")).unwrap();
    fs::write(s.path.join("d/a"), "abc").unwrap();
    symlink("d", s.path.join("p")).unwrap();
    symlink("a", s.path.join("d/link")).unwrap();
    symlink("absent", s.path.join("d/bad")).unwrap();
    let c = s.client();
    thread_compound_stats();
    let links = c
        .vread_link_each(&["d/link", "d/missing", "d/bad", "d/link"])
        .unwrap();
    assert_eq!(thread_compound_stats().0, 1, "{links:?}");
    assert_eq!(links[0].as_ref().unwrap().to_str(), Some("a"));
    assert_eq!(
        links[1].as_ref().unwrap_err().cause().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(links[2].as_ref().unwrap().to_str(), Some("absent"));
    assert!(links[3].is_ok());
    thread_compound_stats();
    let stats = c
        .vfilesystem_stats_each(&["d/a", "missing", "d", "d/a"])
        .unwrap();
    assert_eq!(thread_compound_stats().0, 1, "{stats:?}");
    assert!(stats[0].as_ref().unwrap().total_bytes().is_some());
    assert_eq!(
        stats[1].as_ref().unwrap_err().cause().kind(),
        ErrorKind::NotFound
    );
    assert!(stats[2].is_ok() && stats[3].is_ok());
    let plain = FsClient::new(NfsVecFs::builder(&s.host).connect().unwrap());
    let paths = ["p/link", "d/bad", "d/link/", "p/a", "d/a", "/", "d/link"];
    let query = |client: &FsClient<NfsVecFs>| {
        (
            client
                .vread_link_each(&paths)
                .unwrap()
                .into_iter()
                .map(|r| r.map_err(|e| e.cause().kind()))
                .collect::<Vec<_>>(),
            client
                .vfilesystem_stats_each(&paths)
                .unwrap()
                .into_iter()
                .map(|r| r.map(|s| s.total_bytes()).map_err(|e| e.cause().kind()))
                .collect::<Vec<_>>(),
        )
    };
    assert_eq!(query(&c), query(&plain));
}

#[test]
fn metadata_replay_with_mixed_groups_and_ledger() {
    let mut s =
        Server::start_with_options(&["--try-group", "--drop-reply-on", "TRY_GROUP:1"], true);
    run_wire_test(&s, "metadata");
    s.restart();
    let client = FsClient::new(NfsVecFs::builder(&s.host).connect().unwrap());
    assert_eq!(client.vread(&["a"]).unwrap()[0], b"replacement");
}

#[test]
fn metadata_v1_peer_falls_back_without_disabling_group_reads() {
    let s = Server::start(&["--try-group", "--fail-on", "TRY_GROUP:2:NOTSUPP"]);
    fs::write(s.path.join("a"), "abc").unwrap();
    let c = s.client();
    thread_compound_stats();
    let attrs = c
        .vattrs_each(&["absent", "a"], AttrsOptions::new())
        .unwrap();
    assert_eq!(
        attrs[0].as_ref().unwrap_err().cause().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(attrs[1].as_ref().unwrap().len(), Some(3));
    assert_eq!(thread_compound_stats().0, 2);
    thread_compound_stats();
    assert!(c.vread_each(&["absent", "a"]).unwrap()[1].is_ok());
    assert_eq!(thread_compound_stats().0, 1);
}

#[test]
fn metadata_lookup_access_failure_is_local() {
    let s = Server::start(&["--try-group", "--fail-on", "LOOKUP:2:ACCESS"]);
    fs::write(s.path.join("a"), "abc").unwrap();
    let c = s.client();
    thread_compound_stats();
    let attrs = c.vattrs_each(&["a"; 3], AttrsOptions::new()).unwrap();
    assert!(attrs[0].is_ok() && attrs[2].is_ok(), "{attrs:?}");
    assert_eq!(
        attrs[1].as_ref().unwrap_err().cause().kind(),
        ErrorKind::PermissionDenied
    );
    assert_eq!(thread_compound_stats().0, 1);
}

#[test]
fn metadata_reconnect_and_wave_boundaries() {
    let s = Server::start(&["--try-group", "--lease-seconds", "1"]);
    let c = s.client();
    std::thread::sleep(std::time::Duration::from_millis(1200));
    let attrs = c.vattrs_each(&["absent"; 5], AttrsOptions::new()).unwrap();
    assert!(
        attrs
            .iter()
            .all(|a| a.as_ref().unwrap_err().cause().kind() == ErrorKind::NotFound),
        "{attrs:?}"
    );
    thread_compound_stats();
    let attrs = c
        .vattrs_each(&["absent"; 256], AttrsOptions::new())
        .unwrap();
    assert_eq!(attrs.len(), 256);
    assert!(
        attrs
            .iter()
            .all(|a| a.as_ref().unwrap_err().cause().kind() == ErrorKind::NotFound)
    );
    assert_eq!(thread_compound_stats().0, 2);
}

#[test]
fn metadata_failed_parent_is_not_shared_and_success_is_scoped_to_one_compound() {
    let s = Server::start(&["--try-group", "--fail-on", "LOOKUP:1:ACCESS"]);
    fs::create_dir(s.path.join("dir")).unwrap();
    fs::write(s.path.join("dir/a"), "old").unwrap();
    let c = s.client();
    thread_compound_stats();
    let rows = c
        .vattrs_each(
            &["dir/a", "dir/a", "dir/missing", "dir/a"],
            AttrsOptions::new(),
        )
        .unwrap();
    assert_eq!(
        rows[0].as_ref().unwrap_err().cause().kind(),
        ErrorKind::PermissionDenied
    );
    assert_eq!(rows[1].as_ref().unwrap().len(), Some(3));
    assert_eq!(
        rows[2].as_ref().unwrap_err().cause().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(rows[3].as_ref().unwrap().len(), Some(3));
    assert_eq!(thread_compound_stats().0, 1);
    fs::rename(s.path.join("dir"), s.path.join("old")).unwrap();
    fs::create_dir(s.path.join("dir")).unwrap();
    fs::write(s.path.join("dir/a"), "replacement").unwrap();
    assert_eq!(c.vattrs(&["dir/a"]).unwrap()[0].len(), Some(11));
}

#[test]
fn metadata_splits_request_and_falls_back_only_for_ineligible_paths() {
    let s = Server::start(&["--try-group"]);
    let deep = "d/".repeat(29);
    fs::create_dir_all(s.path.join(&deep)).unwrap();
    let deep = format!("{deep}leaf");
    fs::write(s.path.join(&deep), "abc").unwrap();
    fs::write(s.path.join("leaf"), "x").unwrap();
    let mut backend = NfsVecFs::builder(&s.host)
        .experimental_try_group(true)
        .connect()
        .unwrap();
    backend.set_max_compound_bytes(4096);
    let c = FsClient::new(backend);
    let mut paths = vec!["missing"; 128];
    paths[0] = "leaf";
    paths[59] = &deep;
    paths[127] = "leaf";
    thread_compound_stats();
    let rows = c.vattrs_each(&paths, AttrsOptions::new()).unwrap();
    assert_eq!(rows.len(), 128);
    for (i, row) in rows.into_iter().enumerate() {
        match i {
            0 | 127 => assert_eq!(row.unwrap().len(), Some(1)),
            59 => assert_eq!(row.unwrap().len(), Some(3)),
            _ => assert_eq!(row.unwrap_err().cause().kind(), ErrorKind::NotFound),
        }
    }
    assert_eq!(thread_compound_stats().0, 3);
}

#[test]
fn metadata_outer_rejection_preserves_prefix_and_unattempted_suffix() {
    use nfsv41_sys::*;
    use vfsi_core::FailureState;
    // The first two groups are version probes. Reject the second data group.
    for (name, status) in [
        ("IO", nfsstat4_NFS4ERR_IO),
        ("INVAL", nfsstat4_NFS4ERR_INVAL),
        ("SYMLINK", nfsstat4_NFS4ERR_SYMLINK),
        ("REQ_TOO_BIG", nfsstat4_NFS4ERR_REQ_TOO_BIG),
        ("TOO_MANY_OPS", nfsstat4_NFS4ERR_TOO_MANY_OPS),
    ] {
        let s = Server::start(&["--try-group", "--fail-on", &format!("TRY_GROUP:4:{name}")]);
        fs::write(s.path.join("a"), "abc").unwrap();
        let c = s.client();
        thread_compound_stats();
        let rows = c.vattrs_each(&["a"; 3], AttrsOptions::new()).unwrap();
        assert_eq!(rows[0].as_ref().unwrap().len(), Some(3));
        for (row, state) in rows[1..]
            .iter()
            .zip([FailureState::Failed, FailureState::NotAttempted])
        {
            let error = row.as_ref().unwrap_err();
            assert_eq!(error.state(), state);
            assert_eq!(
                vfsi_nfs::native_status(error.cause()),
                Some(vfsi_core::StatusCode::Nfs(status))
            );
        }
        assert_eq!(thread_compound_stats().0, 1);
    }
}

#[test]
fn metadata_only_retries_inner_symlink_in_a_rejected_batch() {
    // A real ancestor symlink and an outer rejection carry the same status.
    let s = Server::start(&["--try-group", "--fail-on", "TRY_GROUP:4:SYMLINK"]);
    fs::create_dir(s.path.join("d")).unwrap();
    fs::write(s.path.join("d/a"), "abc").unwrap();
    std::os::unix::fs::symlink("d", s.path.join("parent")).unwrap();
    let c = s.client();
    let rows = c
        .vattrs_each(&["parent/a", "d/a", "d/a"], AttrsOptions::new())
        .unwrap();
    assert_eq!(rows[0].as_ref().unwrap().len(), Some(3));
    assert_eq!(
        rows[1].as_ref().unwrap_err().state(),
        vfsi_core::FailureState::Failed
    );
    assert_eq!(
        rows[2].as_ref().unwrap_err().state(),
        vfsi_core::FailureState::NotAttempted
    );
}

#[test]
fn metadata_outer_symlink_does_not_trigger_path_resolution() {
    for links in [true, false] {
        let s = Server::start(&["--try-group", "--fail-on", "TRY_GROUP:3:SYMLINK"]);
        std::os::unix::fs::symlink("target", s.path.join("link")).unwrap();
        let c = s.client();
        thread_compound_stats();
        let error = if links {
            c.vread_link_each(&["link"]).unwrap().remove(0).unwrap_err()
        } else {
            c.vfilesystem_stats_each(&["link"])
                .unwrap()
                .remove(0)
                .unwrap_err()
        };
        assert_eq!(error.state(), vfsi_core::FailureState::Failed);
        assert_eq!(
            vfsi_nfs::native_status(error.cause()),
            Some(vfsi_core::StatusCode::Nfs(
                nfsv41_sys::nfsstat4_NFS4ERR_SYMLINK
            ))
        );
        assert_eq!(thread_compound_stats().0, 1);
    }
}

#[test]
fn metadata_regression_local_errors_survive_outer_failure() {
    use vfsi_core::FailureState;
    for links in [true, false] {
        let s = Server::start(&["--try-group", "--fail-on", "TRY_GROUP:3:IO"]);
        let c = s.client();
        let errors: Vec<_> = if links {
            c.vread_link_each(&["bad/.", "link", "bad\0name"])
                .unwrap()
                .into_iter()
                .map(Result::unwrap_err)
                .collect()
        } else {
            c.vfilesystem_stats_each(&["bad\0name", "file", "bad\0name"])
                .unwrap()
                .into_iter()
                .map(Result::unwrap_err)
                .collect()
        };
        assert_eq!(errors[0].state(), FailureState::NotAttempted);
        assert_eq!(
            errors[0].cause().kind(),
            if links {
                ErrorKind::NotADirectory
            } else {
                ErrorKind::InvalidInput
            }
        );
        assert_eq!(errors[1].state(), FailureState::Failed);
        assert_eq!(
            vfsi_nfs::native_status(errors[1].cause()),
            Some(vfsi_core::StatusCode::Nfs(nfsv41_sys::nfsstat4_NFS4ERR_IO))
        );
        assert_eq!(errors[2].cause().kind(), ErrorKind::InvalidInput);
    }
}

#[test]
fn metadata_regression_poisoned_session_is_not_attempted() {
    use vfsi_core::FailureState;
    let s = Server::start(&["--try-group", "--drop-reply-on", "TRY_GROUP:3"]);
    let metrics = vfsi_nfs::telemetry::Telemetry::default();
    let c = FsClient::new(
        NfsVecFs::builder(&s.host)
            .experimental_try_group(true)
            .telemetry(metrics.clone())
            .auto_reconnect(false)
            .request_timeout(std::time::Duration::from_secs(1))
            .connect()
            .unwrap(),
    );
    let lost = c.vread_link_each(&["link"]).unwrap();
    assert_eq!(lost[0].as_ref().unwrap_err().state(), FailureState::Unknown);
    let links = c.vread_link_each(&["link", "missing"]).unwrap();
    let stats = c.vfilesystem_stats_each(&["file", "missing"]).unwrap();
    assert_eq!(metrics.snapshot().calls, 1);
    for err in links
        .into_iter()
        .map(Result::unwrap_err)
        .chain(stats.into_iter().map(Result::unwrap_err))
    {
        assert_eq!(err.state(), FailureState::NotAttempted);
        assert!(vfsi_nfs::transport_kind(err.cause()).is_some());
    }
}

#[test]
fn metadata_regression_referrals_stop_resolution() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let s = Server::start(&["--try-group", "--referrals"]);
    fs::create_dir(s.path.join("marker")).unwrap();
    fs::set_permissions(s.path.join("marker"), fs::Permissions::from_mode(0o1600)).unwrap();
    symlink("target", s.path.join("link")).unwrap();
    let paths = ["marker", "marker/a", "marker/b", "link"];
    let moved = Some(vfsi_core::StatusCode::Nfs(
        nfsv41_sys::nfsstat4_NFS4ERR_MOVED,
    ));
    for grouped in [false, true] {
        let c = FsClient::new(
            NfsVecFs::builder(&s.host)
                .experimental_try_group(grouped)
                .connect()
                .unwrap(),
        );
        let stats = c.vfilesystem_stats_each(&paths).unwrap();
        let links = c.vread_link_each(&paths).unwrap();
        for i in 0..3 {
            assert_eq!(
                vfsi_nfs::native_status(links[i].as_ref().unwrap_err().cause()),
                moved,
                "readlink {i} grouped={grouped}"
            );
            assert_eq!(
                vfsi_nfs::native_status(stats[i].as_ref().unwrap_err().cause()),
                moved,
                "statfs {i} grouped={grouped}"
            );
        }
        assert_eq!(links[3].as_ref().unwrap().to_str(), Some("target"));
        if grouped {
            let attrs = c
                .vattrs_each(&paths, AttrsOptions::new().with_follow_final_symlink(false))
                .unwrap();
            for row in &attrs[..3] {
                assert_eq!(
                    vfsi_nfs::native_status(row.as_ref().unwrap_err().cause()),
                    moved
                );
            }
            assert!(attrs[3].is_ok());
        }
    }
}
