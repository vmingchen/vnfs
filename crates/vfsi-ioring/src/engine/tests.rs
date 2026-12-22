use super::*;
use crate::{VfsiExt, local};
#[test]
fn native_completions() -> io::Result<()> {
    let mut ring = RingIo::new()?;
    let file = std::sync::Arc::new(std::fs::File::open("Cargo.toml")?);
    let data = std::fs::read("Cargo.toml")?;
    for _ in 0..2 {
        let ops = [4, 0, data.len() as u64].map(|offset| Read {
            file: file.clone(),
            offset,
            data: vec![0; 4],
        });
        let mut results = ring.read(ops.into()).into_iter();
        assert!(!ring.handle.is_null(), "unexpected synchronous fallback");
        assert_eq!(results.next().unwrap()?, &data[4..8]);
        assert_eq!(results.next().unwrap()?, &data[..4]);
        assert!(results.next().unwrap()?.is_empty());
    }
    let client = local()?;
    assert_eq!(client.vread(&["Cargo.toml"]).unwrap(), vec![data]);
    Ok(())
}

use crate::support::tempdir;
use std::num::{NonZeroU32, NonZeroUsize};
use vfsi_core::FailureState;
fn bounded(depth: u32, bytes: usize) -> Options {
    Options::default()
        .with_queue_depth(NonZeroU32::new(depth).unwrap())
        .with_max_batch_bytes(NonZeroUsize::new(bytes).unwrap())
}
#[test]
fn short_merged_writes_resume_only_the_unwritten_suffix() -> io::Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("data");
    for short in [1, 3, 4, 6] {
        std::fs::write(&path, b"00000000")?;
        let file = Arc::new(File::options().write(true).open(&path)?);
        let (mut ring, stats) = RingIo::build(Options::default())?;
        ring.short = Some(short);
        let results = ring.write(&[
            Write {
                file: file.clone(),
                offset: 0,
                data: b"abc",
            },
            Write {
                file,
                offset: 3,
                data: b"defgh",
            },
        ]);
        assert_eq!(*results[0].as_ref().unwrap(), 3);
        assert_eq!(*results[1].as_ref().unwrap(), 5);
        assert_eq!(std::fs::read(&path)?, b"abcdefgh");
        assert_eq!(stats.snapshot().submissions, 8u64.div_ceil(short.into()));
    }
    Ok(())
}
#[test]
fn short_read_and_zero_write_terminate_without_replaying() -> io::Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("data");
    std::fs::write(&path, b"abcd")?;
    let file = Arc::new(File::options().read(true).write(true).open(&path)?);
    let (mut ring, stats) = RingIo::build(bounded(2, 3))?;
    ring.short = Some(2);
    let data = ring
        .read(vec![Read {
            file: file.clone(),
            offset: 0,
            data: vec![0; 4],
        }])
        .pop()
        .unwrap()?;
    assert_eq!(data, b"ab");
    ring.short = Some(0);
    let results = ring.write(&[Write {
        file,
        offset: 0,
        data: b"1234",
    }]);
    assert_eq!(
        results[0].as_ref().unwrap_err().cause().kind(),
        io::ErrorKind::WriteZero
    );
    assert_eq!(std::fs::read(path)?, b"abcd");
    assert_eq!(stats.snapshot().submissions, 2);
    Ok(())
}
#[test]
fn publication_loss_distinguishes_prefix_unknown_and_unsent() -> io::Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("data");
    std::fs::write(&path, b"00000000")?;
    let file = Arc::new(File::options().write(true).open(&path)?);
    let (mut ring, stats) = RingIo::build(bounded(1, 2))?;
    ring.fail_wave = Some(2);
    let writes = [
        Write {
            file: file.clone(),
            offset: 0,
            data: b"abcdef",
        },
        Write {
            file,
            offset: 6,
            data: b"xx",
        },
    ];
    let results = ring.write(&writes);
    let error = results[0].as_ref().unwrap_err();
    assert_eq!(error.state(), FailureState::Unknown);
    assert_eq!(
        error.progress(),
        Some(&IoProgress::Write { bytes_written: 2 })
    );
    assert_eq!(
        results[1].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    ring.options.syscall_writes = true;
    assert!(ring.write(&writes).iter().all(Result::is_err));
    let snapshot = stats.snapshot();
    assert_eq!(
        (
            snapshot.submissions,
            snapshot.completions,
            snapshot.poisoned_executors
        ),
        (2, 1, 1)
    );
    assert_eq!(snapshot.retained_descriptors, 1);
    assert!(snapshot.retained_buffer_bytes >= 2);
    let client = crate::FsClient::new(vfsi_windows::WindowsBackend::new(dir.path(), ring)?);
    assert!(client.vwrite(&[("data", "bad"), ("new", "bad")]).is_err());
    assert!(client.vcopy(&[("data", "copy")]).is_err());
    assert!(!dir.path().join("copy").exists());
    assert!(!dir.path().join("new").exists());
    assert_eq!(&std::fs::read(path)?[4..], b"0000");
    Ok(())
}
#[test]
fn borrowed_read_failure_preserves_prefix_and_tail() -> io::Result<()> {
    use vfsi_sync::{ReadOp, backend::VectorBackend};
    let dir = tempdir()?;
    std::fs::write(dir.path().join("data"), b"abcdefgh")?;
    let (mut ring, _) = RingIo::build(bounded(1, 4))?;
    ring.fail_wave = Some(2);
    let mut b = vfsi_windows::WindowsBackend::new(dir.path(), ring)?;
    let mut first = [99; 8];
    let mut last = [99; 1];
    let results = b.vread_into_impl(
        &[
            ReadOp::from_path("/data", vfsi_core::VfOffset::At(0), 8),
            ReadOp::from_path("/data", vfsi_core::VfOffset::At(0), 1),
        ],
        &mut [&mut first, &mut last],
    )?;
    let e = results[0].as_ref().unwrap_err();
    assert_eq!(e.state(), FailureState::Unknown);
    let Some(IoProgress::Read(prefix)) = e.progress() else {
        panic!("missing prefix")
    };
    assert_eq!(prefix.bytes_read(), 4);
    assert!(prefix.data().is_none());
    assert_eq!(&first[..4], b"abcd");
    assert_eq!(&first[4..], &[99; 4]);
    assert_eq!(last, [99]);
    assert_eq!(
        results[1].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    Ok(())
}
#[test]
fn sync_loss_keeps_prior_success_and_stops_submission() -> io::Result<()> {
    let dir = tempdir()?;
    let file = Arc::new(File::create(dir.path().join("file"))?);
    let (mut ring, stats) = RingIo::build(bounded(1, 32))?;
    ring.fail_wave = Some(2);
    let results = ring.sync(&[file.clone(), file.clone(), file], SyncMode::All);
    assert!(results[0].is_ok());
    assert_eq!(
        results[1].as_ref().unwrap_err().state(),
        FailureState::Unknown
    );
    assert_eq!(
        results[2].as_ref().unwrap_err().state(),
        FailureState::NotAttempted
    );
    assert_eq!(stats.snapshot().submissions, 2);
    Ok(())
}

#[test]
fn many_small_reads_need_no_arena_and_one_enter_per_wave() -> io::Result<()> {
    let root = tempdir()?;
    let path = root.path().join("data");
    std::fs::write(&path, [42; 1024])?;
    let file = Arc::new(File::open(path)?);
    let (mut engine, telemetry) = RingIo::build(Options::default())?;
    for _ in 0..3 {
        let mut bytes = vec![[0; 4]; 256];
        let mut jobs: Vec<_> = bytes
            .iter_mut()
            .enumerate()
            .map(|(i, b)| ReadInto {
                file: file.clone(),
                offset: (i * 4) as u64,
                data: b,
            })
            .collect();
        assert!(
            engine
                .read_into(&mut jobs)
                .iter()
                .all(|r| *r.as_ref().unwrap() == 4)
        );
        assert!(bytes.iter().all(|b| b == &[42; 4]));
    }
    let stats = telemetry.snapshot();
    assert_eq!(
        (stats.waves, stats.enters, stats.scratch_growths),
        (3, 3, 0)
    );
    assert_eq!(stats.copied_read_bytes, 0);
    assert_eq!(stats.direct_read_bytes, 3072);
    Ok(())
}

#[test]
fn read_only_ring_keeps_sync_and_write_fallbacks() -> io::Result<()> {
    let root = tempdir()?;
    let file = Arc::new(File::create_new(root.path().join("file"))?);
    let (mut ring, stats) = RingIo::build(Options::default())?;
    ring.extensions = Default::default();
    let results = ring.write(&[Write {
        file: file.clone(),
        offset: 0,
        data: b"hello",
    }]);
    assert_eq!(*results[0].as_ref().unwrap(), 5);
    assert!(ring.sync(std::slice::from_ref(&file), SyncMode::All)[0].is_ok());
    assert_eq!(stats.snapshot().syscall_writes, 1);
    assert_eq!(stats.snapshot().submissions, 0);
    let result = ring.read(vec![Read {
        file,
        offset: 0,
        data: vec![0; 5],
    }]);
    assert_eq!(result[0].as_ref().unwrap(), b"hello");
    assert_eq!(stats.snapshot().completions, 1);
    Ok(())
}

#[test]
fn cache_hint_keeps_direct_owned_reads_and_drains_failed_siblings() -> io::Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("bytes");
    std::fs::write(&path, b"abcdefgh")?;
    let good = Arc::new(File::open(&path)?);
    let bad = Arc::new(File::options().write(true).open(&path)?);
    let (mut ring, stats) = RingIo::build(bounded(2, 32).with_cached_reads(true))?;
    let result = ring.read_outcomes(
        [good.clone(), bad, good.clone()]
            .into_iter()
            .map(|file| Read {
                file,
                offset: 2,
                data: vec![0; 3],
            })
            .collect(),
    );
    assert_eq!(result[0].as_ref().unwrap(), b"cde");
    assert_eq!(
        result[1].as_ref().unwrap_err().state(),
        FailureState::Failed
    );
    assert_eq!(result[2].as_ref().unwrap(), b"cde");
    let snapshot = stats.snapshot();
    assert_eq!(
        (snapshot.waves, snapshot.submissions, snapshot.completions),
        (2, 3, 3)
    );
    assert_eq!(snapshot.copied_read_bytes, 0);
    assert_eq!(snapshot.cache_hits, 0);
    let moved = std::thread::spawn(move || {
        ring.read(vec![Read {
            file: good,
            offset: 0,
            data: vec![0; 3],
        }])
    });
    assert_eq!(moved.join().unwrap()[0].as_ref().unwrap(), b"abc");
    assert_eq!(stats.snapshot().completions, 4);
    Ok(())
}

#[test]
fn flush_error_keeps_independent_siblings_and_later_waves() -> io::Result<()> {
    let root = tempdir()?;
    let path = root.path().join("file");
    let good = Arc::new(File::create(&path)?);
    let bad = Arc::new(File::open(&path)?);
    for depth in [1, 3] {
        for mode in [SyncMode::Data, SyncMode::All] {
            let (mut ring, stats) = RingIo::build(bounded(depth, 16))?;
            let results = ring.sync(&[good.clone(), bad.clone(), good.clone()], mode);
            assert!(results[0].is_ok() && results[2].is_ok());
            assert_eq!(
                results[1].as_ref().unwrap_err().state(),
                FailureState::Failed
            );
            assert_eq!(
                (stats.snapshot().submissions, stats.snapshot().completions),
                (3, 3)
            );
        }
    }
    Ok(())
}

#[test]
fn cursor_reads_observe_short_counts_and_preflight_is_atomic() -> io::Result<()> {
    use vfsi_sync::{
        FileOperand, ReadOp, SeekFrom, VfOffset,
        backend::{HandleBackend, VectorBackend},
    };
    let dir = tempdir()?;
    std::fs::write(dir.path().join("data"), b"abcdef")?;
    let (client, stats) = crate::rooted_client(dir.path(), bounded(1, 8))?;
    let mut b = client.into_inner().unwrap();
    let f = b.open_raw_impl(std::path::Path::new("/data"), 0, 0)?;
    let r = ReadOp::new(f.clone(), VfOffset::Cur, 4);
    let results = b.vread_impl(&[r.clone(), r])?;
    assert_eq!(results[0].as_ref().unwrap().data, b"abcd");
    assert_eq!(results[1].as_ref().unwrap().data, b"ef");
    assert_eq!(b.seek_raw_impl(&f, 0, SeekFrom::Cur)?, 6);
    assert_eq!(stats.snapshot().submissions, 0);
    let err = b
        .vread_impl(&[
            ReadOp::at(f.clone(), 0, 1),
            ReadOp::at(f.clone(), 0, usize::MAX - 1),
            ReadOp::at(FileOperand::from_fd(i32::MAX), 0, 1),
        ])
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::FileTooLarge);
    assert_eq!(stats.snapshot().submissions, 0);
    b.close_impl(&f)
}

#[test]
fn short_stream_pins_the_original_file_and_stops_on_request() -> io::Result<()> {
    use vfsi_sync::{FileOperand, backend::VectorBackend};
    let dir = tempdir()?;
    let path = dir.path().join("source");
    std::fs::write(&path, b"abcdef")?;
    let (mut ring, stats) = RingIo::build(bounded(1, 8))?;
    ring.short = Some(2);
    let mut b = vfsi_windows::WindowsBackend::new(dir.path(), ring)?;
    let mut bytes = Vec::new();
    b.vstream_impl(
        &[
            FileOperand::from_path("/source"),
            FileOperand::from_path("/missing"),
        ],
        8,
        8,
        &mut |i, offset, data, eof| {
            assert_eq!(i, 0);
            assert_eq!(offset as usize, bytes.len());
            if offset == 0 {
                std::fs::rename(&path, dir.path().join("old")).unwrap();
                std::fs::write(&path, b"new").unwrap();
            }
            bytes.extend_from_slice(data);
            !eof
        },
    )
    .unwrap();
    assert_eq!(bytes, b"abcdef");
    assert_eq!(stats.snapshot().submissions, 4);
    Ok(())
}
#[test]
fn multiple_waves_keep_input_order_and_use_direct_buffers() -> io::Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("pipeline");
    let f = Arc::new(
        File::options()
            .write(true)
            .read(true)
            .create_new(true)
            .open(&path)?,
    );
    let (mut ring, telemetry) = RingIo::build(bounded(5, 8192))?;
    let blocks: Vec<_> = (1..=17).map(|n| vec![n; 4096]).collect();
    let writes: Vec<_> = blocks
        .iter()
        .enumerate()
        .map(|(i, b)| Write {
            file: f.clone(),
            offset: i as u64 * 8192,
            data: b,
        })
        .collect();
    assert!(ring.write(&writes).iter().all(|r| matches!(r, Ok(4096))));
    let mut buffers = vec![vec![0; 4096]; 17];
    let mut reads: Vec<_> = buffers
        .iter_mut()
        .enumerate()
        .map(|(i, b)| ReadInto {
            file: f.clone(),
            offset: i as u64 * 8192,
            data: b,
        })
        .collect();
    assert!(
        ring.read_into(&mut reads)
            .iter()
            .all(|r| matches!(r, Ok(4096)))
    );
    assert_eq!(blocks, buffers);
    let stats = telemetry.snapshot();
    assert_eq!(stats.submissions, 34);
    assert_eq!(stats.completions, 34);
    assert_eq!(stats.waves, 18);
    assert!(stats.pipelined_waves > 0);
    assert_eq!(stats.scratch_growths, 0);
    assert_eq!(stats.direct_read_bytes, 17 * 4096);
    assert_eq!(stats.direct_write_bytes, 17 * 4096);
    Ok(())
}

#[test]
fn interrupted_pipeline_drains_previous_wave_and_abandons_queued_entries() -> io::Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("guard");
    std::fs::write(&path, [42; 16384])?;
    let f = Arc::new(File::open(&path)?);
    let (mut ring, t) = RingIo::build(bounded(4, 8192))?;
    ring.fail_wave = Some(2);
    let mut data = vec![vec![99; 4096]; 4];
    let mut reads: Vec<_> = data
        .iter_mut()
        .enumerate()
        .map(|(i, b)| ReadInto {
            file: f.clone(),
            offset: i as u64 * 4096,
            data: b,
        })
        .collect();
    let out = ring.read_into(&mut reads);
    assert!(out[..2].iter().all(|r| matches!(r, Ok(4096))));
    assert!(
        out[2..]
            .iter()
            .all(|r| r.as_ref().unwrap_err().state() == FailureState::NotAttempted)
    );
    assert!(data[..2].iter().flatten().all(|&v| v == 42));
    assert!(data[2..].iter().flatten().all(|&v| v == 99));
    let stats = t.snapshot();
    assert_eq!(
        (
            stats.submissions,
            stats.completions,
            stats.poisoned_executors
        ),
        (2, 2, 1)
    );
    assert!(ring.handle.is_null());
    Ok(())
}

#[test]
fn owned_4k_reads_preserve_order_across_inline_boundary() -> io::Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("pages");
    let bytes: Vec<_> = (0..(31 * 4096 + 17)).map(|i| (i / 4096) as u8).collect();
    std::fs::write(&path, &bytes)?;
    let file = Arc::new(File::open(path)?);
    let (mut ring, stats) = RingIo::build(bounded(64, 64 * 4096))?;
    for n in [1, 32, 33] {
        let results = ring.read_outcomes(
            (0..n)
                .rev()
                .map(|i| Read {
                    file: file.clone(),
                    offset: (i * 4096) as u64,
                    data: vec![0; 4096],
                })
                .collect(),
        );
        assert_eq!(results.len(), n);
        for (i, result) in (0..n).rev().zip(results) {
            assert_eq!(
                result.unwrap(),
                bytes[(i * 4096).min(bytes.len())..((i + 1) * 4096).min(bytes.len())]
            );
        }
    }
    let s = stats.snapshot();
    assert_eq!((s.enters, s.submissions, s.completions), (3, 66, 66));
    assert_eq!(s.direct_read_bytes, (4096 + 2 * bytes.len()) as u64);
    assert_eq!(s.copied_read_bytes, 0);
    Ok(())
}

#[test]
fn registered_4k_reuse_reorder_short_and_close() -> io::Result<()> {
    let dir = tempdir()?;
    let open = |name: &str| {
        File::options()
            .create_new(true)
            .read(true)
            .write(true)
            .open(dir.path().join(name))
            .map(Arc::new)
    };
    let a = open("a")?;
    let b = open("b")?;
    let (mut ring, t) = RingIo::build(
        Options::default()
            .with_registered_files(true)
            .with_registered_buffers(true),
    )?;
    let data = [42; 4096];
    let other = [19; 4096];
    let writes = [
        Write {
            file: a.clone(),
            offset: 0,
            data: &data,
        },
        Write {
            file: b.clone(),
            offset: 0,
            data: &other,
        },
    ];
    for _ in 0..2 {
        for r in ring.write(&writes) {
            assert_eq!(r.unwrap(), 4096)
        }
    }
    assert_eq!(t.snapshot().registration_enters, 2, "{:?}", t.snapshot());
    let out = ring.read_outcomes(
        [b.clone(), a.clone()]
            .map(|file| Read {
                file,
                offset: 0,
                data: vec![0; 4096],
            })
            .into(),
    );
    assert_eq!(t.snapshot().registration_enters, 2);
    assert_eq!(out[0].as_ref().unwrap(), &other);
    assert_eq!(out[1].as_ref().unwrap(), &data);
    let mut buf = [5; 4096];
    let res = ring.read_into(&mut [ReadInto {
        file: a.clone(),
        offset: 4093,
        data: &mut buf,
    }]);
    assert_eq!(*res[0].as_ref().unwrap(), 3);
    assert_eq!(&buf[..4], &[42, 42, 42, 5]);
    ring.closing(&a);
    let s = t.snapshot();
    assert_eq!(
        (s.registration_failures, s.poisoned_executors),
        (0, 0),
        "{s:?}"
    );
    assert_eq!((s.registered_files_used, s.registered_buffers_used), (7, 7));
    assert_eq!(s.registration_enters, 3);
    assert_eq!((s.copied_read_bytes, s.copied_write_bytes), (8195, 16384));
    Ok(())
}

#[test]
fn registered_4k_fallback_and_reopen() -> io::Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("file");
    std::fs::write(&path, vec![1; 8192])?;
    let (mut ring, t) = RingIo::build(
        bounded(2, 4096)
            .with_registered_files(true)
            .with_registered_buffers(true),
    )?;
    for value in [1, 2] {
        let file = Arc::new(File::open(&path)?);
        let mut buf = [0; 4096];
        let mut other = [0; 4096];
        let mut ops = [
            ReadInto {
                file: file.clone(),
                offset: 0,
                data: &mut buf,
            },
            ReadInto {
                file: file.clone(),
                offset: 4096,
                data: &mut other,
            },
        ];
        for r in ring.read_into(&mut ops) {
            assert_eq!(r.unwrap(), 4096)
        }
        for r in ring.read_into(&mut ops[..1]) {
            assert_eq!(r.unwrap(), 4096)
        }
        assert_eq!(buf, [value; 4096]);
        assert_eq!(other, [value; 4096]);
        ring.closing(&file);
        drop(file);
        if value == 1 {
            std::fs::remove_file(&path)?;
            std::fs::write(&path, vec![2; 8192])?;
        }
    }
    let s = t.snapshot();
    assert_eq!((s.registered_files_used, s.registered_buffers_used), (2, 2));
    assert_eq!(s.direct_read_bytes, 4 * 4096);
    assert_eq!(s.registration_failures, 0);
    Ok(())
}

#[test]
fn short_direct_write_counts_synchronous_suffix() -> io::Result<()> {
    let dir = tempdir()?;
    let p = dir.path().join("short");
    let f = Arc::new(File::create(&p)?);
    let (mut ring, t) = RingIo::build(Options::default())?;
    ring.short = Some(2);
    let out = ring.write(&[Write {
        file: f,
        offset: 0,
        data: b"abcdef",
    }]);
    assert_eq!(*out[0].as_ref().unwrap(), 6);
    assert_eq!(std::fs::read(p)?, b"abcdef");
    let s = t.snapshot();
    assert_eq!(
        (
            s.short_writes,
            s.syscall_writes,
            s.write_retries,
            s.retry_write_bytes,
            s.direct_write_bytes
        ),
        (1, 1, 1, 4, 2)
    );
    Ok(())
}

#[test]
fn fatal_completion_retires_instead_of_polling() -> io::Result<()> {
    let file = Arc::new(File::open("Cargo.toml")?);
    for registration in [false, true] {
        let (mut ring, t) = RingIo::build(Options::default().with_registered_files(registration))?;
        ring.fail_pop = true;
        let mut buf = [0; 4096];
        let out = ring.read_into(&mut [ReadInto {
            file: file.clone(),
            offset: 0,
            data: &mut buf,
        }]);
        let state = out[0].as_ref().unwrap_err().state();
        assert_eq!(
            state,
            if registration {
                FailureState::NotAttempted
            } else {
                FailureState::Unknown
            }
        );
        let s = t.snapshot();
        assert_eq!((s.poisoned_executors, s.completions), (1, 0));
        assert_eq!(s.registration_failures, u64::from(registration));
        assert!(ring.check_write_admission().is_err());
    }
    Ok(())
}

#[test]
fn failed_pipeline_pop_waits_for_all_borrowed_buffers() -> io::Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("p");
    std::fs::write(&path, [23; 8192])?;
    let file = Arc::new(File::open(path)?);
    let (mut ring, t) = RingIo::build(bounded(4, 4096))?;
    ring.fail_pop = true;
    let mut buf = [0; 8192];
    let mut ops: Vec<_> = buf
        .chunks_mut(4096)
        .map(|data| ReadInto {
            file: file.clone(),
            offset: 0,
            data,
        })
        .collect();
    let out = ring.read_into(&mut ops);
    assert!(
        out.iter()
            .all(|r| r.as_ref().unwrap_err().state() == FailureState::Unknown)
    );
    assert_eq!(t.snapshot().pipelined_waves, 1);
    assert_eq!(t.snapshot().poisoned_executors, 1);
    assert_eq!(buf, [23; 8192]);
    Ok(())
}
