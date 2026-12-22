#![cfg(windows)]
mod support;
use std::path::Path;
use vfsi_sync::{FailureState, test_support::*};
use vfsi_windows::{backend, rooted_client};

#[test]
fn run_suite_windows() {
    let temp = support::TempDir::new().unwrap();
    let mut b = backend(&temp.0).unwrap();
    run_suite(&mut b, "/suite");
}
#[test]
fn read_vector_outcomes_windows() {
    let temp = support::TempDir::new().unwrap();
    let mut b = backend(&temp.0).unwrap();
    read_vector_outcomes(&mut b, Path::new("/reads"));
}
#[test]
fn write_vector_outcomes_windows() {
    let temp = support::TempDir::new().unwrap();
    let mut b = backend(&temp.0).unwrap();
    write_vector_outcomes(&mut b, Path::new("/writes"), FailureState::Failed);
}
#[test]
fn raw_file_path_intent_windows() {
    let temp = support::TempDir::new().unwrap();
    let mut b = backend(&temp.0).unwrap();
    raw_file_path_intent(&mut b, Path::new("/"));
}
#[test]
fn public_read_outcomes_windows() {
    let temp = support::TempDir::new().unwrap();
    let client = rooted_client(&temp.0).unwrap();
    let other = rooted_client(&temp.0).unwrap();
    public_read_outcomes(&client, &other, "/");
}
#[test]
fn public_sync_outcomes_windows() {
    let temp = support::TempDir::new().unwrap();
    let client = rooted_client(&temp.0).unwrap();
    let other = rooted_client(&temp.0).unwrap();
    public_sync_outcomes(&client, &other, "/");
}
#[test]
fn public_close_outcomes_windows() {
    let temp = support::TempDir::new().unwrap();
    let client = rooted_client(&temp.0).unwrap();
    let other = rooted_client(&temp.0).unwrap();
    public_close_outcomes(&client, &other, "/");
}
#[test]
fn public_write_outcomes_windows() {
    let temp = support::TempDir::new().unwrap();
    let client = rooted_client(&temp.0).unwrap();
    let other = rooted_client(&temp.0).unwrap();
    public_write_outcomes(&client, &other, "/", FailureState::Failed);
}
#[test]
fn pruning_windows() {
    let temp = support::TempDir::new().unwrap();
    let client = rooted_client(&temp.0).unwrap();
    let fixture = rooted_client(&temp.0).unwrap();
    run_pruning_suite(&client, &fixture, "/prune", true);
}

#[cfg(feature = "test-faults")]
#[test]
fn registration_failure_releases_only_its_handle() {
    use std::sync::Arc;
    use vfsi_core::internal::faults::{FaultScript, OpenFaultPoint};
    use vfsi_sync::backend::{HandleBackend, VectorBackend};
    let temp = support::TempDir::new().unwrap();
    let mut b = backend(&temp.0).unwrap();
    let faults = Arc::new(FaultScript::one(
        OpenFaultPoint::AfterRegister { index: 1 },
        std::io::ErrorKind::Other.into(),
    ));
    b.set_fault_injector(faults.clone());
    let mut results = b
        .vopen_raw_impl(
            &[Path::new("a"), Path::new("b")],
            &[libc::O_CREAT | libc::O_RDWR; 2],
            &[0o666; 2],
        )
        .unwrap();
    assert!(faults.is_consumed());
    assert!(results.pop().unwrap().is_err());
    assert_eq!(b.test_open_handle_count(), 1);
    b.close_impl(&results.pop().unwrap().unwrap()).unwrap();
    assert_eq!(b.test_open_handle_count(), 0);
}

#[test]
fn process_vectors_and_raw_path_intent() {
    let temp = support::TempDir::new().unwrap();
    let mut b = vfsi_windows::WindowsBackend::process(vfsi_windows::WindowsIo);
    read_vector_outcomes(&mut b, &temp.0.join("reads"));
    write_vector_outcomes(&mut b, &temp.0.join("writes"), FailureState::Failed);
    raw_file_path_intent(&mut b, &temp.0);
}

#[test]
fn append_after_truncate_uses_end_even_with_explicit_offset() {
    use vfsi_sync::{
        VfOffset, WriteOp,
        backend::{HandleBackend, VectorBackend},
    };
    let tmp = support::TempDir::new().unwrap();
    let mut rooted = backend(&tmp.0).unwrap();
    let mut process = vfsi_windows::WindowsBackend::process(vfsi_windows::WindowsIo);
    process.chdir(&tmp.0).unwrap();
    for b in [&mut process, &mut rooted] {
        std::fs::write(tmp.0.join("file"), b"stale").unwrap();
        let f = b
            .open_raw_impl(
                Path::new("file"),
                libc::O_WRONLY | libc::O_APPEND | libc::O_TRUNC,
                0,
            )
            .unwrap();
        let writes = [
            WriteOp::new(&f, VfOffset::At(4), b"a".as_slice()),
            WriteOp::new(&f, VfOffset::At(0), b"b".as_slice()),
        ];
        let results = b.vwrite_impl(&writes).unwrap();
        assert_eq!(results[0].as_ref().unwrap().offset, 0);
        assert_eq!(results[1].as_ref().unwrap().offset, 1);
        b.close_impl(&f).unwrap();
        assert_eq!(std::fs::read(tmp.0.join("file")).unwrap(), b"ab");
    }
}

#[test]
fn concurrent_append_offsets_identify_each_record() {
    use vfsi_sync::{
        VfOffset, WriteOp,
        backend::{HandleBackend, VectorBackend},
    };
    let tmp = support::TempDir::new().unwrap();
    std::fs::write(tmp.0.join("log"), b"").unwrap();
    let barrier = std::sync::Barrier::new(4);
    let records = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4u32)
            .map(|worker| {
                let barrier = &barrier;
                let root = &tmp.0;
                scope.spawn(move || {
                    let mut b = backend(root).unwrap();
                    let f = b
                        .open_raw_impl(Path::new("log"), libc::O_WRONLY | libc::O_APPEND, 0)
                        .unwrap();
                    barrier.wait();
                    (0..128)
                        .map(|i| {
                            let bytes = (worker * 128 + i).to_le_bytes();
                            let w = WriteOp::new(&f, VfOffset::Cur, bytes.as_slice());
                            let out = b.vwrite_impl(&[w]).unwrap().pop().unwrap().unwrap();
                            (out.offset as usize, bytes)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect::<Vec<_>>()
    });
    let data = std::fs::read(tmp.0.join("log")).unwrap();
    assert_eq!(data.len(), records.len() * 4);
    for (offset, bytes) in records {
        assert_eq!(&data[offset..offset + 4], &bytes)
    }
}

#[test]
fn create_tree_and_stream_windows() {
    use std::{fs, io::Write};
    use vfsi_sync::{FailureState, TreeEntry, TreeOptions, VfsiExt};
    let temp = support::TempDir::new().unwrap();
    let client = rooted_client(&temp.0).unwrap();
    client
        .create_tree(
            "out",
            &[
                TreeEntry::file("docs/a", b"original"),
                TreeEntry::dir("empty"),
                TreeEntry::file("zero", b""),
            ],
        )
        .unwrap();
    let out = temp.0.join("out");
    assert!(out.join("empty").is_dir());
    assert_eq!(fs::metadata(out.join("zero")).unwrap().len(), 0);
    let results = client
        .create_tree_each(
            "out",
            &[
                TreeEntry::file("docs/a", b"bad"),
                TreeEntry::file("zero/b", b"bad"),
                TreeEntry::file("docs/b", b"ok"),
            ],
        )
        .unwrap();
    assert!(results[0].is_err());
    assert_eq!(
        results[1].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    assert!(results[2].is_ok(), "{results:?}");
    assert_eq!(fs::read(out.join("docs/a")).unwrap(), b"original");
    assert_eq!(fs::read(out.join("docs/b")).unwrap(), b"ok");
    let mut writer = client
        .tree_writer("out", TreeOptions::new().with_max_bytes(6))
        .unwrap();
    writer.mkdir("empty").unwrap();
    let mut file = writer.create_file("new/data").unwrap();
    file.write_all(b"ab").unwrap();
    file.write_all(b"cd").unwrap();
    file.finish().unwrap();
    writer.write("new/next", b"ef").unwrap();
    assert!(writer.write("over", b"g").is_err());
    writer.finish().unwrap();
    assert_eq!(fs::read(out.join("new/data")).unwrap(), b"abcd");
    assert!(!out.join("over").exists());
}

#[test]
fn create_tree_does_not_follow_directory_links() {
    use vfsi_sync::{TreeEntry, TreeOptions, VfsiExt};
    let temp = support::TempDir::new().unwrap();
    let client = rooted_client(&temp.0).unwrap();
    let out = temp.0.join("out");
    std::fs::create_dir_all(out.join("real")).unwrap();
    std::os::windows::fs::symlink_dir("real", out.join("alias")).unwrap();
    assert!(
        client
            .create_tree("out", &[TreeEntry::file("alias/x", b"x")])
            .is_err()
    );
    let mut writer = client.tree_writer("out", TreeOptions::new()).unwrap();
    assert!(writer.write("alias/y", b"y").is_err());
    writer.finish().unwrap();
    assert_eq!(std::fs::read_dir(out.join("real")).unwrap().count(), 0);
}
