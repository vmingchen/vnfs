//! Allocation regressions for dispatch and ADB planning, excluding payload storage.
#[path = "support/allocation.rs"]
mod allocation;

use std::path::Path;
use vfsi_core::api::internal::{
    OwnedReadResult, ReadRequest, consume_ops, public_read_results, read_batch,
};
use vfsi_core::api::*;

fn measured<T>(run: impl FnOnce() -> T) -> (T, usize) {
    let (output, count, _) = allocation::measure(run);
    (output, count)
}
struct File;

#[cfg(unix)]
#[test]
fn path_split_borrows_both_components_without_allocating() {
    let path = b"/parent/\xff//leaf///";
    let ((parent, leaf), allocations) =
        measured(|| vfsi_core::path::split_path_bytes(path).unwrap());
    assert_eq!(allocations, 0);
    assert_eq!(parent, b"parent/\xff");
    assert_eq!(leaf, b"leaf");
    assert_eq!(parent.as_ptr(), path[1..].as_ptr());
    assert_eq!(leaf.as_ptr(), path[11..].as_ptr());
}

#[test]
fn adb_planning_uses_constant_storage_even_for_huge_valid_counts() {
    let pattern = vfsi_core::Adb::blocknum_only("/unused", 0, 0, usize::MAX, 0, 0);
    let (mut layout, allocations) = measured(|| vfsi_core::internal::adb_layout(&pattern).unwrap());
    assert_eq!(allocations, 0, "layout must not allocate per-block storage");
    assert_eq!(layout.len(), usize::MAX);
    assert_eq!(layout.next(), Some((0, Some(0), None)));
    assert_eq!(
        layout.next_back(),
        Some(((usize::MAX - 1) as u64, Some(0), None))
    );
}

impl FileHandle for File {
    fn path(&self) -> &Path {
        Path::new("/file")
    }
    fn try_close(&mut self) -> IoResult<()> {
        Ok(())
    }
    fn is_closed(&self) -> bool {
        false
    }
    fn close(self) -> IoResult<()> {
        Ok(())
    }
}
#[test]
fn singleton_buffer_reads_allocate_only_backend_results_and_output() {
    let mut buffer = [0; 1];
    let (result, allocations) = measured(|| {
        consume_ops(
            [ReadOp::into(&File, 7, &mut buffer)],
            1,
            |_, _, _| (),
            |_, offset, buffer| (offset, buffer),
            |_, _| panic!("no owned request"),
            |requests, _| {
                requests[0].1[0] = 42;
                Ok(vec![Ok(ReadIntoResult {
                    offset: 7,
                    bytes_read: 1,
                    eof: false,
                })])
            },
        )
        .unwrap()
    });
    assert_eq!(result[0].as_ref().unwrap().bytes_read(), 1);
    assert_eq!(buffer, [42]);
    assert!(
        allocations <= 2,
        "singleton dispatcher allocated {allocations} times"
    );
}
#[test]
fn homogeneous_owned_reads_do_not_allocate_a_reordering_buffer() {
    let (result, allocations) = measured(|| {
        consume_ops::<File, (), ()>(
            [
                ReadOp::whole("/a"),
                ReadOp::whole("/b"),
                ReadOp::whole("/c"),
            ],
            1,
            |_, _, _| (),
            |_, _, _| (),
            |requests, _| {
                Ok(requests
                    .iter()
                    .map(|_| {
                        Ok(OwnedReadResult {
                            offset: 0,
                            data: Vec::new(),
                            eof: true,
                        })
                    })
                    .collect())
            },
            |_, _| panic!("no buffered request"),
        )
        .unwrap()
    });
    assert_eq!(result.len(), 3);
    assert!(
        allocations <= 3,
        "homogeneous dispatcher allocated {allocations} times"
    );
}

#[test]
fn homogeneous_dispatch_staging_stays_constant_across_batch_sizes() {
    for count in [1, 3, 32, 1024] {
        let (results, allocations) = measured(|| {
            consume_ops::<File, (), ()>(
                (0..count).map(|_| ReadOp::whole("/file")),
                0,
                |_, _, _| (),
                |_, _, _| (),
                |requests, budget| {
                    read_batch(
                        requests,
                        budget,
                        |_, _| panic!("no ranges"),
                        |paths, _| Ok(paths.iter().map(|_| Ok(Vec::new())).collect()),
                    )
                },
                |_, _| panic!("no buffers"),
            )
            .unwrap()
        });
        assert_eq!(results.len(), count);
        assert!(
            allocations <= 4,
            "{count} owned requests allocated {allocations} times"
        );

        let mut buffers = vec![[0; 1]; count];
        let (results, allocations) = measured(|| {
            consume_ops(
                buffers
                    .iter_mut()
                    .map(|buffer| ReadOp::into(&File, 7, buffer)),
                count,
                |_, _, _| (),
                |_, offset, buffer| (offset, buffer),
                |_, _| panic!("no owned reads"),
                |requests, _| {
                    Ok(requests
                        .iter_mut()
                        .map(|(offset, buffer)| {
                            buffer[0] = 42;
                            Ok(ReadIntoResult {
                                offset: *offset,
                                bytes_read: 1,
                                eof: false,
                            })
                        })
                        .collect())
                },
            )
            .unwrap()
        });
        assert_eq!(results.len(), count);
        assert!(buffers.iter().all(|buffer| buffer == &[42]));
        assert!(
            allocations <= 3,
            "{count} buffered requests allocated {allocations} times"
        );
    }
}

#[test]
fn mixed_dispatch_keeps_order_and_error_indices_with_unknown_iterator_lengths() {
    for count in [3, 32, 1024] {
        for buffered_first in [false, true] {
            for fail in [false, true] {
                // Zero-length reads do not probe EOF in either dispatch phase.
                let mut buffers = vec![[]; count];
                let ops = buffers
                    .iter_mut()
                    .enumerate()
                    .map(|(index, buffer)| {
                        if (index % 8 == 0) == buffered_first {
                            ReadOp::into(&File, index as u64, buffer)
                        } else {
                            ReadOp::range(&File, index as u64, 0)
                        }
                    })
                    .filter(|_| true); // intentionally no exact lower size hint
                let complete = |offset| -> vfsi_core::OpResult<_> {
                    if fail && offset as usize == count - 1 {
                        Err(vfsi_core::OpError::failed(
                            std::io::Error::from_raw_os_error(libc::ENOENT),
                            None,
                        ))
                    } else {
                        Ok(offset)
                    }
                };
                let results = consume_ops(
                    ops,
                    0,
                    |_, offset, _| offset,
                    |_, offset, _| offset,
                    |requests, _| {
                        Ok(requests
                            .iter()
                            .map(|request| {
                                let offset = complete(*request.range_ref().unwrap())?;
                                Ok(OwnedReadResult {
                                    offset,
                                    data: Vec::new(),
                                    eof: false,
                                })
                            })
                            .collect())
                    },
                    |requests, _| {
                        Ok(requests
                            .iter()
                            .map(|offset| {
                                let offset = complete(*offset)?;
                                Ok(ReadIntoResult {
                                    offset,
                                    bytes_read: 0,
                                    eof: false,
                                })
                            })
                            .collect())
                    },
                );
                if fail {
                    let outcomes = results.unwrap();
                    assert!(outcomes[..count - 1].iter().all(|result| result.is_ok()));
                    let error = outcomes[count - 1].as_ref().unwrap_err();
                    assert_eq!(error.state(), vfsi_core::FailureState::Failed);
                    assert_eq!(error.cause().raw_os_error(), Some(libc::ENOENT));
                    let error =
                        vfsi_core::internal::collect_vec_result(Ok(outcomes), count).unwrap_err();
                    assert_eq!(error.index(), Some(count - 1));
                } else {
                    assert_eq!(
                        results
                            .unwrap()
                            .iter()
                            .map(|result| result.as_ref().unwrap().offset())
                            .collect::<Vec<_>>(),
                        (0..count as u64).collect::<Vec<_>>()
                    );
                }
            }
        }
    }
}

#[test]
fn singleton_preflight_and_backend_indices_do_not_replay_or_mutate() {
    let mut buffer = [9; 1];
    let error = consume_ops(
        [ReadOp::into(&File, 0, &mut buffer)],
        0,
        |_, _, _| (),
        |_, _, _| (),
        |_, _| panic!("budget failure must precede dispatch"),
        |_, _| panic!("budget failure must precede dispatch"),
    )
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::FileTooLarge);
    assert_eq!(buffer, [9]);
    let error = consume_ops::<File, (), ()>(
        [ReadOp::whole("/a")],
        0,
        |_, _, _| (),
        |_, _, _| (),
        |_, _| Err(std::io::Error::from_raw_os_error(5_i32)),
        |_, _| panic!("no buffered request"),
    )
    .unwrap()
    .remove(0)
    .unwrap_err();
    assert_eq!(error.cause().raw_os_error(), Some(libc::EIO));
    assert_eq!(vfsi_core::transport_kind(error.cause()), None);
    assert_eq!(error.state(), vfsi_core::FailureState::NotAttempted);
}

#[test]
fn range_batches_reuse_backend_result_storage() {
    let requests = [ReadRequest::range(7), ReadRequest::range(11)];
    let replies: Vec<_> = [7, 11]
        .into_iter()
        .map(|offset| {
            Ok(OwnedReadResult {
                offset,
                data: vec![offset as u8],
                eof: true,
            })
        })
        .collect();
    let storage = replies.as_ptr();
    let payloads: Vec<_> = replies
        .iter()
        .map(|reply| reply.as_ref().unwrap().data.as_ptr())
        .collect();
    let (result, allocations) = measured(|| {
        read_batch(
            &requests,
            2,
            |ranges, budget| {
                assert_eq!(ranges, [&7, &11]);
                assert_eq!(budget, 2);
                Ok(replies)
            },
            |_, _| panic!("range-only batches must not submit path reads"),
        )
        .unwrap()
    });
    assert_eq!(
        result.as_ptr(),
        storage,
        "range results should retain backend storage"
    );
    assert!(
        allocations <= 2,
        "range dispatcher allocated {allocations} times"
    );
    for ((reply, payload), offset) in result.iter().zip(payloads).zip([7, 11]) {
        let reply = reply.as_ref().unwrap();
        assert_eq!(reply.offset, offset);
        assert_eq!(reply.data, [offset as u8]);
        assert_eq!(reply.data.as_ptr(), payload);
        assert!(reply.eof);
    }
}

#[test]
fn singleton_reads_reject_progress_beyond_request_even_with_spare_budget() {
    for length in [0, 3] {
        for returned in [length, length + 1] {
            let mut buffer = vec![0; length];
            let buffered = consume_ops(
                [ReadOp::into(&File, 7, &mut buffer)],
                32,
                |_, _, _| (),
                |_, _, _| (),
                |_, _| panic!("no owned request"),
                |_, _| {
                    Ok(vec![Ok(ReadIntoResult {
                        offset: 7,
                        bytes_read: returned,
                        eof: false,
                    })])
                },
            );
            let owned = consume_ops::<File, (), ()>(
                [ReadOp::range(&File, 7, length)],
                32,
                |_, _, _| (),
                |_, _, _| (),
                |_, _| {
                    Ok(vec![Ok(OwnedReadResult {
                        offset: 7,
                        data: vec![0; returned],
                        eof: false,
                    })])
                },
                |_, _| panic!("no buffered request"),
            );
            for result in [buffered, owned] {
                if returned > length {
                    let error = result
                        .unwrap()
                        .remove(0)
                        .expect_err("oversized progress must be rejected");
                    assert!(vfsi_core::transport_kind(error.cause()).is_some());
                    assert_eq!(error.state(), vfsi_core::FailureState::Unknown);
                } else {
                    assert_eq!(result.unwrap()[0].as_ref().unwrap().bytes_read(), length);
                }
            }
        }
    }
    let whole = consume_ops::<File, (), ()>(
        [ReadOp::whole("/file")],
        32,
        |_, _, _| (),
        |_, _, _| (),
        |_, _| {
            Ok(vec![Ok(OwnedReadResult {
                offset: 0,
                data: vec![0; 4],
                eof: true,
            })])
        },
        |_, _| panic!("no buffered request"),
    )
    .unwrap();
    assert_eq!(whole[0].as_ref().unwrap().bytes_read(), 4);
}

#[test]
fn multi_reads_validate_each_request_and_keep_valid_siblings() {
    use vfsi_core::{IoProgress, OpError, OpResult};
    for mixed in [false, true] {
        for buffered_bad in [false, true] {
            for prefix in [false, true] {
                for (bad_offset, bad_count, eof) in [(99, 1, false), (7, 2, false), (7, 0, false)] {
                    if prefix && bad_count == 0 {
                        continue;
                    }
                    let mut first = [0; 1];
                    let mut second = [0; 1];
                    let ops = if mixed {
                        if buffered_bad {
                            vec![
                                ReadOp::range(&File, 11, 1),
                                ReadOp::into(&File, 7, &mut first),
                                ReadOp::whole("/empty"),
                            ]
                        } else {
                            vec![
                                ReadOp::into(&File, 11, &mut first),
                                ReadOp::whole("/empty"),
                                ReadOp::range(&File, 7, 1),
                            ]
                        }
                    } else if buffered_bad {
                        vec![
                            ReadOp::into(&File, 7, &mut first),
                            ReadOp::into(&File, 11, &mut second),
                        ]
                    } else {
                        vec![ReadOp::range(&File, 7, 1), ReadOp::range(&File, 11, 1)]
                    };
                    let result = consume_ops(
                        ops,
                        32,
                        |_, offset, length| (offset, length),
                        |_, offset, buffer| (offset, buffer),
                        |requests, _| {
                            Ok(requests
                                .iter()
                                .map(|request| -> OpResult<OwnedReadResult> {
                                    let Some(&(offset, _)) = request.range_ref() else {
                                        return Ok(OwnedReadResult {
                                            offset: 0,
                                            data: vec![],
                                            eof: true,
                                        });
                                    };
                                    if offset == 7 {
                                        let data = vec![0; bad_count];
                                        if prefix {
                                            return Err(OpError::failed(
                                                std::io::Error::from_raw_os_error(libc::EIO),
                                                Some(IoProgress::Read(ReadOutput::owned(
                                                    bad_offset, data, eof,
                                                ))),
                                            ));
                                        }
                                        Ok(OwnedReadResult {
                                            offset: bad_offset,
                                            data,
                                            eof,
                                        })
                                    } else {
                                        Ok(OwnedReadResult {
                                            offset,
                                            data: vec![42],
                                            eof: false,
                                        })
                                    }
                                })
                                .collect())
                        },
                        |requests, _| {
                            Ok(requests
                                .iter()
                                .map(|(offset, _)| {
                                    if *offset == 7 {
                                        if prefix {
                                            return Err(OpError::failed(
                                                std::io::Error::from_raw_os_error(libc::EIO),
                                                Some(IoProgress::Read(ReadOutput::buffered(
                                                    bad_offset, bad_count, eof,
                                                ))),
                                            ));
                                        }
                                        Ok(ReadIntoResult {
                                            offset: bad_offset,
                                            bytes_read: bad_count,
                                            eof,
                                        })
                                    } else {
                                        Ok(ReadIntoResult {
                                            offset: *offset,
                                            bytes_read: 1,
                                            eof: false,
                                        })
                                    }
                                })
                                .collect())
                        },
                    )
                    .unwrap();
                    let bad = if mixed {
                        if buffered_bad { 1 } else { 2 }
                    } else {
                        0
                    };
                    for (index, outcome) in result.iter().enumerate() {
                        if index == bad {
                            let error = outcome
                                .as_ref()
                                .expect_err("malformed input must be rejected");
                            assert!(vfsi_core::transport_kind(error.cause()).is_some());
                            assert!(
                                error.progress().is_none(),
                                "malformed prefix must not escape"
                            );
                        } else {
                            assert!(outcome.is_ok(), "valid sibling {index}: {outcome:?}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn mixed_read_discards_failed_prefix_after_charging_the_budget() {
    use vfsi_core::{FailureState, IoProgress, OpError};

    let mut buffer = [0; 3];
    let results = public_read_results(consume_ops(
        [
            ReadOp::whole("/config"),
            ReadOp::into(&File, 7, &mut buffer),
            ReadOp::range(&File, 11, 3),
        ],
        8,
        |_, offset, length| (offset, length),
        |_, offset, buffer| (offset, buffer),
        |requests, remaining| {
            assert_eq!(remaining, 6, "the failed read used two bytes of the budget");
            assert_eq!(requests.len(), 2);
            assert!(requests[0].range_ref().is_none());
            assert_eq!(requests[1].range_ref(), Some(&(11, 3)));
            Ok(vec![
                Ok(OwnedReadResult {
                    offset: 0,
                    data: b"ab".to_vec(),
                    eof: true,
                }),
                Ok(OwnedReadResult {
                    offset: 11,
                    data: b"c".to_vec(),
                    eof: false,
                }),
            ])
        },
        |requests, _| {
            let [(offset, buffer)] = requests else {
                panic!("expected a single buffered read");
            };
            buffer[..2].copy_from_slice(b"xy");
            Ok(vec![Err(OpError::unknown(
                std::io::Error::from_raw_os_error(libc::ETIMEDOUT),
                Some(IoProgress::Read(ReadOutput::buffered(*offset, 2, false))),
            ))])
        },
    ))
    .unwrap();

    assert_eq!(results[0].as_ref().unwrap().data(), Some(b"ab".as_slice()));
    let error = results[1].as_ref().unwrap_err();
    assert_eq!(error.state(), FailureState::Unknown);
    assert_eq!(error.cause().raw_os_error(), Some(libc::ETIMEDOUT));
    assert!(error.progress().is_none());
    let short = results[2].as_ref().unwrap();
    assert_eq!(short.data(), Some(b"c".as_slice()));
    assert!(!short.eof());
}

#[test]
fn multi_whole_reads_validate_start_and_completion_without_losing_error_prefixes() {
    use vfsi_core::{IoProgress, OpError};
    for (offset, eof, failure, valid) in [
        (1, true, false, false),
        (0, false, false, false),
        (0, false, true, true),
    ] {
        let results = consume_ops::<File, (), ()>(
            [ReadOp::whole("/a"), ReadOp::whole("/b")],
            32,
            |_, _, _| (),
            |_, _, _| (),
            |_, _| {
                let first = if failure {
                    Err(OpError::failed(
                        std::io::Error::from_raw_os_error(libc::EIO),
                        Some(IoProgress::Read(ReadOutput::owned(offset, vec![1], eof))),
                    ))
                } else {
                    Ok(OwnedReadResult {
                        offset,
                        data: vec![1],
                        eof,
                    })
                };
                Ok(vec![
                    first,
                    Ok(OwnedReadResult {
                        offset: 0,
                        data: vec![2],
                        eof: true,
                    }),
                ])
            },
            |_, _| panic!("no buffers"),
        )
        .unwrap();
        let error = results[0].as_ref().unwrap_err();
        assert_eq!(error.progress().is_some(), valid);
        assert_eq!(vfsi_core::transport_kind(error.cause()).is_some(), !valid);
        assert!(results[1].is_ok());
    }
}

#[test]
fn normalized_deep_paths_allocate_output_once_at_the_final_size() {
    let path = vec!["x".repeat(64); 64].join("/");
    let (normalized, allocations) = measured(|| vfsi_core::path::normalize_bytes(path.as_bytes()));
    assert_eq!(normalized, path.as_bytes());
    assert_eq!(allocations, 1, "only the final path should allocate");
    assert_eq!(
        normalized.capacity(),
        normalized.len(),
        "returned paths must not retain geometric growth slack"
    );
}

#[test]
fn simple_native_causes_and_moving_read_progress_do_not_allocate() {
    use vfsi_core::{IoProgress, OpError};
    let (causes, allocations) = measured(|| {
        [
            std::io::Error::from_raw_os_error(libc::ENOENT),
            std::io::Error::from(std::io::ErrorKind::Unsupported),
        ]
    });
    assert_eq!(allocations, 0);
    drop(causes);
    let bytes = vec![1, 2, 3];
    let pointer = bytes.as_ptr();
    let error = OpError::failed(
        std::io::Error::from_raw_os_error(libc::EIO),
        Some(IoProgress::Read(ReadOutput::owned(4, bytes, false))),
    );
    let ((_, _, progress), allocations) = measured(|| error.into_parts());
    assert_eq!(allocations, 0);
    let Some(IoProgress::Read(read)) = progress else {
        panic!("missing prefix")
    };
    assert_eq!(read.data().unwrap().as_ptr(), pointer);
}

#[test]
fn standard_simple_causes_singleton_moves_and_context_updates_avoid_boxing() {
    use vfsi_core::{StatusCode, internal::errors};
    let (causes, allocations) = measured(|| {
        [
            errors::from_status(StatusCode::Errno(libc::ENOENT as u32)),
            std::io::ErrorKind::Unsupported.into(),
        ]
    });
    assert_eq!(allocations, 0);
    let cause = causes.into_iter().next().unwrap();
    let (mut errors, allocations) = measured(|| errors::fanout(cause, 1));
    assert_eq!(allocations, 0);
    let (_, allocations) = measured(|| errors.next().unwrap());
    assert_eq!(allocations, 0);
    let error = errors::with_context(errors::from_status(StatusCode::Nfs(13)), "vread", "/file");
    let (_, allocations) = measured(|| errors::with_message(error, "detail"));
    assert_eq!(
        allocations, 0,
        "updating existing context must not rebox it"
    );
}

#[test]
fn standard_protocol_payloads_use_only_their_required_boxing() {
    use vfsi_core::{StatusCode, internal::errors};
    for status in [StatusCode::Nfs(13), StatusCode::Smb(0xc000_0022)] {
        let (cause, allocations) = measured(|| errors::from_status(status));
        assert!(
            allocations <= 2,
            "extra protocol-error storage: {allocations}"
        );
        assert_eq!(vfsi_core::native_status(&cause), Some(status));
    }
}

#[test]
fn owned_only_ranges_keep_compact_bounds_storage() {
    for count in [32, 128] {
        let (results, _, bytes) = allocation::measure(|| {
            consume_ops::<File, (u64, usize), ()>(
                (0..count).map(|_| ReadOp::range(&File, 7, 1)),
                count,
                |_, offset, length| (offset, length),
                |_, _, _| (),
                |requests, _| {
                    Ok(requests
                        .iter()
                        .map(|_| {
                            Ok(OwnedReadResult {
                                offset: 7,
                                data: Vec::new(),
                                eof: true,
                            })
                        })
                        .collect())
                },
                |_, _| panic!("no buffered requests"),
            )
            .unwrap()
        });
        let per_input = size_of::<ReadRequest<(u64, usize)>>()
            + size_of::<(u64, usize)>()
            + size_of::<OpResult<OwnedReadResult>>();
        assert!(
            bytes <= count * per_input,
            "{count} ranges allocated {bytes} bytes; compact staging bound {}",
            count * per_input
        );
        assert_eq!(results.len(), count);
        assert!(results.iter().all(|result| {
            result
                .as_ref()
                .is_ok_and(|read| read.bytes_read() == 0 && read.eof())
        }));
    }
}
