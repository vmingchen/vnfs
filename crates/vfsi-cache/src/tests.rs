use super::{Builder, Consistency, integration::*};
use std::{io, sync::atomic::Ordering::Relaxed};
use vfsi_core::api::*;

fn engine() -> (tempfile::TempDir, Engine) {
    engine_with_speculation(0)
}

fn engine_with_speculation(extra: u64) -> (tempfile::TempDir, Engine) {
    configured_engine(Builder::default().max_speculative_bytes(extra))
}

fn configured_engine(builder: Builder) -> (tempfile::TempDir, Engine) {
    let temp = tempfile::tempdir().unwrap();
    // Keep the directory named while anonymous inodes are created.
    let path = temp.path().join("store");
    let engine = builder
        .consistency(Consistency::CloseToOpen)
        .directory(&path)
        .allow_tmpfs_for_tests()
        .max_disk_bytes(16 << 20)
        .engine()
        .unwrap();
    (temp, engine)
}
fn obs(change: u64, token: u8) -> Option<Observation> {
    Some(Observation {
        id: FsObjId::new(0, 0),
        size: 8192,
        change: Some(change),
        incarnation: Some(Box::new([token])),
    })
}
fn attach(e: &Engine, v: u64) -> Admission {
    e.admit(e.begin_open().unwrap(), obs(v, 1)).unwrap()
}
fn demand(a: &Admission) -> Demand<'_> {
    Demand {
        admission: Some(a),
        offset: 0,
        length: 4096,
    }
}
fn fetch(m: &[Miss], byte: u8) -> EachResult<ReadOutput> {
    Ok(m.iter()
        .map(|m| Ok(ReadOutput::owned(m.offset, vec![byte; m.length], false)))
        .collect())
}
fn read(e: &Engine, a: &Admission, b: u8) -> u8 {
    e.read(&[demand(a)], 4096, |m| fetch(m, b))
        .unwrap()
        .pop()
        .unwrap()
        .unwrap()
        .data()
        .unwrap()[0]
}

#[test]
fn token_and_version_are_independent_and_late_admission_cannot_replace_newer() {
    let (_dir, e) = engine();
    let first = attach(&e, 0);
    assert_eq!(read(&e, &first, 1), 1);
    let matching = attach(&e, 0);
    assert_eq!(read(&e, &matching, 2), 1);
    let late = e.begin_open().unwrap();
    let next = e.admit(e.begin_open().unwrap(), obs(0, 2)).unwrap();
    assert_eq!(read(&e, &next, 2), 2);
    assert!(e.admit(late, obs(0, 1)).is_none());
    assert_eq!(read(&e, &next, 3), 2);
    let changed = e.admit(e.begin_open().unwrap(), obs(3, 2)).unwrap();
    assert_eq!(read(&e, &changed, 3), 3);
    for token in [None, Some(Box::<[u8]>::default())] {
        let mut missing = obs(3, 2).unwrap();
        missing.incarnation = token;
        assert!(e.admit(e.begin_open().unwrap(), Some(missing)).is_none());
    }
    assert_eq!(read(&e, &changed, 5), 5);
}

#[test]
fn suspended_fill_cannot_publish_after_invalidation() {
    let (_dir, e) = engine();
    let first = attach(&e, 7);
    let result = e
        .read(&[demand(&first)], 4096, |m| {
            let old = e.begin_open().unwrap();
            let w1 = e.fence(Some(vec![first.id]));
            let w2 = e.fence(Some(vec![first.id]));
            assert!(e.begin_open().is_none());
            w1.resolve(true, false);
            assert!(e.begin_open().is_none());
            w2.resolve(false, false);
            assert!(e.admit(old, obs(7, 1)).is_none());
            let new = attach(&e, 7);
            assert_eq!(read(&e, &new, 4), 4);
            fetch(m, 2)
        })
        .unwrap();
    assert_eq!(result[0].as_ref().unwrap().data().unwrap()[0], 2);
    assert_eq!(read(&e, &attach(&e, 7), 5), 4);
    assert_eq!(e.stats().fills, 1);
    assert_eq!(e.stats().inflight_bytes, 0);
}
#[test]
fn cancelled_producer_releases_reservations_and_waiter_uses_own_open() {
    let (_dir, e) = engine();
    let a = attach(&e, 1);
    let b = attach(&e, 1);
    let result = std::panic::catch_unwind(|| e.read(&[demand(&a)], 4096, |_| panic!("cancel")));
    assert!(result.is_err());
    let mut calls = 0;
    let rows = e
        .read(&[demand(&a), demand(&b)], 8192, |misses| {
            assert_eq!(misses.len(), 1);
            assert_eq!(misses[0].slot, calls);
            calls += 1;
            if calls == 1 {
                Ok(vec![Err(OpError::failed(
                    io::Error::from_raw_os_error(libc::ESTALE),
                    None,
                ))])
            } else {
                fetch(misses, 9)
            }
        })
        .unwrap();
    assert!(rows[0].is_err());
    assert_eq!(rows[1].as_ref().unwrap().data().unwrap()[0], 9);
    assert_eq!(e.stats().inflight_bytes, 0);
    assert_eq!(read(&e, &b, 5), 5);
    assert_eq!(read(&e, &a, 6), 5);
}
#[test]
fn incomplete_local_writes_and_late_errors_do_not_poison_source() {
    let (_dir, e) = engine();
    for errno in [libc::ENOSPC, libc::EIO] {
        let a = attach(&e, 1);
        e.pin(&a).unwrap().write_fault.store(errno, Relaxed);
        assert_eq!(read(&e, &a, 1), 1);
        assert_eq!(read(&e, &a, 2), 2);
        assert!(e.pin(&a).is_none());
    }
    let a = attach(&e, 1);
    assert_eq!(read(&e, &a, 7), 7);
    e.pin(&a)
        .unwrap()
        .sparse()
        .unwrap()
        .file
        .set_len(0)
        .unwrap();
    assert_eq!(read(&e, &a, 4), 4);
    let b = attach(&e, 1);
    assert_eq!(read(&e, &b, 8), 8);
    e.storage_error(Some(&b));
    assert_eq!(read(&e, &b, 9), 9);
    e.storage_error(None);
    assert!(e.begin_open().is_none());
}
#[test]
fn short_reads_and_bad_source_progress_never_publish_partial_units() {
    let (_dir, e) = engine();
    let a = attach(&e, 1);
    let rows = e
        .read(&[demand(&a)], 4096, |_| {
            Ok(vec![Ok(ReadOutput::owned(0, vec![2; 10], false))])
        })
        .unwrap();
    assert_eq!(rows[0].as_ref().unwrap().bytes_read(), 10);
    assert_eq!(e.stats().fills, 0);
    assert_eq!(read(&e, &a, 3), 3);
    let mut suffix = demand(&a);
    suffix.offset = 4096;
    let rows = e
        .read(&[demand(&a), suffix], 8192, |_| {
            Err(vfsi_core::internal::errors::from_status(
                vfsi_core::StatusCode::Nfs(13),
            ))
        })
        .unwrap();
    assert!(rows[0].is_ok());
    let error = rows[1].as_ref().unwrap_err();
    assert_eq!(error.state(), FailureState::NotAttempted);
    assert_eq!(
        vfsi_core::native_status(error.cause()),
        Some(vfsi_core::StatusCode::Nfs(13))
    );
    e.read(&[suffix], 4096, |_| {
        Ok(vec![Ok(ReadOutput::owned(4096, vec![], true))])
    })
    .unwrap();
    assert_eq!(read(&e, &a, 4), 4);
}
#[test]
fn denied_mutation_keeps_clean_data_but_unknown_completion_blocks_reuse() {
    let (_dir, e) = engine();
    let a = attach(&e, 1);
    assert_eq!(read(&e, &a, 1), 1);
    e.fence(None)
        .finish::<()>(&Err(ErrorKind::PermissionDenied.into()));
    assert_eq!(read(&e, &a, 2), 1);
    let active = e.fence(Some(vec![a.id]));
    assert_eq!(read(&e, &a, 2), 2);
    active.finish::<()>(&Ok(vec![Err(OpError::unknown(
        ErrorKind::TimedOut.into(),
        None,
    ))]));
    assert!(e.admit(e.begin_open().unwrap(), obs(2, 1)).is_none());
    assert_eq!(read(&e, &a, 3), 3);
}

#[test]
fn native_partial_hit_preserves_original_failure_offset() {
    let (_dir, e) = engine();
    let a = attach(&e, 1);
    assert_eq!(read(&e, &a, 2), 2);
    let d = Demand {
        length: 8192,
        ..demand(&a)
    };
    let rows = e
        .read_native(&[d], 8192, |m| {
            assert_eq!(m.len(), 1);
            assert_eq!((m[0].offset, m[0].length), (4096, 4096));
            Ok(vec![Err(OpError::failed(
                ErrorKind::Other.into(),
                Some(IoProgress::Read(ReadOutput::owned(4096, vec![3; 7], false))),
            ))])
        })
        .unwrap();
    assert!(
        matches!(rows[0].as_ref().unwrap_err().progress(),Some(IoProgress::Read(r)) if r.bytes_read()==4103 && r.offset()==0 && r.data().unwrap()[4095..]==[2,3,3,3,3,3,3,3])
    );
    assert_eq!(e.stats().inflight_bytes, 0);
}

#[test]
fn evicted_producer_cannot_overwrite_replacement() {
    let (_dir, e) = engine();
    let a = attach(&e, 1);
    let start = std::sync::Barrier::new(2);
    let finish = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let producer = scope.spawn(|| {
            e.read(&[demand(&a)], 4096, |m| {
                start.wait();
                finish.wait();
                fetch(m, 1)
            })
        });
        start.wait();
        e.evict(Some(a.id));
        let b = attach(&e, 1);
        let value = read(&e, &b, 2);
        finish.wait();
        assert_eq!(value, 2);
        assert_eq!(
            producer.join().unwrap().unwrap()[0]
                .as_ref()
                .unwrap()
                .data()
                .unwrap()[0],
            1
        );
        assert_eq!(read(&e, &b, 3), 2);
    });
    assert_eq!(e.stats().objects, 1);
    assert_eq!(e.stats().inflight_bytes, 0);
}

#[test]
fn mixed_reads_do_not_retry_a_short_leading_miss() {
    let (_dir, e) = engine();
    let a = attach(&e, 1);
    let suffix = Demand {
        offset: 4096,
        ..demand(&a)
    };
    e.read(&[suffix], 4096, |m| fetch(m, 3)).unwrap();
    let mut calls = 0;
    let rows = e
        .read(
            &[Demand {
                length: 8192,
                ..demand(&a)
            }],
            8192,
            |m| {
                calls += 1;
                assert_eq!((m.len(), m[0].length), (1, 4096));
                Ok(vec![Ok(ReadOutput::owned(0, vec![4; 23], false))])
            },
        )
        .unwrap();
    assert_eq!(calls, 1);
    assert_eq!(rows[0].as_ref().unwrap().data().unwrap(), [4; 23]);
}

#[test]
fn short_miss_after_cached_prefix_keeps_progress_without_replay() {
    let (_dir, e) = engine();
    let a = attach(&e, 1);
    assert_eq!(read(&e, &a, 7), 7);
    let rows = e
        .read(
            &[Demand {
                length: 8192,
                ..demand(&a)
            }],
            8192,
            |m| {
                assert_eq!((m.len(), m[0].offset, m[0].length), (1, 4096, 4096));
                Ok(vec![Ok(ReadOutput::owned(4096, vec![9; 17], false))])
            },
        )
        .unwrap();
    let output = rows[0].as_ref().unwrap();
    assert_eq!(
        output.data().unwrap(),
        [vec![7; 4096], vec![9; 17]].concat()
    );
    assert!(!output.eof());
    assert_eq!(e.stats().fills, 1);
}

#[test]
fn failed_mutation_can_truncate_without_confirmed_write_progress() {
    let (_dir, e) = engine();
    let a = attach(&e, 1);
    assert_eq!(read(&e, &a, 1), 1);
    e.fence(None)
        .finish::<()>(&Ok(vec![Err(OpError::not_attempted(
            ErrorKind::PermissionDenied.into(),
        ))]));
    assert_eq!(read(&e, &a, 2), 1);
    e.fence(None).finish::<()>(&Ok(vec![Err(OpError::failed(
        ErrorKind::WriteZero.into(),
        None,
    ))]));
    assert_eq!(read(&e, &a, 2), 2);
    // A known failure is resolved. Fresh authorizations may cache again.
    assert_eq!(read(&e, &attach(&e, 2), 3), 3);
    assert_eq!(read(&e, &attach(&e, 2), 4), 3);
}

#[test]
fn concurrent_first_fills_share_one_sparse_file() {
    let (_dir, e) = engine();
    let a = attach(&e, 1);
    let gate = std::sync::Barrier::new(2);
    let fill = |offset, byte| {
        let request = Demand {
            offset,
            ..demand(&a)
        };
        let result = e
            .read(&[request], 4096, |m| {
                gate.wait();
                fetch(m, byte)
            })
            .unwrap();
        assert_eq!(result[0].as_ref().unwrap().data().unwrap()[0], byte);
    };
    assert_eq!(e.0.store.files.load(Relaxed), 0);
    std::thread::scope(|scope| {
        scope.spawn(|| fill(0, 1));
        scope.spawn(|| fill(4096, 2));
    });
    assert_eq!(e.0.store.files.load(Relaxed), 1);
    let both = Demand {
        length: 8192,
        ..demand(&a)
    };
    let result = e
        .read(&[both], 8192, |_| panic!("expected a full hit"))
        .unwrap();
    let data = result[0].as_ref().unwrap().data().unwrap();
    assert_eq!(&data[..4096], &[1; 4096]);
    assert_eq!(&data[4096..], &[2; 4096]);
}

#[test]
fn scan_bypass_still_retires_an_unexpected_eof() {
    let (_dir, e) = engine();
    let mut file = obs(1, 1).unwrap();
    file.size = 17 << 20;
    let a = e.admit(e.begin_open().unwrap(), Some(file)).unwrap();
    let scan = Demand {
        length: 17 << 20,
        ..demand(&a)
    };
    let result = e
        .read(&[scan], 17 << 20, |_| {
            Ok(vec![Ok(ReadOutput::owned(0, vec![1; 4096], true))])
        })
        .unwrap();
    assert_eq!(result[0].as_ref().unwrap().bytes_read(), 4096);
    assert_eq!(e.stats().scan_bypasses, 1);
    assert!(e.pin(&a).is_none());
}

#[test]
fn native_disjoint_holes_and_cached_islands_preserve_order_and_progress() {
    let (_dir, e) = engine();
    let mut file = obs(1, 1).unwrap();
    file.size = 5 * 4096;
    let a = e.admit(e.begin_open().unwrap(), Some(file)).unwrap();
    let req = |offset, length| Demand {
        offset,
        length,
        ..demand(&a)
    };
    e.read_native(&[req(4096, 4096), req(12288, 4096)], 8192, |m| fetch(m, 2))
        .unwrap()
        .into_iter()
        .for_each(|r| {
            r.unwrap();
        });
    let rows = e
        .read_native(&[req(0, 20480)], 20480, |m| {
            assert_eq!(
                m.iter().map(|m| (m.offset, m.length)).collect::<Vec<_>>(),
                [(0, 4096), (8192, 4096), (16384, 4096)]
            );
            Ok(vec![
                Ok(ReadOutput::owned(0, vec![1; 4096], false)),
                Err(OpError::unknown(
                    ErrorKind::TimedOut.into(),
                    Some(IoProgress::Read(ReadOutput::owned(8192, vec![3; 5], false))),
                )),
                Ok(ReadOutput::owned(16384, vec![4; 4096], true)),
            ])
        })
        .unwrap();
    let error = rows[0].as_ref().unwrap_err();
    assert_eq!(error.state(), FailureState::Unknown);
    let Some(IoProgress::Read(prefix)) = error.progress() else {
        panic!()
    };
    assert_eq!(
        prefix.data().unwrap(),
        [vec![1; 4096], vec![2; 4096], vec![3; 5]].concat()
    );
    let rows = e
        .read_native(&[req(0, 20480)], 20480, |m| {
            assert_eq!((m.len(), m[0].offset, m[0].length), (1, 8192, 4096));
            fetch(m, 3)
        })
        .unwrap();
    let row = rows[0].as_ref().unwrap();
    assert!(row.eof());
    assert_eq!(
        row.data().unwrap(),
        [1, 2, 3, 2, 4].map(|v| vec![v; 4096]).concat()
    );
}

#[test]
fn native_mixed_invalidation_during_fetch_never_combines_generations() {
    let (_dir, e) = engine();
    let a = attach(&e, 1);
    read(&e, &a, 1);
    let result = e
        .read_native(
            &[Demand {
                length: 8192,
                ..demand(&a)
            }],
            8192,
            |m| {
                assert_eq!(m[0].offset, 4096);
                e.evict(None);
                fetch(m, 2)
            },
        )
        .unwrap();
    assert_eq!(
        result[0].as_ref().unwrap_err().cause().raw_os_error(),
        Some(libc::ESTALE)
    );
    assert_eq!(e.stats().inflight_bytes, 0);
}

#[test]
fn native_mixed_short_suffix_stops_without_replay() {
    for eof in [false, true] {
        let (_dir, e) = engine();
        let a = attach(&e, 1);
        read(&e, &a, 7);
        let mut calls = 0;
        let result = e
            .read_native(
                &[Demand {
                    offset: 4090,
                    length: 100,
                    ..demand(&a)
                }],
                100,
                |m| {
                    calls += 1;
                    assert_eq!((m[0].offset, m[0].length), (4096, 94));
                    Ok(vec![Ok(ReadOutput::owned(4096, vec![8; 3], eof))])
                },
            )
            .unwrap();
        assert_eq!(calls, 1);
        if eof {
            assert_eq!(
                result[0].as_ref().unwrap_err().cause().raw_os_error(),
                Some(libc::ESTALE)
            );
            assert!(e.pin(&a).is_none());
            continue;
        }
        let row = result[0].as_ref().unwrap();
        assert!(!row.eof());
        assert_eq!(row.data().unwrap(), [7, 7, 7, 7, 7, 7, 8, 8, 8]);
    }
}

#[test]
fn later_growth_rejects_earlier_mixed_data_without_replay() {
    let (_dir, e) = engine();
    let a = attach(&e, 1);
    read(&e, &a, 7);
    let mut calls = 0;
    let result = e
        .read_native(
            &[
                Demand {
                    length: 8192,
                    ..demand(&a)
                },
                Demand {
                    offset: 8192,
                    length: 1,
                    ..demand(&a)
                },
            ],
            8193,
            |m| {
                calls += 1;
                assert_eq!(m.len(), 2);
                fetch(m, 8)
            },
        )
        .unwrap();
    assert_eq!(calls, 1);
    assert_eq!(
        result[0].as_ref().unwrap_err().cause().raw_os_error(),
        Some(libc::ESTALE)
    );
    assert_eq!(result[1].as_ref().unwrap().data().unwrap(), [8]);
    assert!(e.pin(&a).is_none());
}

#[test]
fn earlier_local_write_failure_does_not_reject_a_mixed_read() {
    let (_dir, e) = engine();
    let mut file = obs(1, 1).unwrap();
    file.size = 12288;
    let a = e.admit(e.begin_open().unwrap(), Some(file)).unwrap();
    read(&e, &a, 7);
    e.pin(&a).unwrap().write_fault.store(libc::ENOSPC, Relaxed);
    let rows = e
        .read_native(
            &[
                Demand {
                    offset: 8192,
                    ..demand(&a)
                },
                Demand {
                    length: 8192,
                    ..demand(&a)
                },
            ],
            12288,
            |m| fetch(m, 8),
        )
        .unwrap();
    assert!(rows[0].is_ok());
    assert_eq!(
        rows[1].as_ref().unwrap().data().unwrap(),
        [vec![7; 4096], vec![8; 4096]].concat()
    );
    assert!(e.pin(&a).is_none());
}

#[test]
fn direct_overlap_can_invalidate_a_mixed_sibling() {
    let (_dir, e) = engine();
    let a = attach(&e, 1);
    read(&e, &a, 7);
    let rows = e
        .read_native(
            &[
                Demand {
                    length: 8192,
                    ..demand(&a)
                },
                Demand {
                    length: 12288,
                    ..demand(&a)
                },
            ],
            20480,
            |m| {
                assert_eq!((m[1].offset, m[1].length), (0, 12288));
                fetch(m, 8)
            },
        )
        .unwrap();
    assert_eq!(
        rows[0].as_ref().unwrap_err().cause().raw_os_error(),
        Some(libc::ESTALE)
    );
    assert_eq!(rows[1].as_ref().unwrap().bytes_read(), 12288);
    assert!(e.pin(&a).is_none());
}

#[test]
fn malformed_mutations_revoke_admission_even_without_reported_effects() {
    for count in [0, 2] {
        let (_dir, e) = engine();
        let a = attach(&e, 1);
        assert_eq!(read(&e, &a, 1), 1);
        e.fence(None).finish_batch::<()>(0, Ok(vec![])).unwrap();
        assert_eq!(read(&e, &a, 2), 1);
        let rows = (0..count)
            .map(|_| Err(OpError::not_attempted(ErrorKind::Interrupted.into())))
            .collect();
        let errors = e
            .fence(Some(vec![a.id]))
            .finish_batch::<()>(1, Ok(rows))
            .unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].as_ref().unwrap_err().state(),
            FailureState::Unknown
        );
        assert_eq!(read(&e, &a, 3), 3);
        assert!(e.admit(e.begin_open().unwrap(), obs(2, 1)).is_none());
    }
}

#[test]
fn malformed_read_count_keeps_hits_and_reports_dispatched_misses_as_unknown() {
    for count in [0, 2] {
        let (_dir, e) = engine();
        let a = attach(&e, 1);
        let hit = demand(&a);
        let miss = Demand {
            offset: 4096,
            ..hit
        };
        assert_eq!(read(&e, &a, 1), 1);
        for requests in [&[miss][..], &[hit, miss][..]] {
            let rows = e
                .read(requests, 8192, |m| {
                    assert_eq!(m.len(), 1);
                    fetch(&vec![m[0]; count], 2)
                })
                .unwrap();
            assert_eq!(rows.len(), requests.len());
            assert_eq!(
                rows.last().unwrap().as_ref().unwrap_err().state(),
                FailureState::Unknown
            );
            if rows.len() == 2 {
                assert_eq!(rows[0].as_ref().unwrap().data().unwrap()[0], 1);
            }
        }
    }
}

#[test]
fn speculative_retry_accounts_for_every_dispatched_miss() {
    for later_unknown in [true, false] {
        for outer in [true, false] {
            let (_dir, e) = engine_with_speculation(4096);
            let mut file = obs(1, 1).unwrap();
            file.size = 12288;
            let a = e.admit(e.begin_open().unwrap(), Some(file)).unwrap();
            let req = |offset, length| Demand {
                offset,
                length,
                ..demand(&a)
            };
            e.read(&[req(4096, 4096)], 4096, |m| fetch(m, 1))
                .unwrap()
                .pop()
                .unwrap()
                .unwrap();
            let mut calls = 0;
            let rows = e
                .read(&[req(1, 12287)], 12288, |m| {
                    calls += 1;
                    let skipped =
                        || Err(OpError::not_attempted(ErrorKind::PermissionDenied.into()));
                    if calls == 1 {
                        assert_eq!(m.len(), 2);
                        return Ok(vec![
                            Err(OpError::failed(ErrorKind::Other.into(), None)),
                            if later_unknown {
                                Err(OpError::unknown(ErrorKind::TimedOut.into(), None))
                            } else {
                                skipped()
                            },
                        ]);
                    }
                    if outer {
                        Err(vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Connection,
                            "retry unavailable",
                        ))
                    } else {
                        Ok(vec![skipped()])
                    }
                })
                .unwrap();
            assert_eq!(calls, if later_unknown { 1 } else { 2 });
            if outer && !later_unknown {
                assert_eq!(
                    vfsi_core::transport_kind(rows[0].as_ref().unwrap_err().cause()),
                    Some(vfsi_core::TransportKind::Connection)
                );
            }
            assert_eq!(
                rows[0].as_ref().unwrap_err().state(),
                if later_unknown {
                    FailureState::Unknown
                } else {
                    FailureState::Failed
                }
            );
        }
    }
}

#[test]
fn public_speculative_read_does_not_retry_an_interrupted_prefix() {
    let (_dir, e) = engine_with_speculation(4096);
    let a = attach(&e, 1);
    let req = Demand {
        offset: 1,
        length: 4095,
        ..demand(&a)
    };
    let mut calls = 0;
    let rows = e
        .read(&[req], 4096, |m| {
            calls += 1;
            assert_eq!(m[0].offset, 0);
            Ok(vec![Err(OpError::failed(
                ErrorKind::Interrupted.into(),
                Some(IoProgress::Read(ReadOutput::owned(0, vec![1; 5], false))),
            ))])
        })
        .unwrap();
    assert_eq!(calls, 1);
    let err = rows[0].as_ref().unwrap_err();
    assert_eq!(err.cause().kind(), ErrorKind::Interrupted);
    assert!(err.progress().is_none());
}

#[test]
fn local_invalidation_after_short_miss_does_not_replay_uncertain_suffix() {
    let (_dir, e) = engine();
    let mut file = obs(1, 1).unwrap();
    file.size = 4 * 4096;
    let a = e.admit(e.begin_open().unwrap(), Some(file)).unwrap();
    let req = |offset, length| Demand {
        offset,
        length,
        ..demand(&a)
    };
    let hits = [req(0, 4096), req(8192, 4096)];
    for outcome in e.read(&hits, 8192, |m| fetch(m, 1)).unwrap() {
        outcome.unwrap();
    }
    let rows = e
        .read(&[req(0, 16384)], 16384, |m| {
            assert_eq!(m.len(), 2);
            e.evict(Some(a.id));
            Ok(vec![
                Ok(ReadOutput::owned(4096, vec![2; 5], false)),
                Err(OpError::unknown(ErrorKind::TimedOut.into(), None)),
            ])
        })
        .unwrap();
    assert_eq!(rows[0].as_ref().unwrap_err().state(), FailureState::Unknown);
}

#[test]
fn pressure_bypass_retires_a_truncated_generation() {
    let (_dir, e) = configured_engine(Builder::default().max_inflight_bytes(10000));
    let a = attach(&e, 1);
    assert_eq!(read(&e, &a, 1), 1);
    let full = Demand {
        length: 8192,
        ..demand(&a)
    };
    let rows = e
        .read(&[full], 8192, |m| {
            assert_eq!(m[0].offset, 0);
            Ok(vec![Ok(ReadOutput::owned(0, vec![], true))])
        })
        .unwrap();
    assert!(rows[0].as_ref().unwrap().eof());
    assert_eq!(e.stats().pressure, 1);
    assert_eq!(read(&e, &a, 2), 2);
}

#[test]
fn invalidated_native_read_retains_uncertainty_without_stale_bytes() {
    let (_dir, e) = engine();
    let a = attach(&e, 1);
    read(&e, &a, 7);
    let req = |length| Demand {
        length,
        ..demand(&a)
    };
    let rows = e
        .read_native(&[req(8192), req(12288)], 20480, |m| {
            let mut rows = fetch(m, 8)?;
            rows[0] = Err(OpError::unknown(ErrorKind::TimedOut.into(), None));
            Ok(rows)
        })
        .unwrap();
    let error = rows[0].as_ref().unwrap_err();
    assert_eq!(error.state(), FailureState::Unknown);
    assert!(error.progress().is_none());
    assert_eq!(rows[1].as_ref().unwrap().bytes_read(), 12288);
}

#[test]
fn native_read_failure_accounts_for_dispatched_suffix() {
    for uncertain in [false, true] {
        let (_dir, e) = engine();
        let mut file = obs(1, 1).unwrap();
        file.size = 12288;
        let a = e.admit(e.begin_open().unwrap(), Some(file)).unwrap();
        let req = |offset, length| Demand {
            offset,
            length,
            ..demand(&a)
        };
        e.read_native(&[req(4096, 4096)], 4096, |m| fetch(m, 1))
            .unwrap()
            .pop()
            .unwrap()
            .unwrap();
        let rows = e
            .read_native(&[req(0, 12288)], 12288, |m| {
                assert_eq!(m.len(), 2);
                let denied = ErrorKind::PermissionDenied.into();
                if uncertain {
                    Ok(vec![
                        Err(OpError::failed(
                            denied,
                            Some(IoProgress::Read(ReadOutput::owned(0, vec![2; 5], false))),
                        )),
                        Err(OpError::unknown(ErrorKind::TimedOut.into(), None)),
                    ])
                } else {
                    Ok(vec![
                        Err(OpError::not_attempted(denied)),
                        Ok(ReadOutput::owned(8192, vec![3; 4096], true)),
                    ])
                }
            })
            .unwrap();
        let err = rows[0].as_ref().unwrap_err();
        assert_eq!(err.cause().kind(), ErrorKind::PermissionDenied);
        if uncertain {
            assert_eq!(err.state(), FailureState::Unknown);
            let Some(IoProgress::Read(prefix)) = err.progress() else {
                panic!()
            };
            assert_eq!(prefix.data().unwrap(), [2; 5]);
        } else {
            assert_eq!(err.state(), FailureState::Failed);
            assert!(err.progress().is_none());
        }
    }
}
