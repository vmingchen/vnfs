#![doc = "Shared backend contract assertions for VFSI integration tests."]

//! A capability-aware shared test suite run against every [`VectorBackend`]
//! implementation. Portable behavior must match on all backends; optional
//! Unix semantics are asserted only when advertised.

use crate::backend::VectorBackend;
use crate::*;
use std::path::{Path, PathBuf};

/// Check exclusive creation and explicit truncation in a fresh client root.
pub fn exclusive_create_shortcuts(fs: &impl Vfsi) {
    use std::io::ErrorKind;
    fs.create("existing").unwrap().close().unwrap();
    fs.write("existing", b"keep").unwrap();
    let error = fs.create("existing").err().expect("existing name");
    assert_eq!(error.kind(), ErrorKind::AlreadyExists);
    assert_eq!(fs.read("existing").unwrap(), b"keep");

    fs.vclose(fs.vcreate(&["one", "two"]).unwrap()).unwrap();
    let error = fs
        .vcreate(&["fresh", "existing"])
        .err()
        .expect("batch conflict");
    assert_eq!(error.index(), Some(1));
    assert_eq!(error.cause().kind(), ErrorKind::AlreadyExists);
    assert_eq!(fs.read("existing").unwrap(), b"keep");

    let truncate = OpenOptions::new().with_write(true).with_truncate(true);
    let missing = fs
        .open_with("absent", truncate)
        .err()
        .expect("existing file required");
    assert_eq!(missing.kind(), ErrorKind::NotFound);
    fs.open_with("existing", truncate).unwrap().close().unwrap();
    assert!(fs.read("existing").unwrap().is_empty());

    fs.write("one", b"old").unwrap();
    let files = fs
        .vopen_with(&["one", "absent"], truncate.with_create(true))
        .unwrap();
    fs.vclose(files).unwrap();
    assert!(fs.read("one").unwrap().is_empty());
    assert!(fs.read("absent").unwrap().is_empty());
}

/// Extract the native code and attribute missing-status failures to the assertion site.
#[track_caller]
pub fn test_native_code(error: &std::io::Error) -> u32 {
    match vfsi_core::native_status(error) {
        Some(
            vfsi_core::StatusCode::Errno(code)
            | vfsi_core::StatusCode::Nfs(code)
            | vfsi_core::StatusCode::Smb(code),
        ) => code,
        _ => panic!("expected a native status, got {error:?}"),
    }
}

mod stream_results;
pub use stream_results::public_stream_results;

mod directory_results;
pub use directory_results::public_directory_results;

mod copy_experiment;
pub use copy_experiment::copy_new_files_batched;

/// Borrow fixture storage for one vector dispatch without copying payloads.
/// Only available with `test-support`; this adds no production backend hook.
pub fn borrow_writes(writes: &[WriteOp]) -> Vec<WriteOp<&FileOperand, &[u8]>> {
    writes.iter().map(WriteOp::borrowed).collect()
}

/// Run a potentially deadlocking test in an isolated test-harness process.
/// Return `true` in the supervising parent and `false` in the child, which
/// must execute the actual test body. Killing a timed-out child avoids leaving
/// a stuck thread behind in the parent harness.
pub fn supervise_with_deadline(test: &str) -> bool {
    const CHILD: &str = "VFSI_DEADLINE_TEST_CHILD";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        return false;
    }
    let executable = std::env::current_exe().unwrap();
    let inventory = std::process::Command::new(&executable)
        .args(["--exact", test, "--list"])
        .output()
        .expect("validate isolated test name");
    let output = String::from_utf8(inventory.stdout).unwrap();
    assert!(
        inventory.status.success() && output.lines().any(|line| line == format!("{test}: test")),
        "isolated test {test} was not found: {output}"
    );
    let mut child = std::process::Command::new(executable)
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(CHILD, test)
        .spawn()
        .expect("spawn isolated regression test");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().expect("poll regression test") {
            assert!(status.success(), "isolated test {test} failed: {status}");
            return true;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("test {test} exceeded its 30-second deadline (possible deadlock)");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Run a broad set of vectorized-filesystem assertions against `fs`, using
/// paths under `base` (which must be unique per caller).
pub fn run_suite(fs: &mut impl VectorBackend, base: &str) {
    let capabilities = fs.capabilities();
    let posix_metadata = capabilities.contains(Capabilities::POSIX_METADATA);
    let symlinks = capabilities.contains(Capabilities::SYMLINKS);
    let hardlinks = capabilities.contains(Capabilities::HARDLINKS);
    // SMB reports synthetic modes and delegates conventional creation modes
    // to the share ACL, so keep its shared conformance fixtures on defaults.
    let directory_mode = if posix_metadata { 0o755 } else { 0o777 };
    let file_mode = if posix_metadata { 0o644 } else { 0o666 };
    let subdirectory_mode = if posix_metadata { 0o750 } else { 0o777 };
    let dir = format!("{}/suite", base);
    fs.ensure_dir_impl(Path::new(&dir), directory_mode)
        .expect("ensure_dir");
    check_entry_removal_results(fs, &dir, directory_mode);
    let f = format!("{}/f.txt", dir);

    // vwrite_impl / vread_impl via paths.
    let payload = b"the quick brown fox jumps over the lazy dog".to_vec();
    let mut w = WriteOp::from_path(&f, VfOffset::At(0), payload.clone());
    w = w.with_creation();
    let wr = &fs
        .vwrite_impl(&borrow_writes(&[w]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            crate::internal::collect_vec_result(Ok(outcomes), count)
        })
        .expect("writev")[0];
    assert_eq!(wr.bytes_written, payload.len());
    let error = fs
        .ensure_dir_impl(Path::new(&f), directory_mode)
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotADirectory);

    let r = &fs
        .vread_impl(&[ReadOp::from_path(&f, VfOffset::At(0), payload.len())])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            crate::internal::collect_vec_result(Ok(outcomes), count)
        })
        .expect("readv")[0];
    assert_eq!(r.data, payload);
    // eof is the backend's EOF signal: NFS reports it for an exact-to-EOF
    // read, the std::fs backend only for short reads. Either way no more data
    // is available, so only the data itself is asserted here.

    // Whole-file vectors are bounded by one aggregate caller-selected limit.
    let whole_a = format!("{}/whole-a", dir);
    let whole_b = format!("{}/whole-b", dir);
    fs.vwrite_impl(&borrow_writes(&[
        WriteOp::at(FileOperand::from_path(&whole_a), 0, b"abc".to_vec()).with_creation(),
        WriteOp::at(FileOperand::from_path(&whole_b), 0, b"def".to_vec()).with_creation(),
    ]))
    .map_err(vfsi_core::IndexedError::unattributed)
    .and_then(|outcomes| {
        let count = outcomes.len();
        crate::internal::collect_vec_result(Ok(outcomes), count)
    })
    .unwrap();
    let whole_files = [
        FileOperand::from_path(&whole_a),
        FileOperand::from_path(&whole_b),
    ];
    // Exercise a real cross-file vector, not a loop of singleton reads.
    let ranges = fs
        .vread_impl(&[
            ReadOp::at(whole_files[1].clone(), 0, 3),
            ReadOp::at(whole_files[0].clone(), 0, 3),
        ])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            crate::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert_eq!(ranges.len(), 2);
    for (result, (file, data)) in ranges
        .iter()
        .zip([(&whole_files[1], b"def"), (&whole_files[0], b"abc")])
    {
        assert_eq!(&result.file, file);
        assert_eq!(result.offset, 0);
        assert_eq!(&result.data, data);
    }
    assert_eq!(
        fs.vread_all_with_options_impl(&whole_files, ReadAllOptions::new().with_max_total_bytes(6))
            .map_err(vfsi_core::IndexedError::unattributed)
            .and_then(|outcomes| {
                let count = outcomes.len();
                crate::internal::collect_vec_result(Ok(outcomes), count)
            })
            .unwrap(),
        [b"abc".to_vec(), b"def".to_vec()]
    );
    let error = fs
        .vread_all_with_options_impl(&whole_files, ReadAllOptions::new().with_max_total_bytes(5))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            crate::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap_err();
    assert_eq!(
        (
            error.index(),
            vfsi_core::internal::errors::to_errno(error.cause()) as u32
        ),
        (Some(1), libc::EFBIG as u32)
    );
    assert_eq!(
        ReadAllOptions::default().max_total_bytes(),
        DEFAULT_READ_ALLV_MAX_TOTAL_BYTES
    );
    assert_eq!(DEFAULT_READ_ALLV_MAX_TOTAL_BYTES, 16 * 1024 * 1024);

    // stat / exists / file_type.
    let st = fs.stat_impl(Path::new(&f)).expect("stat");
    assert_eq!(st.size, payload.len() as u64);
    if posix_metadata {
        assert!(st.fileid != 0);
        assert!(st.nlink >= 1, "nlink");
        assert_eq!(st.rdev, 0, "rdev of a regular file");
        assert_eq!(fs.lstat_impl(Path::new(&f)).unwrap().fileid, st.fileid);
    }
    // Time attributes are populated (reported in `returned`) on both
    // backends; exact values depend on the filesystem clock semantics.
    if posix_metadata {
        let mut t = VfAttrs {
            file: FileOperand::from_path(&f),
            masks: AttrMask::ATIME | AttrMask::MTIME | AttrMask::CTIME,
            ..VfAttrs::default()
        };
        vfsi_core::internal::collect_vec_result(fs.vgetattrs_impl(std::slice::from_mut(&mut t)), 1)
            .unwrap();
        assert_eq!(
            t.returned,
            AttrMask::ATIME | AttrMask::MTIME | AttrMask::CTIME,
            "time attributes returned"
        );
    }
    // A 4 KiB file occupies at least one 512-byte block on both backends
    // (tmpfs reports 0 blocks for tiny files).
    if posix_metadata {
        let big = format!("{}/big.bin", dir);
        fs.vwrite_impl(&borrow_writes(&[WriteOp::at(
            FileOperand::from_path(&big),
            0,
            vec![b'x'; 4096],
        )
        .with_creation()]))
            .map_err(vfsi_core::IndexedError::unattributed)
            .and_then(|outcomes| {
                let count = outcomes.len();
                crate::internal::collect_vec_result(Ok(outcomes), count)
            })
            .unwrap();
        let mut b = VfAttrs {
            file: FileOperand::from_path(&big),
            masks: AttrMask::BLOCKS,
            ..VfAttrs::default()
        };
        vfsi_core::internal::collect_vec_result(fs.vgetattrs_impl(std::slice::from_mut(&mut b)), 1)
            .unwrap();
        assert!(b.returned.contains(AttrMask::BLOCKS), "blocks returned");
        assert!(b.blocks > 0, "blocks in 512-byte units");
    }
    assert!(fs.exists_impl(Path::new(&f)).unwrap());
    assert_eq!(fs.file_type_impl(Path::new(&f)).unwrap(), VfType::Regular);

    // setattrs: truncate to 5 bytes, then mode.
    {
        let batch_updates = &[VfAttrs {
            file: FileOperand::from_path(&f),
            masks: AttrMask::SIZE,
            size: 5,
            ..VfAttrs::default()
        }];
        vfsi_core::internal::collect_vec_result(
            fs.vsetattrs_raw_impl(batch_updates),
            batch_updates.len(),
        )
        .map(|_| ())
    }
    .expect("setattrsv size");
    assert_eq!(fs.stat_impl(Path::new(&f)).unwrap().size, 5);

    // mkdir.
    let sub = format!("{}/sub", dir);
    fs.mkdir_raw_impl(Path::new(&sub), subdirectory_mode)
        .expect("mkdir");
    assert_eq!(
        fs.stat_impl(Path::new(&sub)).unwrap().ftype,
        VfType::Directory
    );
    if posix_metadata {
        assert_eq!(fs.stat_impl(Path::new(&sub)).unwrap().mode & 0o777, 0o750);
    }

    // open / descriptor write / fseek / descriptor read.
    let tf = fs
        .open_raw_impl(Path::new(&f), libc::O_RDWR, 0)
        .expect("open");
    assert_eq!(fs.fstat_impl(&tf).unwrap().size, 5);
    fs.vwrite_impl(&borrow_writes(&[WriteOp::from_fd(
        tf.fd().unwrap(),
        VfOffset::At(0),
        b"hello".to_vec(),
    )]))
    .map_err(vfsi_core::IndexedError::unattributed)
    .and_then(|outcomes| {
        let count = outcomes.len();
        crate::internal::collect_vec_result(Ok(outcomes), count)
    })
    .expect("writev fd");
    assert_eq!(fs.seek_raw_impl(&tf, 0, SeekFrom::Set).unwrap(), 0);
    let r = &fs
        .vread_impl(&[ReadOp::from_fd(tf.fd().unwrap(), VfOffset::Cur, 5)])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            crate::internal::collect_vec_result(Ok(outcomes), count)
        })
        .expect("readv fd")[0];
    assert_eq!(r.data, b"hello");
    fs.close_impl(&tf).expect("close");

    if symlinks {
        // symlink / readlink.
        let link = format!("{}/ln", dir);
        fs.symlink_raw_impl(Path::new(&f), Path::new(&link))
            .expect("symlink");
        assert_eq!(
            fs.readlink_raw_impl(Path::new(&link)).unwrap(),
            f.as_bytes()
        );

        // stat follows symlinks; lstat does not. (Relative target so both the
        // NFS and std::fs backends can resolve it.)
        let sbase = format!("{}/lnstat", dir);
        let rel = std::path::Path::new(&f)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        fs.symlink_raw_impl(Path::new(&rel), Path::new(&sbase))
            .expect("symlink lnstat");
        assert_eq!(
            fs.stat_impl(Path::new(&sbase)).unwrap().ftype,
            VfType::Regular,
            "stat follows"
        );
        assert_eq!(
            fs.lstat_impl(Path::new(&sbase)).unwrap().ftype,
            VfType::Symlink,
            "lstat stays"
        );
        assert_eq!(
            fs.stat_impl(Path::new(&sbase)).unwrap().size,
            fs.stat_impl(Path::new(&f)).unwrap().size,
            "stat resolves to the target"
        );
    }

    // hardlink.
    if hardlinks {
        let hard = format!("{}/hard", dir);
        fs.vhardlink_impl(&[Path::new(&f)], &[Path::new(&hard)])
            .map_err(vfsi_core::IndexedError::unattributed)
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_core::internal::collect_vec_result(Ok(outcomes), count).map(|_| ())
            })
            .expect("hardlinkv");
        assert_eq!(
            fs.stat_impl(Path::new(&f)).unwrap().fileid,
            fs.stat_impl(Path::new(&hard)).unwrap().fileid
        );
    }

    // rename.
    let renamed = format!("{}/renamed.txt", dir);
    {
        let rename_pairs = &[(
            FileOperand::from_os_path(Path::new(&f)),
            FileOperand::from_os_path(Path::new(&renamed)),
        )];
        vfsi_core::internal::collect_vec_result(fs.vrename_impl(rename_pairs), rename_pairs.len())
            .map(|_| ())
    }
    .expect("renamev");
    assert!(fs.exists_impl(Path::new(&renamed)).unwrap());
    assert!(!fs.exists_impl(Path::new(&f)).unwrap());

    // Strict vopen_raw_impl / vclose_impl.
    let more = format!("{}/more", dir);
    fs.ensure_dir_impl(Path::new(&more), directory_mode)
        .unwrap();
    let paths = [
        format!("{}/a", more),
        format!("{}/b", more),
        format!("{}/c", more),
    ];
    let refs: Vec<&Path> = paths.iter().map(Path::new).collect();
    let files = crate::backend::helpers::open_raw_batch(
        fs,
        &refs,
        &[libc::O_CREAT | libc::O_RDWR; 3],
        &[file_mode; 3],
    )
    .expect("openv");
    assert!(
        fs.vclose_impl(&files)
            .expect("closev")
            .into_iter()
            .all(|result| result.is_ok())
    );

    // Independent native OPEN outcomes retain both successful owners.
    let siblings = [
        format!("{more}/first"),
        format!("{more}/absent/entry"),
        format!("{more}/last"),
    ];
    let refs: Vec<_> = siblings.iter().map(Path::new).collect();
    let outcomes = fs
        .vopen_raw_impl(
            &refs,
            &[libc::O_CREAT | libc::O_EXCL | libc::O_RDWR; 3],
            &[file_mode; 3],
        )
        .unwrap();
    assert_eq!(outcomes.len(), 3);
    let mut opened = Vec::new();
    for (index, outcome) in outcomes.into_iter().enumerate() {
        if index == 1 {
            let error = outcome.unwrap_err();
            assert_eq!(error.state(), vfsi_core::FailureState::Failed);
            let _: &std::io::Error = error.cause();
            assert!(error.progress().is_none());
        } else {
            let file = outcome.unwrap();
            assert_eq!(fs.write_raw_impl(&file, 0, b"owned").unwrap(), 5);
            assert_eq!(fs.read_raw_impl(&file, 0, 5).unwrap(), b"owned");
            opened.push(file);
        }
    }
    assert!(
        fs.vclose_impl(&opened)
            .unwrap()
            .into_iter()
            .all(|result| result.is_ok())
    );

    // listdir (non-recursive) finds entries.
    let entries = fs
        .listdir_impl(Path::new(&dir), AttrMask::default(), 0, false)
        .expect("listdir");
    assert!(
        entries
            .iter()
            .any(|e| e.file.path().unwrap().ends_with("renamed.txt"))
    );
    assert!(
        entries
            .iter()
            .any(|e| e.file.path().unwrap().ends_with("sub"))
    );

    // vlistdirs_impl callback.
    let mut seen = 0usize;
    let mut cb = |_: &VfAttrs, _: &Path| {
        seen += 1;
        true
    };
    fs.vlistdirs_impl(&[Path::new(&dir)], AttrMask::default(), 0, false, &mut cb)
        .expect("listdirv");
    assert!(seen >= 2);

    // dupv extent copy (whole file).
    let copy = format!("{}/copy.txt", dir);
    {
        let copy_pairs = &[ExtentPair::new(&renamed, 0, &copy, 0, None)];
        vfsi_core::internal::collect_vec_result(fs.vcopy_data_impl(copy_pairs), copy_pairs.len())
            .map(|_| ())
    }
    .expect("dupv");
    assert_eq!(
        fs.stat_impl(Path::new(&copy)).unwrap().size,
        fs.stat_impl(Path::new(&renamed)).unwrap().size
    );

    // dupv over a longer existing destination truncates the stale tail.
    let short = format!("{}/short.txt", dir);
    let long = format!("{}/long.txt", dir);
    fs.vwrite_impl(&borrow_writes(&[WriteOp::at(
        FileOperand::from_path(&short),
        0,
        b"ab".to_vec(),
    )
    .with_creation()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            crate::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    fs.vwrite_impl(&borrow_writes(&[WriteOp::at(
        FileOperand::from_path(&long),
        0,
        b"abcdef".to_vec(),
    )
    .with_creation()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            crate::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    {
        let copy_pairs = &[ExtentPair::new(&short, 0, &long, 0, None)];
        vfsi_core::internal::collect_vec_result(fs.vcopy_data_impl(copy_pairs), copy_pairs.len())
            .map(|_| ())
    }
    .unwrap();
    let st = fs.stat_impl(Path::new(&long)).unwrap();
    assert_eq!(st.size, 2, "dupv truncates the destination");
    assert_eq!(
        fs.read_raw_impl(&FileOperand::from_path(&long), 0, 8)
            .unwrap(),
        b"ab"
    );

    // O_CREAT mode is ignored when the file already exists.
    let mode_f = format!("{}/mode.txt", dir);
    let mfd = fs
        .open_raw_impl(
            Path::new(&mode_f),
            libc::O_CREAT | libc::O_RDWR,
            if posix_metadata { 0o600 } else { 0o666 },
        )
        .unwrap();
    fs.close_impl(&mfd).unwrap();
    let mfd = fs
        .open_raw_impl(Path::new(&mode_f), libc::O_CREAT | libc::O_RDWR, file_mode)
        .unwrap();
    fs.close_impl(&mfd).unwrap();
    if posix_metadata {
        assert_eq!(
            fs.stat_impl(Path::new(&mode_f)).unwrap().mode & 0o7777,
            0o600,
            "O_CREAT must not chmod an existing file"
        );
    }

    // O_CREAT | O_EXCL fails on an existing file; O_TRUNC empties it.
    assert_eq!(
        vfsi_core::internal::errors::to_errno(
            &(fs.open_raw_impl(
                Path::new(&mode_f),
                libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                file_mode
            )
            .unwrap_err())
        ) as u32,
        ERR_EXIST
    );
    let tfd = fs
        .open_raw_impl(Path::new(&mode_f), libc::O_RDWR | libc::O_TRUNC, 0)
        .unwrap();
    fs.close_impl(&tfd).unwrap();
    assert_eq!(
        fs.stat_impl(Path::new(&mode_f)).unwrap().size,
        0,
        "O_TRUNC empties the file"
    );

    // "Current position" offsets are invalid for path-based operations.
    assert_eq!(
        vfsi_core::internal::errors::to_errno(
            fs.vread_impl(&[ReadOp::new(
                FileOperand::from_path(&renamed),
                VfOffset::Cur,
                1
            )])
            .map_err(vfsi_core::IndexedError::unattributed)
            .and_then(|outcomes| {
                let count = outcomes.len();
                crate::internal::collect_vec_result(Ok(outcomes), count)
            })
            .unwrap_err()
            .cause()
        ) as u32,
        ERR_INVAL
    );

    // Mixed descriptor/path batches work and echo the original files.
    let rfd = fs
        .open_raw_impl(Path::new(&renamed), libc::O_RDONLY, 0)
        .unwrap();
    let mixed = fs
        .vread_impl(&[
            ReadOp::new(rfd.clone(), VfOffset::At(0), 2),
            ReadOp::at(FileOperand::from_path(&copy), 0, 2),
        ])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            crate::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert_eq!(mixed[0].data.len(), 2);
    assert_eq!(mixed[1].data.len(), 2);
    assert!(mixed[0].file.is_fd(), "result echoes the fd op");
    assert!(mixed[1].file.path().is_some(), "result echoes the path op");
    fs.close_impl(&rfd).unwrap();

    // A closed descriptor inside a batch fails at its own index with EBADF.
    let bad = fs
        .open_raw_impl(Path::new(&renamed), libc::O_RDONLY, 0)
        .unwrap();
    fs.close_impl(&bad).unwrap();
    let e = fs
        .vread_impl(&[
            ReadOp::at(FileOperand::from_path(&copy), 0, 1),
            ReadOp::new(bad, VfOffset::At(0), 1),
        ])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            crate::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap_err();
    assert_eq!(
        (
            e.index(),
            vfsi_core::internal::errors::to_errno(e.cause()) as u32
        ),
        (Some(1), ERR_EBADF)
    );

    // readlink/hardlink error paths.
    assert!(
        fs.readlink_raw_impl(Path::new(&renamed)).is_err(),
        "readlink of a regular file"
    );
    assert!(
        fs.vhardlink_impl(
            &[Path::new("/no/such/source")],
            &[Path::new(&format!("{}/h", dir))]
        )
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_core::internal::collect_vec_result(Ok(outcomes), count).map(|_| ())
        })
        .is_err(),
        "hardlink of a missing source"
    );

    // ensure_dir on an existing directory is a no-op.
    fs.ensure_dir_impl(Path::new(&sub), directory_mode)
        .expect("ensure_dir existing");

    // Non-recursive rm of a non-empty directory fails.
    let nonempty = format!("{}/nonempty", dir);
    fs.ensure_dir_impl(Path::new(&nonempty), directory_mode)
        .unwrap();
    fs.vwrite_impl(&borrow_writes(&[WriteOp::at(
        FileOperand::from_os_path(Path::new(&format!("{}/x", nonempty))),
        0,
        b"x".to_vec(),
    )
    .with_creation()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            crate::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert!(
        {
            let remove_roots: &[&std::path::Path] = &[Path::new(&nonempty)];
            vfsi_core::internal::collect_vec_result(
                fs.remove_paths_impl(remove_roots, false),
                remove_roots.len(),
            )
            .map(|_| ())
        }
        .is_err()
    );

    // write_adb: two blocks with ADBN at block offset 0.
    let adbf = format!("{}/adb.bin", dir);
    let mut a = Adb::blocknum_only(&adbf, 0, 1024, 2, 0, 100);
    a.adb_reloff_pattern = Some(8);
    a.adb_pattern_data = b"PAT".to_vec();
    fs.vwrite_adb_impl(std::slice::from_mut(&mut a))
        .expect("write_adb");
    assert_eq!(a.adb_block_count, 2);
    let adb = fs
        .read_raw_impl(&FileOperand::from_path(&adbf), 0, 2048)
        .unwrap();
    assert_eq!(&adb[0..8], &100u64.to_be_bytes(), "ADBN block 0");
    assert_eq!(&adb[1024..1032], &101u64.to_be_bytes(), "ADBN block 1");
    assert_eq!(&adb[8..11], b"PAT", "pattern block 0");
    assert_eq!(&adb[1032..1035], b"PAT", "pattern block 1");

    // cp_recursive copies the tree.
    let cpsrc = format!("{}/cpsrc", dir);
    let cpdst = format!("{}/cpdst", dir);
    fs.ensure_dir_impl(Path::new(&format!("{}/inner", cpsrc)), directory_mode)
        .unwrap();
    let srcfile = format!("{}/inner/data.txt", cpsrc);
    let mut w = WriteOp::from_path(&srcfile, VfOffset::At(0), b"xyz".to_vec());
    w = w.with_creation();
    fs.vwrite_impl(&borrow_writes(&[w]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            crate::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    if symlinks {
        fs.symlink_raw_impl(
            Path::new("data.txt"),
            Path::new(&format!("{}/inner/link", cpsrc)),
        )
        .unwrap();
    }
    fs.copy_tree_impl(Path::new(&cpsrc), Path::new(&cpdst), true, false)
        .expect("cp_recursive");
    assert!(
        fs.exists_impl(Path::new(&format!("{}/inner/data.txt", cpdst)))
            .unwrap()
    );
    if symlinks {
        assert_eq!(
            fs.lstat_impl(Path::new(&format!("{}/inner/link", cpdst)))
                .unwrap()
                .ftype,
            VfType::Symlink,
            "cp_recursive(symlinks=true) recreates the link"
        );
        let cpflat = format!("{}/cpflat", dir);
        fs.copy_tree_impl(Path::new(&cpsrc), Path::new(&cpflat), false, false)
            .expect("cp_recursive no symlinks");
        assert_eq!(
            fs.lstat_impl(Path::new(&format!("{}/inner/link", cpflat)))
                .unwrap()
                .ftype,
            VfType::Regular,
            "cp_recursive(symlinks=false) copies through the link"
        );
        assert_eq!(
            fs.read_raw_impl(
                &FileOperand::from_os_path(Path::new(&format!("{}/inner/link", cpflat))),
                0,
                3
            )
            .unwrap(),
            b"xyz"
        );
    }

    // "." and ".." path components resolve identically in both backends.
    let base_name = std::path::Path::new(&dir)
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        fs.stat_impl(Path::new(&format!("{}/./renamed.txt", dir)))
            .unwrap()
            .size,
        fs.stat_impl(Path::new(&renamed)).unwrap().size,
        "dot component"
    );
    assert_eq!(
        fs.stat_impl(Path::new(&format!("{}/../{}/renamed.txt", dir, base_name)))
            .unwrap()
            .size,
        fs.stat_impl(Path::new(&renamed)).unwrap().size,
        "dotdot component stays inside the tree"
    );

    // chdir onto a regular file is refused (NOTDIR) by both backends.
    assert_eq!(
        vfsi_core::internal::errors::to_errno(&(fs.chdir(Path::new(&renamed)).unwrap_err())) as u32,
        ERR_NOTDIR,
        "chdir to a file"
    );

    // O_APPEND writes always go to the end of the file.
    let app = format!("{}/append.txt", dir);
    let afd = fs
        .open_raw_impl(
            Path::new(&app),
            libc::O_CREAT | libc::O_RDWR | libc::O_APPEND,
            file_mode,
        )
        .expect("open append");
    fs.vwrite_impl(&borrow_writes(&[WriteOp::new(
        afd.clone(),
        VfOffset::At(0),
        b"ab".to_vec(),
    )]))
    .map_err(vfsi_core::IndexedError::unattributed)
    .and_then(|outcomes| {
        let count = outcomes.len();
        crate::internal::collect_vec_result(Ok(outcomes), count)
    })
    .unwrap();
    fs.vwrite_impl(&borrow_writes(&[WriteOp::new(
        afd.clone(),
        VfOffset::At(0),
        b"cd".to_vec(),
    )]))
    .map_err(vfsi_core::IndexedError::unattributed)
    .and_then(|outcomes| {
        let count = outcomes.len();
        crate::internal::collect_vec_result(Ok(outcomes), count)
    })
    .unwrap();
    let got = fs
        .read_raw_impl(&FileOperand::from_path(&app), 0, 8)
        .unwrap();
    assert_eq!(got, b"abcd", "O_APPEND appends regardless of offset");
    // Cursor-based append reports and advances to the real append position,
    // independently of the initial cursor value.
    let w0 = fs
        .vwrite_impl(&borrow_writes(&[WriteOp::new(
            afd.clone(),
            VfOffset::Cur,
            b"e".to_vec(),
        )]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            crate::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert_eq!(w0[0].offset, 4, "append write reports the real offset");
    assert_eq!(fs.seek_raw_impl(&afd, 0, SeekFrom::Cur).unwrap(), 5);
    fs.close_impl(&afd).unwrap();
    assert_eq!(
        fs.read_raw_impl(&FileOperand::from_path(&app), 0, 8)
            .unwrap(),
        b"abcde"
    );

    // dupv follows a symlink source and copies the target's data.
    if symlinks {
        let dup_link = format!("{}/dup_link", dir);
        let dup_copy = format!("{}/dup_copy", dir);
        let dup_target = format!("{}/dup_target", dir);
        fs.vwrite_impl(&borrow_writes(&[WriteOp::at(
            FileOperand::from_path(&dup_target),
            0,
            b"linkdata".to_vec(),
        )
        .with_creation()]))
            .map_err(vfsi_core::IndexedError::unattributed)
            .and_then(|outcomes| {
                let count = outcomes.len();
                crate::internal::collect_vec_result(Ok(outcomes), count)
            })
            .unwrap();
        let rel_name = std::path::Path::new(&dup_target)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        fs.symlink_raw_impl(Path::new(&rel_name), Path::new(&dup_link))
            .unwrap();
        {
            let copy_pairs = &[ExtentPair::new(&dup_link, 0, &dup_copy, 0, None)];
            vfsi_core::internal::collect_vec_result(
                fs.vcopy_data_impl(copy_pairs),
                copy_pairs.len(),
            )
            .map(|_| ())
        }
        .unwrap();
        let st = fs.stat_impl(Path::new(&dup_copy)).unwrap();
        assert_eq!(st.ftype, VfType::Regular, "dupv copies target data");
        assert_eq!(st.size, 8);
        assert_eq!(
            fs.read_raw_impl(&FileOperand::from_path(&dup_copy), 0, 8)
                .unwrap(),
            b"linkdata"
        );

        // lsetattrsv refuses symlinks instead of pretending to set them.
        let lsa = VfAttrs {
            file: FileOperand::from_path(&dup_link),
            masks: AttrMask::MODE,
            mode: 0o600,
            ..VfAttrs::default()
        };
        assert_eq!(
            vfsi_core::internal::errors::to_errno(
                {
                    let batch_updates = &[lsa];
                    vfsi_core::internal::collect_vec_result(
                        fs.vsetattrs_raw_nofollow_impl(batch_updates),
                        batch_updates.len(),
                    )
                    .map(|_| ())
                }
                .unwrap_err()
                .cause()
            ) as u32,
            libc::EOPNOTSUPP as u32,
            "lsetattrsv on a symlink"
        );
    }

    // Closing an already-closed descriptor reports EBADF on both backends.
    assert_eq!(
        vfsi_core::internal::errors::to_errno(&(fs.close_impl(&tf).unwrap_err())) as u32,
        ERR_EBADF,
        "close of a closed descriptor"
    );

    // open_path_impl with an Abs base and a relative-looking path is
    // root-relative in both backends.
    let abs_rel = format!("{}/absrel.txt", base.trim_start_matches('/'));
    let f2 = fs
        .open_path_impl(
            VfPathBase::Abs,
            Path::new(&abs_rel),
            libc::O_CREAT | libc::O_RDWR,
            file_mode,
        )
        .expect("open_by_path Abs relative");
    fs.vwrite_impl(&borrow_writes(&[WriteOp::new(
        f2.clone(),
        VfOffset::At(0),
        b"ar".to_vec(),
    )]))
    .map_err(vfsi_core::IndexedError::unattributed)
    .and_then(|outcomes| {
        let count = outcomes.len();
        crate::internal::collect_vec_result(Ok(outcomes), count)
    })
    .unwrap();
    fs.close_impl(&f2).unwrap();
    assert_eq!(
        fs.read_raw_impl(
            &FileOperand::from_os_path(Path::new(&format!("/{}", abs_rel))),
            0,
            2
        )
        .unwrap(),
        b"ar"
    );

    // Writing through `Current(None)` (the cwd itself) is not a file op.
    assert_eq!(
        vfsi_core::internal::errors::to_errno(
            fs.vwrite_impl(&borrow_writes(&[WriteOp::at(
                FileOperand::cwd(),
                0,
                b"x".to_vec()
            )
            .with_creation()]))
                .map_err(vfsi_core::IndexedError::unattributed)
                .and_then(|outcomes| {
                    let count = outcomes.len();
                    crate::internal::collect_vec_result(Ok(outcomes), count)
                })
                .unwrap_err()
                .cause()
        ) as u32,
        ERR_ISDIR,
        "write to Current(None)"
    );

    // walk returns pre-order with the sort callback applied to every
    // directory (subdirectories visited in the order the caller lists them).
    let wroot = format!("/{}/wroot", dir.trim_start_matches('/'));
    fs.ensure_dir_impl(Path::new(&wroot), directory_mode)
        .unwrap();
    for (sub, file) in [("b", "f1"), ("a", "f2"), ("a", "f3")] {
        let subp = format!("{}/{}", wroot, sub);
        fs.ensure_dir_impl(Path::new(&subp), directory_mode)
            .unwrap();
        fs.vwrite_impl(&borrow_writes(&[WriteOp::at(
            FileOperand::from_os_path(Path::new(&format!("{}/{}", subp, file))),
            0,
            b"x".to_vec(),
        )
        .with_creation()]))
            .map_err(vfsi_core::IndexedError::unattributed)
            .and_then(|outcomes| {
                let count = outcomes.len();
                crate::internal::collect_vec_result(Ok(outcomes), count)
            })
            .unwrap();
    }
    let mut sort = |_dir: &Path, attrs: &mut Vec<VfAttrs>| {
        attrs.sort_by(|a, b| {
            a.file
                .path()
                .unwrap()
                .file_name()
                .cmp(&b.file.path().unwrap().file_name())
        });
    };
    let tree = fs
        .walk_impl(Path::new(&wroot), AttrMask::stat(), &mut sort)
        .unwrap();
    let order: Vec<PathBuf> = tree.iter().map(|w| w.path.clone()).collect();
    assert_eq!(
        order,
        vec![
            PathBuf::from(&wroot),
            PathBuf::from(format!("{}/a", wroot)),
            PathBuf::from(format!("{}/b", wroot)),
        ],
        "walk pre-order follows the sorted subdirectory order"
    );
    for w in &tree {
        let names: Vec<_> = w
            .entries
            .iter()
            .map(|e| e.file.path().unwrap().file_name().unwrap().to_owned())
            .collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted, "entries are sorted in {}", w.path.display());
    }

    // chdir / getcwd.
    fs.chdir(Path::new(&sub)).expect("chdir");
    assert_eq!(fs.getcwd().file_name(), Some(Path::new("sub").as_os_str()));

    // Empty names must not resolve to the current directory.
    let empty = FileOperand::from_path("");
    let sibling = FileOperand::from_path(&format!("{dir}/renamed-cwd"));
    let renames = fs
        .vrename_impl(&[(empty.clone(), sibling.clone()), (sibling, empty.clone())])
        .unwrap();
    assert_eq!(renames.len(), 2);
    let removals = fs.vremove_impl(&[empty]).unwrap();
    assert_eq!(removals.len(), 1);
    for result in renames.into_iter().chain(removals) {
        let error = result.unwrap_err();
        assert_eq!(error.state(), vfsi_core::FailureState::NotAttempted);
        assert_eq!(error.cause().kind(), std::io::ErrorKind::InvalidInput);
    }
    assert!(fs.exists_impl(Path::new(&sub)).unwrap());

    // Generic recursive removal requires no-follow metadata. Backends without
    // LSTAT must reject it without changing the tree.
    if capabilities.contains(Capabilities::LSTAT) {
        {
            let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
            vfsi_core::internal::collect_vec_result(
                fs.remove_paths_impl(remove_roots, true),
                remove_roots.len(),
            )
            .map(|_| ())
        }
        .expect("rm recursive");
        assert!(!fs.exists_impl(Path::new(&dir)).unwrap());
    } else {
        assert_eq!(
            vfsi_core::internal::errors::to_errno(
                {
                    let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
                    vfsi_core::internal::collect_vec_result(
                        fs.remove_paths_impl(remove_roots, true),
                        remove_roots.len(),
                    )
                    .map(|_| ())
                }
                .unwrap_err()
                .cause()
            ) as u32,
            libc::EOPNOTSUPP as u32
        );
        assert!(fs.exists_impl(Path::new(&dir)).unwrap());
    }
}

/// Shared page-admission conformance for local, mount-routed and network clients.
/// `fixture_fs` prepares the namespace before traversal: for Auto over NFS,
/// use the kernel mount here rather than assuming kernel/direct cache coherence.
/// SMB's legacy snapshot listing cannot enforce no-follow descendant lookup;
/// `recursive_supported = false` asserts that limitation instead of bypassing it.
pub fn run_pruning_suite(
    fs: &impl Vfsi,
    fixture_fs: &impl Vfsi,
    base: &str,
    recursive_supported: bool,
) {
    use crate::api::{CreateDirOp, DepthLimit, ListDirControl};
    use std::collections::HashSet;
    fixture_fs.mkdir(base).unwrap();
    let roots = [format!("{base}/a"), format!("{base}/b")];
    for root in &roots {
        fixture_fs.mkdir(root).unwrap();
    }
    let children: Vec<_> = (0..270)
        .map(|i| PathBuf::from(format!("{}/d{i:03}", roots[0])))
        .collect();
    fixture_fs
        .vmkdir_ops_each(
            &children
                .iter()
                .map(|path| CreateDirOp::new(path, 0o777))
                .collect::<Vec<_>>(),
        )
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_core::internal::collect_vec_result(Ok(outcomes), count).map(|_| ())
        })
        .unwrap();
    fixture_fs
        .write(format!("{}/file", roots[1]), b"x")
        .unwrap();
    let options = ListDirOptions::new();
    let mut counts = [0; 2];
    let mut pages = 0;
    let done = fs
        .walk_pages(&roots, options, |index, page| {
            assert_eq!(page.path, Path::new(&roots[index]));
            counts[index] += page.entries.len();
            pages += 1;
            // Callbacks are unlocked; nested metadata must not deadlock.
            assert!(fs.attrs(&page.path)?.is_dir());
            Ok(ListDirControl::Continue)
        })
        .unwrap();
    assert_eq!(done, [TraversalCompletion::Complete; 2]);
    assert_eq!(counts, [270, 1]);
    assert!(pages >= 4, "fixture must cross directory page boundaries");
    for policy in [
        options.with_max_entries(270),
        options.with_max_path_bytes(children.iter().map(|p| p.as_os_str().len()).sum()),
    ] {
        let mut delivered_entries = 0;
        let mut delivered_bytes = 0;
        let error = fs
            .walk_pages(&roots, policy, |_, page| {
                delivered_entries += page.entries.len();
                delivered_bytes += page
                    .entries
                    .iter()
                    .map(|e| e.path().as_os_str().len())
                    .sum::<usize>();
                Ok(ListDirControl::Continue)
            })
            .unwrap_err();
        // Backends can interleave root pages differently. The error must
        // identify the root of the rejected entry, not an assumed fetch order.
        let owner = error.index().expect("budget error retains root index");
        assert!(owner < roots.len());
        assert!(
            vfsi_core::internal::errors::path(error.cause())
                .unwrap()
                .starts_with(&roots[owner])
        );
        assert_eq!(error.cause().kind(), std::io::ErrorKind::FileTooLarge);
        assert!(delivered_entries <= 270);
        if policy.max_entries().is_some() {
            assert_eq!(delivered_entries, 270);
        }
        if let Some(max) = policy.max_path_bytes() {
            assert!(delivered_bytes <= max);
        }
    }
    for fail in [false, true] {
        let mut calls = 0;
        let result = fs.walk_pages(
            &roots,
            options.with_recursive(recursive_supported),
            |_, _| {
                calls += 1;
                if fail {
                    Err(vfsi_core::internal::errors::from_errno(libc::ECANCELED))
                } else {
                    Ok(ListDirControl::Stop)
                }
            },
        );
        assert_eq!(
            calls,
            if fail { roots.len() } else { 1 },
            "callback errors isolate roots; explicit stop ends delivery without replay"
        );
        if fail {
            let error = result.unwrap_err();
            assert_eq!(error.index(), Some(0));
            assert_eq!(
                vfsi_core::internal::errors::to_errno(error.cause()),
                libc::ECANCELED
            );
        } else {
            assert_eq!(result.unwrap(), [TraversalCompletion::Stopped; 2]);
        }
    }
    if !recursive_supported {
        let error = fs
            .walk_pages(
                &roots,
                options.with_recursive(true),
                |_, _| -> IoResult<ListDirControl> {
                    panic!("unsupported recursive safety contract must fail before callbacks");
                },
            )
            .unwrap_err();
        assert_eq!(error.cause().kind(), std::io::ErrorKind::Unsupported);
        return;
    }
    // Pruning on *every* page precedes the depth check and all child I/O,
    // even on backends which cannot safely reopen a child directory.
    fs.walk_pages(
        &roots[..1],
        options
            .with_recursive(true)
            .with_max_depth(DepthLimit::new(0).unwrap()),
        |_, page| {
            assert_eq!(page.path, Path::new(&roots[0]));
            Ok(ListDirControl::Prune(
                page.entries
                    .iter()
                    .map(|e| e.path().to_path_buf())
                    .collect(),
            ))
        },
    )
    .unwrap();
    let mut admitted = HashSet::new();
    let mut pruned = HashSet::new();
    let mut visited = HashSet::new();
    let result = fs.walk_pages(&roots[..1], options.with_recursive(true), |_, page| {
        visited.insert(page.path.clone());
        let mut excluded = Vec::new();
        for entry in page.entries {
            if entry
                .file_name()
                .unwrap()
                .as_encoded_bytes()
                .last()
                .unwrap()
                % 2
                == 0
            {
                pruned.insert(entry.path().to_path_buf());
                excluded.push(entry.path().to_path_buf());
            } else {
                admitted.insert(entry.path().to_path_buf());
            }
        }
        Ok(ListDirControl::Prune(excluded))
    });
    assert_eq!(result.unwrap(), [TraversalCompletion::Complete]);
    assert!(!admitted.is_empty() && !pruned.is_empty());
    assert!(pruned.is_disjoint(&visited));
    admitted.insert(PathBuf::from(&roots[0]));
    assert_eq!(
        visited, admitted,
        "visit exactly the admitted directory set"
    );
}

/// Independent native READ outcomes, without a strict collection adapter.
pub fn read_vector_outcomes<F: VectorBackend>(fs: &mut F, directory: &Path) {
    fs.mkdir_raw_impl(directory, 0o777).unwrap();
    let a = directory.join("a");
    let b = directory.join("b");
    let missing = directory.join("missing");
    fs.vwrite_impl(&borrow_writes(&[
        WriteOp::from_os_path(&a, VfOffset::At(0), b"abcd".to_vec())
            .with_creation()
            .with_truncate(),
        WriteOp::from_os_path(&b, VfOffset::At(0), b"efgh".to_vec())
            .with_creation()
            .with_truncate(),
    ]))
    .map_err(vfsi_core::IndexedError::unattributed)
    .and_then(|outcomes| {
        let count = outcomes.len();
        crate::internal::collect_vec_result(Ok(outcomes), count)
    })
    .unwrap();
    let outcomes = fs
        .vread_impl(&[
            ReadOp::from_os_path(&a, VfOffset::At(0), 4),
            ReadOp::from_os_path(&missing, VfOffset::At(0), 4),
            ReadOp::from_os_path(&b, VfOffset::At(0), 4),
            ReadOp::from_os_path(&a, VfOffset::At(u64::MAX), 4),
        ])
        .unwrap();
    assert_eq!(outcomes.len(), 4);
    assert_eq!(outcomes[0].as_ref().unwrap().data, b"abcd");
    assert_eq!(outcomes[2].as_ref().unwrap().data, b"efgh");
    assert_eq!(
        outcomes[1].as_ref().unwrap_err().state(),
        FailureState::Failed
    );
    assert_eq!(
        outcomes[1].as_ref().unwrap_err().cause().kind(),
        std::io::ErrorKind::NotFound
    );
    let _: &std::io::Error = outcomes[1].as_ref().unwrap_err().cause();
    assert_eq!(
        outcomes[3].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    let mixed = fs
        .vread_impl(&[
            ReadOp::from_os_path(&a, VfOffset::At(0), 4),
            ReadOp::at(FileOperand::from_fd(i32::MAX), 0, 4),
            ReadOp::from_os_path(&b, VfOffset::At(0), 4),
        ])
        .unwrap();
    assert_eq!(mixed.len(), 3);
    assert_eq!(mixed[0].as_ref().unwrap().data, b"abcd");
    assert_eq!(mixed[2].as_ref().unwrap().data, b"efgh");
    assert_eq!(
        mixed[1].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    assert!(fs.vread_impl(&[]).unwrap().is_empty());
    let reads = [
        ReadOp::from_os_path(&a, VfOffset::At(0), 4),
        ReadOp::from_os_path(&missing, VfOffset::At(0), 4),
        ReadOp::from_os_path(&b, VfOffset::At(0), 4),
        ReadOp::at(FileOperand::from_fd(i32::MAX), 0, 4),
    ];
    let (mut first, mut absent, mut last, mut invalid) = ([99; 4], [99; 4], [99; 4], [99; 4]);
    let outcomes = fs
        .vread_into_impl(
            &reads,
            &mut [&mut first, &mut absent, &mut last, &mut invalid],
        )
        .unwrap();
    assert_eq!(outcomes.len(), 4);
    assert_eq!(outcomes[0].as_ref().unwrap().bytes_read, 4);
    assert_eq!(outcomes[2].as_ref().unwrap().bytes_read, 4);
    assert_eq!(
        outcomes[1].as_ref().unwrap_err().state(),
        FailureState::Failed
    );
    assert_eq!(
        outcomes[3].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    assert_eq!(&first, b"abcd");
    assert_eq!(&last, b"efgh");
    assert_eq!(absent, [99; 4]);
    assert_eq!(invalid, [99; 4]);
    assert!(fs.vread_into_impl(&[], &mut []).unwrap().is_empty());
    let whole = fs
        .vread_all_with_options_impl(
            &[
                FileOperand::from_os_path(&a),
                FileOperand::from_os_path(&missing),
                FileOperand::from_os_path(&b),
                FileOperand::from_fd(i32::MAX),
            ],
            ReadAllOptions::new().with_max_total_bytes(8),
        )
        .unwrap();
    assert_eq!(whole.len(), 4);
    assert_eq!(whole[0].as_ref().unwrap(), b"abcd");
    assert_eq!(whole[2].as_ref().unwrap(), b"efgh");
    assert_eq!(whole[1].as_ref().unwrap_err().state(), FailureState::Failed);
    assert_eq!(
        whole[3].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    assert!(fs.vread_all_impl(&[]).unwrap().is_empty());

    {
        let remove_files = &[FileOperand::from_os_path(&a), FileOperand::from_os_path(&b)];
        vfsi_core::internal::collect_vec_result(fs.vremove_impl(remove_files), remove_files.len())
            .map(|_| ())
    }
    .unwrap();
    {
        let remove_files = &[FileOperand::from_os_path(directory)];
        vfsi_core::internal::collect_vec_result(fs.vremove_impl(remove_files), remove_files.len())
            .map(|_| ())
    }
    .unwrap();
}

/// Independent public read outcomes across mixed forms and invalid handles.
pub fn public_read_outcomes<F: vfsi_core::Vfsi>(fs: &F, other: &F, directory: &str) {
    use vfsi_core::FailureState;
    use vfsi_core::api::{FileHandle, ReadOp, ReadOptions, VfsiExt};
    let one = format!("{directory}/one");
    let two = format!("{directory}/two");
    let missing = format!("{directory}/missing");
    fs.vwrite(&[(&one, b"abcd".as_slice()), (&two, b"efgh")])
        .unwrap();
    let live = fs.open(&one).unwrap();
    let mut closed = fs.open(&two).unwrap();
    closed.try_close().unwrap();
    let foreign = other.open(&two).unwrap();
    let mut rejected = [99; 2];
    let mut valid = [99; 2];
    let outcomes = fs
        .vread_ops_each(
            [
                ReadOp::whole(&one),
                ReadOp::into(&closed, 0, &mut rejected),
                ReadOp::range(&live, 1, 2),
                ReadOp::whole(&missing),
                ReadOp::into(&live, 0, &mut valid),
                ReadOp::range(&foreign, 0, 2),
                ReadOp::whole(&two),
            ],
            ReadOptions::new(),
        )
        .unwrap();
    assert_eq!(outcomes.len(), 7);
    for (index, data) in [(0, b"abcd".as_slice()), (2, b"bc"), (6, b"efgh")] {
        assert_eq!(outcomes[index].as_ref().unwrap().data().unwrap(), data);
    }
    let buffered = outcomes[4].as_ref().unwrap();
    assert!(buffered.is_buffered());
    assert_eq!((buffered.offset(), buffered.bytes_read()), (0, 2));
    assert_eq!(valid, *b"ab");
    assert_eq!(rejected, [99; 2]);
    for index in [1, 5] {
        let error = outcomes[index].as_ref().unwrap_err();
        assert_eq!(error.state(), FailureState::NotAttempted);
        let _: &std::io::Error = error.cause();
        assert!(error.progress().is_none());
    }
    let missing_error = outcomes[3].as_ref().unwrap_err();
    assert_eq!(missing_error.state(), FailureState::Failed);
    assert_eq!(missing_error.cause().kind(), std::io::ErrorKind::NotFound);
    assert_eq!(
        vfsi_core::internal::errors::path(missing_error.cause()),
        Some(Path::new(&missing))
    );
    let _: &std::io::Error = missing_error.cause();
    let mut rejected = [99; 2];
    let error = fs
        .vread_ops(
            [
                ReadOp::whole(&missing),
                ReadOp::into(&foreign, 0, &mut rejected),
            ],
            ReadOptions::new(),
        )
        .unwrap_err();
    assert_eq!(
        error.index(),
        Some(0),
        "select by input order after every phase finishes"
    );
    assert_eq!(error.cause().kind(), std::io::ErrorKind::NotFound);
    assert_eq!(rejected, [99; 2]);
    let mut untouched = [99; 2];
    let error = fs
        .vread_ops_each(
            [
                ReadOp::whole(&one),
                ReadOp::into(&live, 0, &mut untouched),
                ReadOp::range(&live, 0, 3),
            ],
            ReadOptions::new().with_max_total_bytes(std::num::NonZeroUsize::new(4).unwrap()),
        )
        .unwrap_err();
    assert_eq!(vfsi_core::internal::errors::to_errno(&(error)), libc::EFBIG);
    let _: &std::io::Error = &error;
    assert_eq!(untouched, [99; 2]);
    assert!(
        fs.vread_ops_each([], ReadOptions::new())
            .unwrap()
            .is_empty()
    );
    live.close().unwrap();
    foreign.close().unwrap();
}

/// Independent public synchronization outcomes and untouched invalid handles.
pub fn public_sync_outcomes<F: vfsi_core::Vfsi>(fs: &F, other: &F, directory: &str) {
    public_owned_open_outcomes(fs, directory);
    use vfsi_core::{
        FailureState,
        api::{FileHandle, SyncMode, VfsiExt},
    };
    let paths = [
        format!("{directory}/sync-one"),
        format!("{directory}/sync-two"),
    ];
    fs.vwrite(&[(&paths[0], b"one".as_slice()), (&paths[1], b"two")])
        .unwrap();
    let files = fs
        .vopen_with(
            &paths,
            vfsi_core::api::OpenOptions::new()
                .with_read(true)
                .with_write(true),
        )
        .unwrap();
    let mut closed = fs.open(&paths[0]).unwrap();
    closed.try_close().unwrap();
    let foreign = other
        .open_with(
            &paths[1],
            vfsi_core::api::OpenOptions::new()
                .with_read(true)
                .with_write(true),
        )
        .unwrap();
    for mode in [SyncMode::Data, SyncMode::All] {
        let outcomes = fs
            .vfsync_each(&[&files[0], &closed, &files[1], &foreign], mode)
            .unwrap();
        assert_eq!(outcomes.len(), 4);
        assert!(outcomes[0].is_ok() && outcomes[2].is_ok());
        for index in [1, 3] {
            let error = outcomes[index].as_ref().unwrap_err();
            assert_eq!(error.state(), FailureState::NotAttempted);
            let _: &std::io::Error = error.cause();
            assert!(error.progress().is_none());
        }
        let error = fs.vfsync(&[&foreign, &files[0]], mode).unwrap_err();
        assert_eq!(error.index(), Some(0));
        assert!(fs.vfsync_each(&[], mode).unwrap().is_empty());
    }
    fs.vclose(files).unwrap();
    foreign.close().unwrap();
}

/// Confirmed CLOSEs disarm independently; invalid owners remain untouched.
pub fn public_close_outcomes<F: vfsi_core::Vfsi>(fs: &F, other: &F, directory: &str) {
    use vfsi_core::{
        FailureState,
        api::{FileHandle, VfsiExt},
    };
    let path = format!("{directory}/close");
    fs.write(&path, b"close").unwrap();
    let mut closed = fs.open(&path).unwrap();
    closed.try_close().unwrap();
    let mut files = [
        fs.open(&path).unwrap(),
        other.open(&path).unwrap(),
        closed,
        fs.open(&path).unwrap(),
    ];
    let outcomes = fs.vclose_each(&mut files).unwrap();
    assert_eq!(outcomes.len(), 4);
    assert!(outcomes[0].is_ok() && outcomes[2].is_ok() && outcomes[3].is_ok());
    let error = outcomes[1].as_ref().unwrap_err();
    assert_eq!(error.state(), FailureState::NotAttempted);
    let _: &std::io::Error = error.cause();
    assert!(error.progress().is_none());
    assert_eq!(
        files
            .iter()
            .map(|file| file.is_closed())
            .collect::<Vec<_>>(),
        [true, false, true, true]
    );
    let error = fs.vclose(&mut files).unwrap_err();
    assert_eq!(error.index(), Some(1));
    files[1].try_close().unwrap();
    // Closed foreign handles still fail ownership validation.
    let outcomes = fs.vclose_each(&mut files).unwrap();
    assert!(outcomes[0].is_ok() && outcomes[2].is_ok() && outcomes[3].is_ok());
    assert_eq!(
        outcomes[1].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    assert!(
        other
            .vclose_each(std::slice::from_mut(&mut files[1]))
            .unwrap()[0]
            .is_ok()
    );
    assert!(fs.vclose_each(&mut []).unwrap().is_empty());
}

fn public_owned_open_outcomes<F: vfsi_core::Vfsi>(fs: &F, directory: &str) {
    use vfsi_core::{
        FailureState,
        api::{FileHandle, OpenFlags, OpenOp, ReadOp, ReadOptions, VfsiExt},
    };
    let paths = [
        format!("{directory}/open-first"),
        format!("{directory}/absent/entry"),
        format!("{directory}/open-last"),
    ];
    fs.vwrite(&[(&paths[0], b"first".as_slice()), (&paths[2], b"last")])
        .unwrap();
    let requests: Vec<_> = paths
        .iter()
        .map(|path| OpenOp::new(path, OpenFlags::READ))
        .collect();
    let outcomes = fs.vopen_ops_each(&requests).unwrap();
    assert_eq!(outcomes.len(), 3);
    assert!(outcomes[0].is_ok() && outcomes[2].is_ok());
    let error = outcomes[1].as_ref().err().expect("missing input fails");
    assert_eq!(error.state(), FailureState::Failed);
    let _: &std::io::Error = error.cause();
    assert_eq!(
        vfsi_core::internal::errors::path(error.cause()),
        Some(std::path::Path::new(&paths[1]))
    );
    let files: Vec<_> = outcomes.into_iter().filter_map(Result::ok).collect();
    assert_eq!(files[0].path(), std::path::Path::new(&paths[0]));
    assert_eq!(files[1].path(), std::path::Path::new(&paths[2]));
    let reads = fs
        .vread_ops(
            files.iter().map(|file| ReadOp::range(file, 0, 5)),
            ReadOptions::new(),
        )
        .unwrap();
    assert_eq!(reads[0].data().unwrap(), b"first");
    assert_eq!(reads[1].data().unwrap(), b"last");
    fs.vclose(files).unwrap();
    let error = fs
        .vopen_ops(&requests)
        .err()
        .expect("strict open must fail");
    assert_eq!(error.index(), Some(1));
    assert!(fs.vopen_ops_each(&[]).unwrap().is_empty());
}

/// Direct native WRITE outcomes: path errors, rejected descriptors, actual
/// read-only-handle rejection, and healthy siblings in later executor waves.
/// Backends tracking access rights may reject before dispatch; others learn the
/// failure from the executor/server. Assert the backend's precise expected state.
pub fn write_vector_outcomes<F: VectorBackend>(
    fs: &mut F,
    directory: &Path,
    read_only_state: FailureState,
) {
    fs.mkdir_raw_impl(directory, 0o777).unwrap();
    let a = directory.join("first");
    let b = directory.join("last");
    let missing = directory.join("missing/child");
    let overflow = directory.join("overflow");
    let readonly = directory.join("readonly");
    let results = fs
        .vwrite_impl(&borrow_writes(&[
            WriteOp::from_os_path(&a, VfOffset::At(0), b"first".to_vec()).with_creation(),
            WriteOp::from_os_path(&missing, VfOffset::At(0), b"bad".to_vec()).with_creation(),
            WriteOp::from_os_path(&b, VfOffset::At(0), b"last".to_vec()).with_creation(),
            WriteOp::from_os_path(&overflow, VfOffset::At(u64::MAX), b"bad".to_vec())
                .with_creation()
                .with_truncate(),
        ]))
        .unwrap();
    assert_eq!(results.len(), 4);
    for (index, path, count) in [(0, &a, 5), (2, &b, 4)] {
        let result = results[index].as_ref().unwrap();
        assert_eq!(result.file, FileOperand::from_os_path(path));
        assert_eq!(result.offset, 0);
        assert_eq!(result.bytes_written, count);
    }
    let absent = results[1].as_ref().unwrap_err();
    assert_eq!(absent.cause().kind(), std::io::ErrorKind::NotFound);
    let _: &std::io::Error = absent.cause();
    assert_eq!(
        results[3].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    assert!(
        !fs.exists_impl(&overflow).unwrap(),
        "rejected CREATE must not run"
    );
    let first = fs.open_raw_impl(&a, libc::O_RDWR, 0).unwrap();
    let last = fs.open_raw_impl(&b, libc::O_RDWR, 0).unwrap();
    let read_only = fs
        .open_raw_impl(&readonly, libc::O_CREAT | libc::O_RDONLY, 0o666)
        .unwrap();
    let invalid = FileOperand::from_fd(i32::MAX);
    let rejected = fs
        .vwrite_impl(&[
            WriteOp::new(&first, VfOffset::At(1), b"A".as_slice()),
            WriteOp::new(&invalid, VfOffset::At(0), b"bad".as_slice()),
            WriteOp::new(&last, VfOffset::At(1), b"Z".as_slice()),
        ])
        .unwrap();
    assert_eq!(rejected.len(), 3);
    assert_eq!(rejected[0].as_ref().unwrap().bytes_written, 1);
    assert_eq!(rejected[2].as_ref().unwrap().bytes_written, 1);
    let error = rejected[1].as_ref().unwrap_err();
    assert_eq!(error.state(), FailureState::NotAttempted);
    let _: &std::io::Error = error.cause();
    assert!(error.progress().is_none());

    let completed = fs
        .vwrite_impl(&[
            WriteOp::new(&first, VfOffset::At(0), b"1".as_slice()),
            WriteOp::new(&read_only, VfOffset::At(0), b"bad".as_slice()),
            WriteOp::new(&last, VfOffset::At(0), b"3".as_slice()),
        ])
        .unwrap();
    assert_eq!(completed.len(), 3);
    assert_eq!(completed[0].as_ref().unwrap().bytes_written, 1);
    assert_eq!(completed[2].as_ref().unwrap().bytes_written, 1);
    let error = completed[1].as_ref().unwrap_err();
    assert_eq!(error.state(), read_only_state);
    let _: &std::io::Error = error.cause();
    assert!(error.progress().is_none());
    assert_eq!(fs.read_raw_impl(&first, 0, 8).unwrap(), b"1Arst");
    assert_eq!(fs.read_raw_impl(&last, 0, 8).unwrap(), b"3Zst");
    assert!(fs.vwrite_impl(&[]).unwrap().is_empty());
    assert!(
        fs.vclose_impl(&[first, last, read_only])
            .unwrap()
            .iter()
            .all(Result::is_ok)
    );
    {
        let remove_files = &[
            FileOperand::from_os_path(&a),
            FileOperand::from_os_path(&b),
            FileOperand::from_os_path(&readonly),
        ];
        vfsi_core::internal::collect_vec_result(fs.vremove_impl(remove_files), remove_files.len())
            .map(|_| ())
    }
    .unwrap();
    {
        let remove_files = &[FileOperand::from_os_path(directory)];
        vfsi_core::internal::collect_vec_result(fs.vremove_impl(remove_files), remove_files.len())
            .map(|_| ())
    }
    .unwrap();
}

/// Portable WRITE results across local rejection, actual write failures, strict
/// convenience collection and both partial/complete execution policies.
pub fn public_write_outcomes<F: vfsi_core::Vfsi>(
    fs: &F,
    other: &F,
    directory: &str,
    read_only_state: FailureState,
) {
    use vfsi_core::api::{FileHandle, OpenFlags, OpenOp, VfsiExt, WriteOp, WriteOptions};
    let one = format!("{directory}/one");
    let two = format!("{directory}/two");
    let protected = format!("{directory}/readonly");
    fs.vwrite(&[
        (&one, b"abcd".as_slice()),
        (&two, b"efgh"),
        (&protected, b"safe"),
    ])
    .unwrap();
    let files = fs
        .vopen_ops(&[
            OpenOp::new(&one, OpenFlags::READ | OpenFlags::WRITE),
            OpenOp::new(&two, OpenFlags::READ | OpenFlags::WRITE),
        ])
        .unwrap();
    let readonly = fs.open(&protected).unwrap();
    let mut closed = fs.open(&one).unwrap();
    closed.try_close().unwrap();
    let foreign = other.open(&two).unwrap();
    for complete in [false, true] {
        let results = fs
            .vwrite_ops_each(
                [
                    WriteOp::at(&files[0], 1, b"AB"),
                    WriteOp::at(&closed, 0, b"closed"),
                    WriteOp::at(&files[1], 2, b"CD"),
                    WriteOp::at(&foreign, 0, b"foreign"),
                    WriteOp::at(&readonly, 0, b"bad"),
                    WriteOp::at(&files[1], u64::MAX, b"overflow"),
                    WriteOp::at(&files[1], 4, b"EF"),
                ],
                WriteOptions::new().with_write_all(complete),
            )
            .unwrap();
        assert_eq!(results.len(), 7);
        for index in [0, 2, 6] {
            assert_eq!(results[index].as_ref().unwrap().bytes_written, 2);
        }
        for index in [1, 3, 5] {
            let error = results[index].as_ref().unwrap_err();
            assert_eq!(error.state(), FailureState::NotAttempted);
            let _: &std::io::Error = error.cause();
            assert!(error.progress().is_none());
        }
        let error = results[4].as_ref().unwrap_err();
        assert_eq!(
            vfsi_core::internal::errors::path(error.cause()),
            Some(Path::new(&protected))
        );
        assert_eq!(
            vfsi_core::internal::errors::operation(error.cause()),
            Some("vwrite_native")
        );
        assert_eq!(error.state(), read_only_state);
        let _: &std::io::Error = error.cause();
        assert!(error.progress().is_none());
        assert!(
            fs.vwrite_ops_each([], WriteOptions::new().with_write_all(complete))
                .unwrap()
                .is_empty()
        );
    }
    assert_eq!(
        fs.vread(&[&one, &two, &protected]).unwrap(),
        [b"aABd".to_vec(), b"efCDEF".to_vec(), b"safe".to_vec()]
    );
    let error = fs
        .vwrite_ops(
            [
                WriteOp::at(&files[0], 10, b"x"),
                WriteOp::at(&readonly, 0, b"!"),
                WriteOp::at(&files[1], 10, b"z"),
            ],
            WriteOptions::new().with_write_all(true),
        )
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
    let data = fs.vread(&[&one, &two]).unwrap();
    assert_eq!(
        data[0][10], b'x',
        "strict collection does not undo healthy inputs"
    );
    assert_eq!(
        data[1][10], b'z',
        "strict collection does not suppress a later healthy input"
    );
    assert_eq!(fs.read(&protected).unwrap(), b"safe");
    fs.vclose(files).unwrap();
    readonly.close().unwrap();
    foreign.close().unwrap();
}

fn check_entry_removal_results(fs: &mut impl VectorBackend, directory: &str, mode: u32) {
    assert!(fs.vremove_impl(&[]).unwrap().is_empty());
    let first = PathBuf::from(format!("{directory}/remove-first"));
    let last = PathBuf::from(format!("{directory}/remove-last"));
    let missing = PathBuf::from(format!("{directory}/remove-missing"));
    let empty = PathBuf::from(format!("{directory}/remove-empty-dir"));
    for path in [&first, &last] {
        let results = fs.vwrite_impl(&borrow_writes(&[WriteOp::from_os_path(
            path,
            VfOffset::At(0),
            b"safe".to_vec(),
        )
        .with_creation()]));
        crate::internal::collect_vec_result(results, 1).unwrap();
    }
    fs.ensure_dir_impl(&empty, mode).unwrap();
    let files = [
        FileOperand::from_os_path(&first),
        FileOperand::from_os_path(&missing),
        FileOperand::from_os_path(&last),
        FileOperand::from_fd(-1),
        FileOperand::from_os_path(&empty),
    ];
    let results = fs.vremove_impl(&files).unwrap();
    assert_eq!(results.len(), files.len());
    for index in [0, 2, 4] {
        assert!(results[index].is_ok(), "{index}: {:?}", results[index]);
    }
    let error = results[1].as_ref().unwrap_err();
    assert_eq!(error.state(), FailureState::Failed);
    assert_eq!(error.cause().kind(), std::io::ErrorKind::NotFound);
    let _: &std::io::Error = error.cause();
    assert!(error.progress().is_none());
    assert_eq!(
        results[3].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    for path in [&first, &last, &empty] {
        assert!(!fs.exists_impl(path).unwrap());
    }
    let error = crate::internal::collect_vec_result(Ok(results), files.len()).unwrap_err();
    assert_eq!(error.index(), Some(1));
}

/// Raw positional reads and copies must not erase directory-only syntax.
pub fn raw_file_path_intent(fs: &mut impl VectorBackend, root: &Path) {
    let source = root.join("raw-source");
    let victim = root.join("raw-victim");
    let valid = root.join("raw-copy");
    for (path, bytes) in [(&source, b"data"), (&victim, b"keep")] {
        let fd = fs
            .open_raw_impl(path, libc::O_CREAT | libc::O_EXCL | libc::O_RDWR, 0o600)
            .unwrap();
        fs.write_raw_impl(&fd, 0, bytes).unwrap();
        fs.close_impl(&fd).unwrap();
    }
    let invalid = root.join("bad\0/../raw-victim");
    assert!(
        fs.open_raw_impl(&invalid, libc::O_WRONLY | libc::O_TRUNC, 0)
            .is_err()
    );
    assert_eq!(
        fs.read_raw_impl(&FileOperand::from_os_path(&victim), 0, 4)
            .unwrap(),
        b"keep"
    );
    let mut attrs = [victim.join("."), root.join(""), source.clone()].map(|path| VfAttrs {
        file: FileOperand::from_os_path(&path),
        masks: AttrMask::SIZE,
        ..Default::default()
    });
    for follow in [false, true] {
        let results = if follow {
            fs.vgetattrs_impl(&mut attrs)
        } else {
            fs.vgetattrs_nofollow_impl(&mut attrs)
        }
        .unwrap();
        assert_eq!(
            vfsi_core::internal::errors::to_errno(results[0].as_ref().unwrap_err().cause()),
            libc::ENOTDIR
        );
        assert!(results[1].is_ok() && results[2].is_ok(), "{results:?}");
    }
    let absent = root.join("not-created");
    let directory = root.join("created");
    let dirs = [absent.join("."), directory.join("")].map(|path| VfAttrs {
        file: FileOperand::from_os_path(&path),
        ..Default::default()
    });
    let results = fs.vmkdir_impl(&dirs).unwrap();
    assert_eq!(
        results[0].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    assert!(results[1].is_ok());
    assert!(!fs.exists_impl(&absent).unwrap());
    assert!(fs.stat_impl(&directory).unwrap().ftype == VfType::Directory);

    for (name, target) in [
        ("existing-link", victim.join("")),
        ("absent-link", absent.join(".")),
    ] {
        let link = root.join(name);
        fs.symlink_raw_impl(&target, &link).unwrap();
        let outer = root.join(format!("{name}-outer"));
        fs.symlink_raw_impl(&link, &outer).unwrap();
        assert!(fs.stat_impl(&outer).is_err());
        assert!(
            fs.open_raw_impl(
                &outer,
                libc::O_WRONLY | libc::O_TRUNC | libc::O_CREAT,
                0o600
            )
            .is_err()
        );
    }
    assert!(!fs.exists_impl(&absent).unwrap());

    let reads = [
        ReadOp::from_os_path(&victim.join("."), VfOffset::At(0), 4),
        ReadOp::from_os_path(&victim.join(""), VfOffset::At(0), 4),
        ReadOp::from_os_path(&root.join("missing/."), VfOffset::End, 4),
        ReadOp::from_os_path(&source, VfOffset::At(0), 4),
    ];
    let results = fs.vread_impl(&reads).unwrap();
    for slot in &results[..3] {
        assert_eq!(
            slot.as_ref().unwrap_err().state(),
            FailureState::NotAttempted
        );
    }
    assert_eq!(results[3].as_ref().unwrap().data, b"data");
    let mut buffers = [[0u8; 4]; 4];
    let results = fs
        .vread_into_impl(
            &reads,
            &mut buffers.each_mut().map(|buf| buf.as_mut_slice()),
        )
        .unwrap();
    for slot in &results[..3] {
        assert_eq!(
            slot.as_ref().unwrap_err().state(),
            FailureState::NotAttempted
        );
    }
    assert!(results[3].is_ok());
    assert_eq!(buffers, [[0; 4], [0; 4], [0; 4], *b"data"]);

    let pairs = [
        ExtentPair::from_os_paths(&source, 0, &victim.join("."), 0, None),
        ExtentPair::from_os_paths(&source.join(""), 0, &victim, 0, None),
        ExtentPair::from_os_paths(&source, 0, &valid, 0, None),
    ];
    let outcomes = fs.vcopy_data_impl(&pairs).unwrap();
    assert!(
        outcomes[0].is_err() && outcomes[1].is_err() && outcomes[2].is_ok(),
        "{outcomes:?}"
    );
    let outcomes = fs.vcopy_impl(&pairs[..2], Default::default()).unwrap();
    assert!(outcomes.iter().all(Result::is_err));
    let pattern = Adb::blocknum_only(victim.join(".").to_str().unwrap(), 0, 8, 1, 0, 17);
    assert!(fs.vwrite_adb_impl(&[pattern]).is_err());
    assert_eq!(
        fs.read_raw_impl(&FileOperand::from_os_path(&victim), 0, 8)
            .unwrap(),
        b"keep"
    );
    assert_eq!(
        fs.read_raw_impl(&FileOperand::from_os_path(&valid), 0, 8)
            .unwrap(),
        b"data"
    );
}

/// Check tree publication on a fresh client supporting atomic no-replace rename.
pub fn public_tree_sources(fs: &impl Vfsi) {
    use std::io::{Cursor, ErrorKind, Read};
    fs.vwrite(&[
        ("template", b"source"),
        ("staged", b"moving"),
        ("kept", b"retain"),
    ])
    .unwrap();
    let payload = vec![0x5a; 150_003];
    let mut input = Cursor::new(&payload);
    input.set_position(3);
    let entries = vec![
        TreeEntry::rename("files/moved", "staged"),
        TreeEntry::copy("files/backup", "staged"),
        TreeEntry::reader("files/stream", &mut input),
        TreeEntry::dir("empty"),
        TreeEntry::copy("files/copied", "template"),
        TreeEntry::file("note", b"hello"),
    ];
    fs.build_tree("out", entries).unwrap();
    assert_eq!(input.position(), payload.len() as u64);
    assert_eq!(fs.read("out/files/stream").unwrap(), payload[3..]);
    for path in ["out/files/moved", "out/files/backup"] {
        assert_eq!(fs.read(path).unwrap(), b"moving");
    }
    assert_eq!(
        fs.attrs_nofollow("staged").unwrap_err().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(fs.read("template").unwrap(), b"source");
    assert_eq!(fs.read("out/files/copied").unwrap(), b"source");

    let mut untouched = Cursor::new(b"bad");
    let outcomes = fs
        .build_tree_each(
            "out",
            [
                TreeEntry::copy("files/moved", "template"),
                TreeEntry::rename("files/copied", "kept"),
                TreeEntry::reader("note", &mut untouched),
                TreeEntry::copy("missing", "absent"),
                TreeEntry::reader("valid", std::io::empty()),
                TreeEntry::copy("files/another", "template"),
            ],
        )
        .unwrap();
    assert_eq!(outcomes.len(), 6);
    for result in &outcomes[..3] {
        assert_eq!(
            result.as_ref().unwrap_err().cause().kind(),
            ErrorKind::AlreadyExists
        );
    }
    assert_eq!(
        outcomes[3].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    assert!(outcomes[4].is_ok());
    assert!(outcomes[5].is_ok());
    assert_eq!(fs.read("out/files/another").unwrap(), b"source");
    assert_eq!(untouched.position(), 0);
    assert_eq!(fs.read("kept").unwrap(), b"retain");
    assert_eq!(fs.read("out/files/moved").unwrap(), b"moving");
    assert_eq!(fs.read("out/files/copied").unwrap(), b"source");
    assert_eq!(fs.read("out/note").unwrap(), b"hello");
    assert_eq!(
        fs.list("out/files").unwrap().len(),
        5,
        "temporary files leaked"
    );

    fs.tree_builder("more")
        .with_options(TreeOptions::new().with_max_bytes(16))
        .add_directory("empty")
        .add_file("a", b"x")
        .add_stream("b", std::io::repeat(b'y').take(3))
        .add_copy("c", "template")
        .add_rename("d", "kept")
        .build()
        .unwrap();
    assert_eq!(fs.read("more/b").unwrap(), b"yyy");
    assert_eq!(fs.read("more/c").unwrap(), b"source");
    assert_eq!(fs.read("more/d").unwrap(), b"retain");

    let opts = TreeOptions::new().with_mode(TreeCreateMode::Replace);
    assert!(
        fs.build_tree_with("out", [TreeEntry::rename("fresh", "out/note")], opts)
            .is_err()
    );
    assert!(
        fs.build_tree_with(
            "out",
            [TreeEntry::copy("fresh", "template")],
            opts.with_max_bytes(5)
        )
        .is_err()
    );
    assert_eq!(fs.read("out/note").unwrap(), b"hello");
}

/// Exercise atomic visibility, cleanup, and retries in a fresh backend namespace.
pub fn public_atomic_trees(fs: &impl Vfsi) {
    use TreeCreateMode::*;
    use std::io::{self, Read};
    let opts = |mode| TreeOptions::new().with_mode(mode);
    let absent = |p: &str| {
        assert_eq!(
            fs.attrs_nofollow(p).unwrap_err().kind(),
            io::ErrorKind::NotFound,
            "{p}"
        )
    };
    struct Broken;
    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("broken source"))
        }
    }
    let broken = || TreeEntry::reader("data", (&b"prefix"[..]).chain(Broken));
    fs.write("source", b"keep").unwrap();
    let writer = fs
        .tree_builder("release")
        .with_mode(Atomic)
        .add_copy("nested/copy", "source")
        .add_stream("a", &b"abc"[..]);
    absent("release");
    writer.build().unwrap();
    assert_eq!(fs.read("release/nested/copy").unwrap(), b"keep");
    assert_eq!(fs.read("release/a").unwrap(), b"abc");
    assert!(
        fs.tree_builder("release")
            .with_mode(Atomic)
            .build()
            .is_err()
    );
    fs.mkdir("empty").unwrap();
    assert!(fs.build_tree_with("empty", [], opts(Atomic)).is_err());
    fs.build_tree_with("new-empty", [], opts(Atomic)).unwrap();
    assert!(fs.list("new-empty").unwrap().is_empty());

    let before = fs.list("/").unwrap().len();
    let error = fs
        .build_tree_with("failed", [TreeEntry::dir("ok"), broken()], opts(Atomic))
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(error.into_cause().to_string(), "broken source");
    let results = fs
        .build_tree_each_with(
            "failed",
            [TreeEntry::file("ok", b"a"), broken()],
            opts(Atomic),
        )
        .unwrap();
    assert!(results.iter().all(Result::is_err));
    absent("failed");
    let w = fs
        .tree_builder("abandoned")
        .with_mode(Atomic)
        .add_stream("d/item", &b"unpublished"[..]);
    drop(w);
    absent("abandoned");
    let w = fs
        .tree_builder("failed")
        .with_mode(Atomic)
        .add_stream("data", Broken);
    assert!(w.status().is_err());
    assert!(w.build().is_err());
    absent("failed");
    assert!(
        fs.build_tree_with(
            "failed",
            [TreeEntry::rename("moved", "source")],
            opts(Atomic)
        )
        .is_err()
    );
    assert!(
        fs.tree_builder("failed")
            .with_mode(Atomic)
            .add_stream("a", io::empty())
            .add_rename("moved", "source")
            .build()
            .is_err()
    );
    assert_eq!(fs.read("source").unwrap(), b"keep");
    assert_eq!(fs.list("/").unwrap().len(), before, "staging tree leaked");

    assert!(
        fs.tree_builder("retry")
            .add_stream("data", Broken)
            .build()
            .is_err()
    );
    fs.tree_builder("retry")
        .add_stream("data", &b"recovered"[..])
        .build()
        .unwrap();
    assert_eq!(fs.read("retry/data").unwrap(), b"recovered");
    let race = fs
        .tree_builder("race")
        .with_mode(Atomic)
        .add_stream("candidate", &b"one"[..]);
    fs.mkdir("race").unwrap();
    assert!(race.build().is_err());
    assert!(fs.list("race").unwrap().is_empty());

    assert!(fs.build_tree("merge", [broken()]).is_err());
    assert!(fs.list("merge").unwrap().is_empty());
    fs.build_tree("merge", [TreeEntry::reader("data", &b"retry"[..])])
        .unwrap();
    assert!(
        fs.build_tree_with("merge", [broken()], opts(MergeOverwrite))
            .is_err()
    );
    assert_eq!(fs.read("merge/data").unwrap(), b"retry");
    fs.tree_builder("merge")
        .with_mode(MergeOverwrite)
        .add_writer("data", |f| {
            f.write_all(b"new")?;
            assert_eq!(fs.read("merge/data").unwrap(), b"retry");
            Ok(())
        })
        .build()
        .unwrap();
    assert_eq!(fs.read("merge/data").unwrap(), b"new");
    assert!(
        fs.tree_builder("merge")
            .add_writer("discard", |f| {
                f.write_all(b"unfinished")?;
                Err(io::Error::other("cancelled"))
            })
            .build()
            .is_err()
    );
    assert_eq!(fs.list("merge").unwrap().len(), 1);
    assert!(
        fs.tree_builder("merge")
            .add_writer("raced", |f| {
                f.write_all(b"candidate")?;
                fs.write("merge/raced", b"winner").unwrap();
                Ok(())
            })
            .build()
            .is_err()
    );
    assert_eq!(fs.read("merge/raced").unwrap(), b"winner");
    assert_eq!(fs.list("merge").unwrap().len(), 2);

    assert!(
        fs.build_tree_with("direct", [broken()], opts(Replace))
            .is_err()
    );
    assert_eq!(fs.read("direct/data").unwrap(), b"prefix");
}

/// A failed copy must leave its source available for retry, even when a
/// consuming rename precedes the copy in the input order.
pub fn public_tree_retries(fs: &impl Vfsi) {
    fs.write("source", b"original").unwrap();
    fs.write("unrelated", b"other").unwrap();
    fs.build_tree("out", [TreeEntry::file("taken", b"winner")])
        .unwrap();
    let results = fs
        .build_tree_each(
            "out",
            [
                TreeEntry::rename("moved", "source"),
                TreeEntry::copy("taken", "source"),
                TreeEntry::rename("ok", "unrelated"),
            ],
        )
        .unwrap();
    assert_eq!(
        results[0].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    assert!(results[1].is_err());
    assert!(results[2].is_ok());
    assert_eq!(fs.read("source").unwrap(), b"original");
    assert_eq!(fs.read("out/taken").unwrap(), b"winner");
    assert_eq!(fs.read("out/ok").unwrap(), b"other");
    fs.build_tree(
        "out",
        [
            TreeEntry::copy("backup", "source"),
            TreeEntry::rename("moved", "source"),
        ],
    )
    .unwrap();
    assert_eq!(
        fs.read("out/moved").unwrap(),
        fs.read("out/backup").unwrap()
    );

    for mode in [TreeCreateMode::Merge, TreeCreateMode::MergeOverwrite] {
        let opts = TreeOptions::new()
            .with_mode(mode)
            .with_max_entries(1)
            .with_max_bytes(3)
            .with_max_path_bytes(1);
        let plan = fs
            .tree_builder("retry")
            .with_options(opts)
            .add_writer("a", |f| {
                f.write_all(b"old")?;
                assert!(f.write_all(b"x").is_err());
                Ok(())
            });
        assert!(
            plan.add_writer("b", |_| panic!("must stop on error"))
                .build()
                .is_err()
        );
        fs.tree_builder("retry")
            .with_options(opts)
            .add_stream("a", &b"new"[..])
            .build()
            .unwrap();
        assert_eq!(fs.read("retry/a").unwrap(), b"new");
        assert_eq!(fs.list("retry").unwrap().len(), 1);
    }
    assert!(
        fs.tree_builder("later")
            .add_stream("a", &b"stay"[..])
            .add_rename("b", "later/a")
            .build()
            .is_err()
    );
    assert_eq!(fs.read("later/a").unwrap(), b"stay");
}

/// Check real Linux directory exchange on a fresh rooted POSIX or io_uring client.
#[cfg(target_os = "linux")]
pub fn public_tree_exchange(fs: &impl Vfsi, base: &Path) {
    use std::{fs as local, os::unix::fs::MetadataExt};
    assert!(
        fs.capabilities()
            .unwrap()
            .contains(Capabilities::RENAME_EXCHANGE)
    );
    let opts = TreeOptions::new().with_mode(TreeCreateMode::Replace);
    let root = base.join("release");
    local::create_dir_all(root.join("old")).unwrap();
    local::write(root.join("old/data"), b"original").unwrap();
    let original = local::metadata(&root).unwrap().ino();
    let writer = fs
        .tree_builder("/release")
        .with_options(opts)
        .add_stream("nested/data", &b"replacement"[..]);
    assert_eq!(local::read(root.join("old/data")).unwrap(), b"original");
    assert!(!root.join("nested").exists());
    writer.build().unwrap();
    assert_ne!(local::metadata(&root).unwrap().ino(), original);
    assert_eq!(
        local::read(root.join("nested/data")).unwrap(),
        b"replacement"
    );
    assert!(!root.join("old").exists());
    assert_eq!(local::read_dir(base).unwrap().count(), 1);
    let aborted = fs
        .tree_builder("/release")
        .with_options(opts)
        .add_stream("temporary", &b"a"[..]);
    drop(aborted);
    let bad = TreeEntry::reader("bad", &b"too large"[..]);
    assert!(
        fs.build_tree_with("/release", [bad], opts.with_max_bytes(1))
            .is_err()
    );
    assert_eq!(
        local::read(root.join("nested/data")).unwrap(),
        b"replacement"
    );
    assert_eq!(local::read_dir(base).unwrap().count(), 1);
    fs.build_tree_with("/release", [], opts).unwrap();
    assert_eq!(local::read_dir(&root).unwrap().count(), 0);
    let race = fs
        .tree_builder("/new")
        .with_options(opts)
        .add_stream("staged", std::io::empty());
    local::create_dir(base.join("new")).unwrap();
    assert!(race.build().is_err());
    assert_eq!(local::read_dir(base.join("new")).unwrap().count(), 0);
    assert_eq!(local::read_dir(base).unwrap().count(), 2);
}
