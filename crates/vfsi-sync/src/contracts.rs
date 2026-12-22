//! Native page/read contracts and validation of backend I/O replies.

use super::*;
use vfsi_core::IndexedError;

/// Backend-owned continuation state, shared with the portable paging adapter.
#[doc(hidden)]
pub type DirPageCursor = vfsi_core::api::internal::NativeDirectoryCursor;

/// Backend page plus optional child seeds aligned with its entries.
/// A seed starts a child's first page relative to its observed parent.
#[doc(hidden)]
pub type BackendDirectoryPage = (
    Vec<VfAttrs>,
    Option<DirPageCursor>,
    Vec<Option<DirPageCursor>>,
);

/// Owned application page and traversal-scoped anchored child seeds.
#[doc(hidden)]
pub type DirectoryPage = (
    crate::DirectoryListing,
    Option<DirPageCursor>,
    Vec<(std::path::PathBuf, DirPageCursor)>,
);

/// Resource limits for reading multiple complete files into memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadAllOptions {
    max_total_bytes: usize,
}

impl ReadAllOptions {
    pub const fn new() -> Self {
        Self {
            max_total_bytes: DEFAULT_READ_ALLV_MAX_TOTAL_BYTES,
        }
    }

    /// Set the maximum combined size of all returned buffers.
    pub const fn with_max_total_bytes(mut self, bytes: usize) -> Self {
        self.max_total_bytes = bytes;
        self
    }

    pub const fn max_total_bytes(self) -> usize {
        self.max_total_bytes
    }
}

impl Default for ReadAllOptions {
    fn default() -> Self {
        Self::new()
    }
}

fn contract_error(
    operation: &str,
    index: Option<usize>,
    detail: impl std::fmt::Display,
) -> IndexedError {
    let cause = vfsi_core::internal::errors::invalid_reply(format!(
        "{operation} backend contract violation: {detail}"
    ));
    match index {
        Some(index) => IndexedError::at(index, cause),
        None => IndexedError::unattributed(cause),
    }
}

pub(crate) fn take_single_result<T>(operation: &str, mut results: Vec<T>) -> IoResult<T> {
    if results.len() != 1 {
        return Err(contract_error(
            operation,
            None,
            format!("returned {} results for one request", results.len()),
        )
        .into_cause());
    }
    Ok(results.pop().expect("validated one result"))
}

pub(crate) fn validate_read_results(
    operation: &str,
    requests: &[ReadOp],
    results: &[ReadOutput],
) -> vfsi_core::VResult<()> {
    validate_reads(operation, requests, results, |r| {
        (&r.file, r.offset, r.data.len(), r.eof)
    })
}

pub(crate) fn validate_read_into_results(
    operation: &str,
    requests: &[ReadOp],
    results: &[ReadIntoResult],
) -> vfsi_core::VResult<()> {
    validate_reads(operation, requests, results, |r| {
        (&r.file, r.offset, r.bytes_read, r.eof)
    })
}

fn validate_count(operation: &str, requests: usize, results: usize) -> vfsi_core::VResult<()> {
    if results != requests {
        return Err(contract_error(
            operation,
            None,
            format!("returned {results} results for {requests} requests"),
        ));
    }
    Ok(())
}

fn validate_reads<T>(
    operation: &str,
    requests: &[ReadOp],
    results: &[T],
    fields: impl Fn(&T) -> (&FileOperand, u64, usize, bool),
) -> vfsi_core::VResult<()> {
    validate_count(operation, requests.len(), results.len())?;
    for (index, (request, result)) in requests.iter().zip(results).enumerate() {
        let (file, offset, bytes_read, eof) = fields(result);
        if file != &request.file {
            return Err(contract_error(
                operation,
                Some(index),
                "result file does not match request",
            ));
        }
        if bytes_read > request.length {
            return Err(contract_error(
                operation,
                Some(index),
                format!(
                    "returned {} bytes for a {}-byte read",
                    bytes_read, request.length
                ),
            ));
        }
        if let VfOffset::At(expected) = request.offset
            && offset != expected
        {
            return Err(contract_error(
                operation,
                Some(index),
                format!("result offset {offset} does not match {expected}"),
            ));
        }
        if offset.checked_add(bytes_read as u64).is_none() {
            return Err(contract_error(
                operation,
                Some(index),
                "read offset overflow",
            ));
        }
        if request.length == 0 && eof {
            return Err(contract_error(
                operation,
                Some(index),
                "zero-length read reported EOF",
            ));
        }
        if request.length != 0 && bytes_read == 0 && !eof {
            return Err(contract_error(
                operation,
                Some(index),
                "read made no progress without reporting EOF",
            ));
        }
    }
    Ok(())
}

pub(crate) fn validate_write_results(
    operation: &str,
    requests: &[WriteOp<&FileOperand, &[u8]>],
    results: &[WriteOutput],
) -> vfsi_core::VResult<()> {
    validate_count(operation, requests.len(), results.len())?;
    for (index, (request, result)) in requests.iter().zip(results).enumerate() {
        if result.file != *request.file() {
            return Err(contract_error(
                operation,
                Some(index),
                "result file does not match request",
            ));
        }
        if result.bytes_written > request.data().len() {
            return Err(contract_error(
                operation,
                Some(index),
                format!(
                    "reported {} bytes written for a {}-byte write",
                    result.bytes_written,
                    request.data().len()
                ),
            ));
        }
        if result
            .offset
            .checked_add(result.bytes_written as u64)
            .is_none()
        {
            return Err(contract_error(
                operation,
                Some(index),
                "write offset overflow",
            ));
        }
        if let VfOffset::At(expected) = request.offset()
            && result.offset != expected
        {
            return Err(contract_error(
                operation,
                Some(index),
                format!("result offset {} does not match {expected}", result.offset),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod contract_tests {
    use super::*;

    fn assert_contract_error(error: IndexedError, index: Option<usize>, detail: &str) {
        assert_eq!(
            vfsi_core::transport_kind(error.cause()),
            Some(vfsi_core::TransportKind::InvalidReply)
        );
        assert_eq!(error.index(), index);
        assert_eq!(vfsi_core::native_status(error.cause()), None);
        let message = error.to_string();
        assert!(message.contains("backend contract violation"), "{message}");
        assert!(message.contains(detail), "{message}");
    }

    fn request() -> ReadOp {
        ReadOp::at(FileOperand::from_path("/file"), 0, 1)
    }

    fn result() -> ReadOutput {
        ReadOutput {
            file: FileOperand::from_path("/file"),
            offset: 0,
            data: vec![1],
            eof: true,
        }
    }

    #[test]
    fn seek_checks_the_final_position_before_narrowing() {
        use crate::backend::helpers::checked_seek_offset;
        assert_eq!(checked_seek_offset(1 << 63, -1).unwrap(), i64::MAX);
        assert_eq!(checked_seek_offset(u64::MAX, i64::MIN).unwrap(), i64::MAX);
        assert_eq!(checked_seek_offset(1 << 63, i64::MIN).unwrap(), 0);
        assert_eq!(
            vfsi_core::internal::errors::to_errno(&checked_seek_offset(1 << 63, 0).unwrap_err()),
            libc::EOVERFLOW
        );
        assert_eq!(
            vfsi_core::internal::errors::to_errno(&checked_seek_offset(0, -1).unwrap_err()),
            libc::EINVAL
        );
    }

    #[test]
    fn completion_end_must_fit_in_the_offset_domain() {
        let file = FileOperand::from_fd(3);
        let reads = [ReadOp::at(file.clone(), u64::MAX, 1)];
        let writes: [WriteOp<&FileOperand, &[u8]>; 1] =
            [WriteOp::new(&file, VfOffset::At(u64::MAX), b"x")];
        for count in 0..=1 {
            let read = ReadIntoResult {
                file: file.clone(),
                offset: u64::MAX,
                bytes_read: count,
                eof: true,
            };
            let write = WriteOutput {
                file: file.clone(),
                offset: u64::MAX,
                bytes_written: count,
                stable: true,
            };
            for result in [
                validate_read_into_results("test", &reads, &[read]),
                validate_write_results("test", &writes, &[write]),
            ] {
                if count == 0 {
                    result.unwrap();
                } else {
                    assert_contract_error(result.unwrap_err(), Some(0), "offset overflow");
                }
            }
        }
    }

    #[test]
    fn zero_length_reads_cannot_establish_eof() {
        let requests = [ReadOp::at(FileOperand::from_path("/file"), 0, 0)];
        for eof in [false, true] {
            let owned = ReadOutput {
                data: Vec::new(),
                eof,
                ..result()
            };
            let buffered = ReadIntoResult {
                file: owned.file.clone(),
                offset: 0,
                bytes_read: 0,
                eof,
            };
            for outcome in [
                validate_read_results("test", &requests, &[owned]),
                validate_read_into_results("test", &requests, &[buffered]),
            ] {
                if eof {
                    assert_contract_error(outcome.unwrap_err(), Some(0), "zero-length read");
                } else {
                    outcome.unwrap();
                }
            }
        }
    }

    #[test]
    fn read_result_cardinality_is_checked_before_indexing() {
        let requests = [request(), request()];
        validate_read_results("test", &requests, &[result(), result()]).unwrap();
        validate_read_results("test", &[], &[]).unwrap();
        assert_contract_error(
            validate_read_results("test", &requests, &[result()]).unwrap_err(),
            None,
            "returned 1 results for 2 requests",
        );
        assert_contract_error(
            validate_read_results("test", &requests[..1], &[result(), result()]).unwrap_err(),
            None,
            "returned 2 results for 1 requests",
        );
    }

    #[test]
    fn read_result_identity_offset_progress_and_size_are_checked() {
        let request = request();
        validate_read_results("test", std::slice::from_ref(&request), &[result()]).unwrap();
        let larger = ReadOp::at(FileOperand::from_path("/file"), 0, 4);
        validate_read_results(
            "test",
            &[larger],
            &[ReadOutput {
                eof: false,
                ..result()
            }],
        )
        .unwrap();
        validate_read_results(
            "test",
            std::slice::from_ref(&request),
            &[ReadOutput {
                data: Vec::new(),
                eof: true,
                ..result()
            }],
        )
        .unwrap();
        for malformed in [
            ReadOutput {
                file: FileOperand::from_path("/other"),
                ..result()
            },
            ReadOutput {
                offset: 1,
                ..result()
            },
            ReadOutput {
                data: vec![1, 2],
                ..result()
            },
            ReadOutput {
                data: Vec::new(),
                eof: false,
                ..result()
            },
        ] {
            // Keep a valid prefix so attribution must identify the second
            // request rather than always returning request zero.
            assert_contract_error(
                validate_read_results(
                    "test",
                    &[request.clone(), request.clone()],
                    &[result(), malformed],
                )
                .unwrap_err(),
                Some(1),
                "test",
            );
        }
    }

    #[test]
    fn write_result_identity_offset_size_and_cardinality_are_checked() {
        let file = FileOperand::from_path("/file");
        let request: WriteOp<&FileOperand, &[u8]> = WriteOp::new(&file, VfOffset::At(0), b"x");
        let valid = WriteOutput {
            file: file.clone(),
            offset: 0,
            bytes_written: 1,
            stable: true,
        };
        validate_write_results("test", &[request], std::slice::from_ref(&valid)).unwrap();
        // Partial/zero progress is a valid backend result; vwrite_all_native owns
        // the policy for completing it or rejecting a no-progress loop.
        validate_write_results(
            "test",
            &[request],
            &[WriteOutput {
                bytes_written: 0,
                ..valid.clone()
            }],
        )
        .unwrap();
        validate_write_results("test", &[], &[]).unwrap();
        assert_contract_error(
            validate_write_results("test", &[request], &[]).unwrap_err(),
            None,
            "returned 0 results",
        );
        assert_contract_error(
            validate_write_results("test", &[request], &[valid.clone(), valid.clone()])
                .unwrap_err(),
            None,
            "returned 2 results",
        );
        for malformed in [
            WriteOutput {
                file: FileOperand::from_path("/other"),
                ..valid.clone()
            },
            WriteOutput {
                offset: 1,
                ..valid.clone()
            },
            WriteOutput {
                bytes_written: 2,
                ..valid.clone()
            },
        ] {
            assert_contract_error(
                validate_write_results("test", &[request, request], &[valid.clone(), malformed])
                    .unwrap_err(),
                Some(1),
                "test",
            );
        }
    }

    #[test]
    fn scalar_result_cardinality_is_checked_without_panicking() {
        assert_contract_error(
            IndexedError::unattributed(
                take_single_result::<u8>("readlink", Vec::new()).unwrap_err(),
            ),
            None,
            "readlink",
        );
        assert_contract_error(
            IndexedError::unattributed(take_single_result("readlink", vec![1u8, 2]).unwrap_err()),
            None,
            "readlink",
        );
        assert_eq!(take_single_result("readlink", vec![7u8]).unwrap(), 7);
    }
}

#[cfg(test)]
mod walk_depth_tests {
    use super::{DepthLimit, ListDirOptions};
    #[test]
    fn depth_limit_is_compact_and_finite_values_never_become_unlimited() {
        const UNLIMITED: DepthLimit = DepthLimit::unlimited();
        assert_eq!(std::mem::size_of::<DepthLimit>(), 2);
        assert_eq!(std::mem::size_of::<Option<DepthLimit>>(), 2);
        assert!(UNLIMITED.is_unlimited());
        for depth in (0..=200).chain([201, 255, 256, 500, 65533]) {
            let limit = DepthLimit::new(depth).unwrap();
            assert!(!limit.is_unlimited());
            assert_eq!(limit.get(), depth);
        }
        for depth in [65534, 65535, usize::MAX - 1, usize::MAX] {
            assert_eq!(DepthLimit::new(depth), None);
        }
        assert_ne!(None, DepthLimit::new(0));
        assert_ne!(None, Some(DepthLimit::unlimited()));
    }
    #[test]
    fn depth_limits_normalize_without_wrapping_and_keep_other_options() {
        const UNLIMITED: ListDirOptions = ListDirOptions::new()
            .with_recursive(true)
            .with_max_depth(DepthLimit::unlimited());
        assert_eq!(UNLIMITED.max_depth_or(Default::default()).get(), usize::MAX);
        for depth in 0..=200 {
            let options = ListDirOptions::new()
                .with_recursive(true)
                .with_max_depth(if depth == usize::MAX {
                    vfsi_core::api::DepthLimit::unlimited()
                } else {
                    vfsi_core::api::DepthLimit::new(depth).expect("finite depth")
                })
                .with_max_entries(7)
                .with_max_path_bytes(11)
                .with_truncate_at_max_depth(true);
            assert_eq!(options.max_depth_or(Default::default()).get(), depth);
            assert_eq!(
                options.max_entries_or(vfsi_core::api::DEFAULT_DIRECTORY_MAX_ENTRIES),
                7
            );
            assert_eq!(
                options.max_path_bytes_or(vfsi_core::api::DEFAULT_DIRECTORY_MAX_PATH_BYTES),
                11
            );
            assert!(options.truncate_at_max_depth());
        }
        for depth in [201, 254, 255, 256, 500, 65533, usize::MAX] {
            let options =
                ListDirOptions::new()
                    .with_recursive(true)
                    .with_max_depth(if depth == usize::MAX {
                        vfsi_core::api::DepthLimit::unlimited()
                    } else {
                        vfsi_core::api::DepthLimit::new(depth).expect("finite depth")
                    });
            assert_eq!(options.max_depth_or(Default::default()).get(), depth);
            assert_eq!(
                options
                    .with_max_depth(vfsi_core::api::DepthLimit::new(0).expect("finite depth"))
                    .max_depth_or(Default::default())
                    .get(),
                0
            );
            assert_eq!(
                options
                    .with_max_depth(vfsi_core::api::DepthLimit::new(200).expect("finite depth"))
                    .max_depth_or(Default::default())
                    .get(),
                200
            );
        }
        assert_eq!(
            ListDirOptions::unlimited()
                .with_recursive(true)
                .max_depth_or(Default::default())
                .get(),
            usize::MAX
        );
    }
}
