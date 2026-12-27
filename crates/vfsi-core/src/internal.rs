//! Unstable implementation contracts shared by VFSI backend crates.
//!
//! Nothing in this module is part of the application-facing API. Backends
//! use these types for shared request storage, independent per-input outcomes,
//! and explicit compatibility projections that select one error after execution.

pub use crate::write::WriteRequest;

use crate::IoResult;

/// Reserve one whole-file prefetch candidate in input order. A skipped
/// candidate leaves its budget available to subsequent files.
pub fn admit_prefetch(size: Option<u64>, per_file: usize, remaining: &mut usize) -> bool {
    let Some(n) = size.and_then(|n| usize::try_from(n).ok()) else {
        return false;
    };
    if n > per_file.min(*remaining) {
        return false;
    }
    *remaining -= n;
    true
}

/// A pathname and its observed metadata for comparing filesystem identities.
pub type ObservedObject<'a> = (&'a std::path::Path, &'a crate::Attrs);

/// Root operands before transfer dispatch. Mounted backends can use their
/// physical namespace view to reject paths that overlap through a mount.
pub struct TransferRoot<'a> {
    pub index: usize,
    pub source: &'a std::path::Path,
    pub destination: &'a std::path::Path,
    pub directory: bool,
    /// An existing destination entry is protected by exclusive creation.
    pub preserve_existing: bool,
}

/// Reserve owned read storage without aborting if the caller's configured
/// byte limit permits a request the allocator cannot satisfy.
pub fn reserve_read_buffer(length: usize) -> IoResult<Vec<u8>> {
    let mut data = Vec::new();
    data.try_reserve_exact(length)
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::OutOfMemory))?;
    Ok(data)
}

/// Allocate initialized storage for backends reading into a mutable slice.
pub fn zeroed_read_buffer(length: usize) -> IoResult<Vec<u8>> {
    let mut data = reserve_read_buffer(length)?;
    data.resize(length, 0);
    Ok(data)
}

/// Validate the shared access policy before routing a nonempty reopen batch.
pub fn reopen_flags(options: crate::api::OpenOptions) -> IoResult<i32> {
    if options.create() || options.create_new() || options.truncate() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    crate::open_flags_to_libc(options.flags())
}

/// Reject malformed open flags for the entire batch before routing or I/O.
/// The native flag translator remains the single source of flag semantics.
pub fn validate_open_requests(requests: &[crate::OpenOp]) -> IoResult<()> {
    for request in requests {
        crate::open_flags_to_libc(request.flags()).map_err(|error| {
            crate::internal::errors::with_context(error, "vopen", request.path())
        })?;
    }
    Ok(())
}

/// Validate update values before any I/O and normalize access/modify timestamps.
/// The returned values let backend conversion reuse the checked timestamps.
pub fn validate_setattrs<P>(op: &crate::SetAttrsOp<P>) -> IoResult<[Option<(i64, u32)>; 2]> {
    if op.requested_uid() == Some(u32::MAX) || op.requested_gid() == Some(u32::MAX) {
        return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
    }
    Ok([
        op.requested_accessed().map(system_time_parts).transpose()?,
        op.requested_modified().map(system_time_parts).transpose()?,
    ])
}

/// Normalize a timestamp to signed seconds and nonnegative nanoseconds.
pub fn system_time_parts(time: std::time::SystemTime) -> IoResult<(i64, u32)> {
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => Ok((
            i64::try_from(duration.as_secs())
                .map_err(|_| crate::internal::errors::from_errno(libc::EOVERFLOW))?,
            duration.subsec_nanos(),
        )),
        Err(error) => {
            let duration = error.duration();
            let nanos = duration.subsec_nanos();
            // Normalize in a wider signed type before narrowing. The magnitude
            // of i64::MIN is one greater than i64::MAX, but is still valid.
            let seconds = -i128::from(duration.as_secs()) - i128::from(nanos != 0);
            Ok((
                i64::try_from(seconds)
                    .map_err(|_| crate::internal::errors::from_errno(libc::EOVERFLOW))?,
                if nanos == 0 { 0 } else { 1_000_000_000 - nanos },
            ))
        }
    }
}
/// Legacy strict collection and cleanup for independent native results.
/// Canonical execution hooks return EachResult; this adapter deliberately
/// selects one error after execution and does not restore prefix semantics.
///
/// Entry `n` always corresponds to request `n`. The vector may be shorter
/// than `requested` when an ordered protocol stopped after a failure.
#[derive(Debug)]
pub struct ManyResults<T> {
    requested: usize,
    results: Vec<IoResult<T>>,
}

impl<T> ManyResults<T> {
    /// Construct ordered backend results.
    ///
    /// Backends may report a contiguous prefix. Invalid cardinality is kept
    /// so strict collection can report a structured contract error instead
    /// of panicking inside an application process.
    pub fn new(requested: usize, results: Vec<IoResult<T>>) -> Self {
        Self { requested, results }
    }

    pub fn all_success(values: Vec<T>) -> Self {
        let requested = values.len();
        Self::new(requested, values.into_iter().map(Ok).collect())
    }

    pub fn requested_len(&self) -> usize {
        self.requested
    }

    pub fn reported_len(&self) -> usize {
        self.results.len()
    }

    pub fn is_complete(&self) -> bool {
        self.results.len() == self.requested
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = &IoResult<T>> {
        self.results.iter()
    }

    pub fn into_results(self) -> Vec<IoResult<T>> {
        self.results
    }

    /// Apply the strict public policy: return every value or the first error.
    ///
    /// The vector position is authoritative and is attached to the returned
    /// error, regardless of any backend-local index it previously carried.
    pub fn try_collect(self) -> crate::VResult<Vec<T>> {
        let requested = self.requested;
        let reported = self.results.len();
        if reported > requested {
            return Err(result_count_error(reported, requested));
        }
        let mut values = Vec::with_capacity(reported);
        for (index, result) in self.results.into_iter().enumerate() {
            values.push(result.map_err(|error| crate::IndexedError::at(index, error))?);
        }
        if values.len() != requested {
            return Err(result_count_error(values.len(), requested));
        }
        Ok(values)
    }

    /// Apply the strict public policy while cleaning every successful value
    /// if any request failed or the result cardinality is invalid.
    ///
    /// Cleanup is best-effort and deliberately cannot replace the primary
    /// operation error. This is used by handle-producing vector operations,
    /// for which simply dropping `T` may not release a remote resource.
    pub fn try_collect_with_cleanup(
        self,
        expected: usize,
        mut cleanup: impl FnMut(usize, &T) -> IoResult<()>,
    ) -> crate::VResult<Vec<T>> {
        let declared = self.requested;
        let reported = self.results.len();
        let mut values = Vec::with_capacity(expected.min(reported));
        let mut first_error = None;

        for (index, result) in self.results.into_iter().enumerate() {
            match result {
                Ok(value) => values.push((index, value)),
                Err(error) if first_error.is_none() => {
                    first_error = Some(crate::IndexedError::at(index, error));
                }
                Err(_) => {}
            }
        }

        let primary = (declared != expected)
            .then(|| declared_count_error(declared, expected))
            .or_else(|| (reported > expected).then(|| result_count_error(reported, expected)))
            .or(first_error)
            .or_else(|| (reported != expected).then(|| result_count_error(reported, expected)));

        if let Some(error) = primary {
            for (index, value) in &values {
                let _ = cleanup(*index, value);
            }
            return Err(error);
        }
        Ok(values.into_iter().map(|(_, value)| value).collect())
    }
}

fn declared_count_error(declared: usize, expected: usize) -> crate::IndexedError {
    crate::IndexedError::unattributed(crate::internal::errors::invalid_reply(format!(
        "backend declared {declared} requests for {expected} inputs"
    )))
}

fn result_count_error(reported: usize, requested: usize) -> crate::IndexedError {
    crate::IndexedError::unattributed(crate::internal::errors::invalid_reply(format!(
        "backend reported {reported} results for {requested} requests"
    )))
}

impl<T> IntoIterator for ManyResults<T> {
    type Item = IoResult<T>;
    type IntoIter = std::vec::IntoIter<Self::Item>;

    fn into_iter(self) -> Self::IntoIter {
        self.results.into_iter()
    }
}

/// Deterministic fault injection used by backend contract and integration
/// tests. This module is absent from ordinary production builds.
#[cfg(feature = "test-faults")]
pub mod faults {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use crate::IoResult;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum OpenFaultPoint {
        BeforeDispatch {
            chunk: usize,
        },
        AfterReply {
            chunk: usize,
        },
        BeforeRegister {
            index: usize,
        },
        AfterRegister {
            index: usize,
        },
        BeforeCleanup {
            index: usize,
        },
        BeforeCloseDispatch {
            index: usize,
        },
        BeforeWriteChunk {
            chunk: usize,
        },
        AfterWriteChunk {
            chunk: usize,
        },
        AfterWriteReply {
            chunk: usize,
        },
        BeforeWriteCompound {
            first: usize,
        },
        AfterWriteCompoundReply {
            first: usize,
        },
        AfterReadlinkCompoundReply {
            first: usize,
        },
        AfterLookupChunkReply {
            first: usize,
        },
        BeforeReadDirCompound {
            children: bool,
            first: usize,
            count: usize,
        },
        AfterReadDirCompoundReply {
            children: bool,
            first: usize,
            count: usize,
        },
        BeforeSmbCopyRequest {
            copied: u64,
        },
        AfterSmbCopyReply {
            copied: u64,
        },
        BeforeCopyCleanup {
            destination: bool,
        },
        MalformedSmbCreateReply {
            index: usize,
        },
        BeforeGetattrDispatch,
        BeforeCopySourceAttrs,
        AfterCopySourceAttrs {
            index: usize,
        },
        AfterNoFollowCopySourceCheck {
            index: usize,
        },
        BeforeCopyCompound {
            first: usize,
        },
        AfterCopyCompoundReply {
            first: usize,
        },
        BeforeRenameCompound {
            first: usize,
        },
        AfterRenameCompoundReply {
            first: usize,
        },
        BeforeSetattrCompound {
            first: usize,
        },
        AfterSetattrCompoundReply {
            first: usize,
        },
        BeforeCreateCompound {
            first: usize,
        },
        AfterCreateCompoundReply {
            first: usize,
        },
        BeforeLinkCompound {
            first: usize,
        },
        AfterLinkCompoundReply {
            first: usize,
        },
        BeforeReadRepair {
            index: usize,
        },
        BeforeWriteRepair {
            index: usize,
        },
        BeforeReadChunk {
            chunk: usize,
        },
        BeforeSyncDispatch {
            index: usize,
        },
        AfterSyncReply {
            index: usize,
        },
        BeforeDirectoryPage {
            continuation: bool,
        },
        BeforeSizeQuery,
        BeforeSmbSetInfo {
            index: usize,
        },
        AfterSmbSetSize,
        BeforeFollowSymlink {
            index: usize,
        },
        BeforeSetPermissions {
            index: usize,
        },
        AfterSetPermissions {
            index: usize,
        },
        AfterNoFollowSetattrTypeCheck {
            index: usize,
        },
        BeforeRemoveCompound {
            first: usize,
        },
        AfterRemoveCompoundReply {
            first: usize,
        },
        BeforeRemoveType {
            index: usize,
        },
        BeforeRemoveChunk {
            first_name: Vec<u8>,
        },
        BeforeRemovePage {
            cookie: u64,
        },
        BeforeOpenChunk {
            chunk: usize,
        },
        AfterOpenChunkReply {
            chunk: usize,
        },
        BeforeOpenFinalize {
            index: usize,
        },
        AfterOpenReply {
            index: usize,
        },
        BeforeCloseItem {
            index: usize,
        },
        AfterCloseReply {
            index: usize,
        },
        BeforePathClose,
        BeforePathCloseBatch,
    }

    pub trait FaultInjector: Send + Sync {
        fn check(&self, point: &OpenFaultPoint) -> IoResult<()>;
    }

    /// An ordered, one-shot fault script. A configured fault fires only when
    /// its exact point is reached; tests can assert that no script entries
    /// remain afterward.
    #[derive(Debug)]
    pub struct FaultScript {
        remaining: Mutex<VecDeque<(OpenFaultPoint, std::io::Error)>>,
        visited: Mutex<Vec<OpenFaultPoint>>,
    }

    impl FaultScript {
        pub fn one(point: OpenFaultPoint, error: std::io::Error) -> Self {
            Self::new([(point, error)])
        }

        pub fn new(script: impl IntoIterator<Item = (OpenFaultPoint, std::io::Error)>) -> Self {
            Self {
                remaining: Mutex::new(script.into_iter().collect()),
                visited: Mutex::new(Vec::new()),
            }
        }

        pub fn is_consumed(&self) -> bool {
            self.remaining
                .lock()
                .expect("fault script poisoned")
                .is_empty()
        }

        pub fn remaining(&self) -> Vec<OpenFaultPoint> {
            self.remaining
                .lock()
                .expect("fault script poisoned")
                .iter()
                .map(|(point, _)| point.clone())
                .collect()
        }

        pub fn visited(&self) -> Vec<OpenFaultPoint> {
            self.visited.lock().expect("fault script poisoned").clone()
        }
    }

    impl FaultInjector for FaultScript {
        fn check(&self, point: &OpenFaultPoint) -> IoResult<()> {
            self.visited
                .lock()
                .expect("fault script poisoned")
                .push(point.clone());
            let mut remaining = self.remaining.lock().expect("fault script poisoned");
            if remaining
                .front()
                .is_some_and(|(expected, _)| expected == point)
            {
                return Err(remaining.pop_front().expect("front exists").1);
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod metadata_tests;

mod adb;
pub use adb::adb_layout;

mod budget;
pub use budget::TraversalBudget;

/// Lossy all-success convenience policy. This never schedules or retries I/O.
/// Error selection is by input position, not execution/completion order.
pub fn collect_vec_result<T>(
    results: crate::EachResult<T>,
    expected: usize,
) -> crate::VResult<Vec<T>> {
    collect_checked(results, expected, |_, value| Ok(value))
}

/// Extract a single outcome without collecting a second vector.
pub fn collect_one<T>(results: crate::EachResult<T>) -> crate::IoResult<T> {
    let mut results = results?;
    if results.len() != 1 {
        return Err(errors::invalid_reply("invalid vector outcome count"));
    }
    results
        .pop()
        .expect("one outcome")
        .map_err(crate::OpError::into_cause)
}

/// Check unit-valued replies with the same count and index rules as value batches.
pub(crate) fn collect_unit(results: crate::EachResult<()>, expected: usize) -> crate::VResult<()> {
    collect_vec_result(results, expected).map(drop)
}

pub(crate) fn collect_checked<T, U>(
    results: crate::EachResult<T>,
    expected: usize,
    mut validate: impl FnMut(usize, T) -> crate::IoResult<U>,
) -> crate::VResult<Vec<U>> {
    let results = results.map_err(crate::IndexedError::unattributed)?;
    if results.len() != expected {
        return Err(crate::IndexedError::unattributed(
            crate::internal::errors::invalid_reply("invalid vector outcome count"),
        ));
    }
    results
        .into_iter()
        .enumerate()
        .map(|(index, result)| {
            let value =
                result.map_err(|error| crate::IndexedError::at(index, error.into_cause()))?;
            validate(index, value).map_err(|error| crate::IndexedError::at(index, error))
        })
        .collect()
}

/// A missing row could shift ownership or permission to publish to a
/// different name. Discard a short vector before filling in unknown results.
pub fn ownership_slots<T>(
    mut result: crate::EachResult<T>,
    expected: usize,
) -> Vec<crate::OpResult<T>> {
    if let Ok(rows) = &mut result
        && rows.len() < expected
    {
        rows.clear();
    }
    vec_result_slots(result, expected)
}

/// Normalize an accepted subgroup to exactly one slot per input. Preserve known
/// slots, quarantine ambiguous excess output, and classify an outer rejection
/// as unattempted work. Whole-call structural rejection stays with the caller.
pub fn vec_result_slots<T>(
    result: crate::EachResult<T>,
    expected: usize,
) -> Vec<crate::OpResult<T>> {
    use crate::OpError;
    match result {
        Ok(mut results) if results.len() <= expected => {
            results.resize_with(expected, || {
                Err(OpError::unknown(
                    crate::internal::errors::invalid_reply("missing vector outcome"),
                    None,
                ))
            });
            results
        }
        Ok(_) => (0..expected)
            .map(|_| {
                Err(OpError::unknown(
                    crate::internal::errors::invalid_reply("excess vector outcomes"),
                    None,
                ))
            })
            .collect(),
        Err(cause) => errors::fanout(cause, expected)
            .map(|cause| Err(OpError::not_attempted(cause)))
            .collect(),
    }
}

/// Normalize synchronization outcomes and restore handles rejected before
/// dispatch. Rejections must be in input order with distinct original indices.
pub fn sync_result_slots(
    outcomes: crate::EachResult<()>,
    submitted: usize,
    rejected: Vec<(usize, crate::OpError)>,
    mut context: impl FnMut(usize, crate::OpError) -> crate::OpError,
) -> Vec<crate::OpResult<()>> {
    let results = vec_result_slots(outcomes, submitted);
    let results = results.into_iter().enumerate().map(|(index, result)| {
        result.map_err(|error| {
            let error = if error.progress().is_some() {
                crate::OpError::unknown(
                    errors::invalid_reply("synchronization cannot report I/O byte progress"),
                    None,
                )
            } else {
                error
            };
            context(index, error)
        })
    });
    merge_rejected(results, rejected)
}

/// Restore preflight errors in input order. Each rejection must identify a
/// distinct slot in the combined vector, in ascending order.
pub fn merge_rejected<T>(
    results: impl ExactSizeIterator<Item = crate::OpResult<T>>,
    rejected: Vec<(usize, crate::OpError)>,
) -> Vec<crate::OpResult<T>> {
    if rejected.is_empty() {
        return results.collect();
    }
    let total = results.len() + rejected.len();
    let mut rejected = rejected.into_iter().peekable();
    let mut results = results;
    (0..total)
        .map(|index| match rejected.next_if(|(slot, _)| *slot == index) {
            Some((_, error)) => Err(error),
            None => results.next().expect("one result per submitted input"),
        })
        .collect()
}

/// Check a confirmed read prefix before copying it or publishing progress.
/// A short prefix on failure need not have reached EOF.
pub fn valid_read_prefix(
    offset: crate::VfOffset,
    length: usize,
    read: &crate::api::ReadOutput,
) -> bool {
    !matches!(offset, crate::VfOffset::At(expected) if expected != read.offset())
        && read.bytes_read() <= length
        && (length != 0 || !read.eof())
        && read
            .offset()
            .checked_add(read.bytes_read() as u64)
            .is_some()
}

/// Only positioned writes have a known start when a backend reports partial failure.
pub fn valid_write_prefix(offset: crate::VfOffset, length: usize, written: usize) -> bool {
    written <= length
        && !matches!(offset, crate::VfOffset::At(start) if start.checked_add(written as u64).is_none())
}

/// Adapt a buffered descriptor batch to owned results. Failed allocations
/// are isolated before dispatch, so they do not suppress valid sibling reads.
pub fn read_with_owned_buffers(
    reads: &[crate::ReadOp],
    dispatch: impl FnOnce(
        &[crate::ReadOp],
        &mut [&mut [u8]],
    ) -> crate::EachResult<crate::ReadIntoResult>,
) -> crate::EachResult<crate::ReadOutput> {
    use crate::{IoProgress, OpError, ReadOutput, VfOffset};
    let mut storage = Vec::with_capacity(reads.len());
    let mut admitted = Vec::new();
    let mut rejected = Vec::new();
    for (index, read) in reads.iter().enumerate() {
        match zeroed_read_buffer(read.length) {
            Ok(buffer) => {
                if !rejected.is_empty() {
                    admitted.push(read.clone());
                }
                storage.push(buffer);
            }
            Err(cause) => {
                if rejected.is_empty() {
                    admitted.extend_from_slice(&reads[..index]);
                }
                rejected.push((index, OpError::not_attempted(cause)));
            }
        }
    }
    let requests = if rejected.is_empty() {
        reads
    } else {
        &admitted
    };
    let results = if requests.is_empty() {
        Vec::new()
    } else {
        let mut buffers: Vec<_> = storage.iter_mut().map(Vec::as_mut_slice).collect();
        match dispatch(requests, &mut buffers) {
            Err(error) if rejected.is_empty() => return Err(error),
            results => vec_result_slots(results, requests.len()),
        }
    };
    let mut owned = results.into_iter().zip(storage).zip(requests).map(
        |((result, mut data), request)| match result {
            Ok(read)
                if read.file == request.file
                    && read.bytes_read <= data.len()
                    && (request.length != 0 || !read.eof)
                    && (request.length == 0 || read.bytes_read != 0 || read.eof)
                    && read.offset.checked_add(read.bytes_read as u64).is_some()
                    && !matches!(request.offset, VfOffset::At(offset) if offset != read.offset) =>
            {
                data.truncate(read.bytes_read);
                Ok(ReadOutput {
                    file: read.file,
                    offset: read.offset,
                    data,
                    eof: read.eof,
                })
            }
            Ok(_) => Err(OpError::unknown(
                errors::invalid_reply("invalid buffered read file, offset, length or progress"),
                None,
            )),
            Err(error) => {
                let offset = match (request.offset, error.progress()) {
                    (VfOffset::At(offset), _) => offset,
                    (_, Some(IoProgress::Read(read))) => read.offset(),
                    _ => 0,
                };
                Err(own_read_error(error, offset, data))
            }
        },
    );
    if rejected.is_empty() {
        return Ok(owned.collect());
    }
    let mut rejected = rejected.into_iter().peekable();
    Ok((0..reads.len())
        .map(|index| {
            if rejected
                .peek()
                .is_some_and(|(position, _)| *position == index)
            {
                return Err(rejected.next().expect("matching rejected read").1);
            }
            owned.next().expect("one outcome per admitted read")
        })
        .collect())
}

/// Move a borrowed destination's confirmed prefix into an owned error.
pub fn own_read_error(error: crate::OpError, offset: u64, mut buffer: Vec<u8>) -> crate::OpError {
    use crate::{FailureState, IoProgress, OpError};
    let (cause, state, progress) = error.into_parts();
    let progress = match progress {
        Some(IoProgress::Read(prefix))
            if prefix.is_buffered()
                && valid_read_prefix(crate::VfOffset::At(offset), buffer.len(), &prefix) =>
        {
            buffer.truncate(prefix.bytes_read());
            Some(IoProgress::Read(crate::api::ReadOutput::owned(
                offset,
                buffer,
                prefix.eof(),
            )))
        }
        Some(_) => {
            return OpError::unknown(
                crate::internal::errors::invalid_reply("invalid read progress"),
                None,
            );
        }
        None => None,
    };
    match state {
        FailureState::NotAttempted => OpError::not_attempted(cause),
        FailureState::Failed => OpError::failed(cause, progress),
        FailureState::Unknown => OpError::unknown(cause, progress),
    }
}

/// Add an earlier acknowledged prefix without weakening completion knowledge.
/// Invalid callback progress cannot erase already validated bytes.
pub fn add_write_prefix(
    error: crate::OpError,
    confirmed: usize,
    requested: usize,
) -> crate::OpError {
    use crate::{FailureState, IoProgress, OpError};
    if confirmed > requested {
        return OpError::unknown(
            crate::internal::errors::invalid_reply("WRITE prefix exceeds source"),
            None,
        );
    }
    let (cause, state, progress) = error.into_parts();
    let additional = match progress {
        None => 0,
        Some(IoProgress::Write { bytes_written }) if bytes_written <= requested - confirmed => {
            bytes_written
        }
        _ => {
            return OpError::unknown(
                crate::internal::errors::invalid_reply("invalid WRITE repair progress"),
                (confirmed != 0).then_some(IoProgress::Write {
                    bytes_written: confirmed,
                }),
            );
        }
    };
    let total = confirmed + additional;
    let progress = (total != 0).then_some(IoProgress::Write {
        bytes_written: total,
    });
    match state {
        FailureState::Unknown => OpError::unknown(cause, progress),
        FailureState::Failed => OpError::failed(cause, progress),
        FailureState::NotAttempted if total != 0 => OpError::failed(cause, progress),
        FailureState::NotAttempted => OpError::not_attempted(cause),
    }
}

/// Preserve confirmed bytes after a destination may have changed during COPY.
/// The extent can exceed the machine-sized outcome count; in that case report
/// the largest representable confirmed prefix with the original cause.
pub fn add_copy_write_prefix(error: crate::OpError, confirmed: u64) -> crate::OpError {
    use crate::{FailureState, IoProgress, OpError};
    let (cause, state, progress) = error.into_parts();
    let confirmed = usize::try_from(confirmed).unwrap_or(usize::MAX);
    let additional = match progress {
        Some(IoProgress::Write { bytes_written }) => bytes_written,
        None => 0,
        Some(_) => {
            return OpError::unknown(
                errors::invalid_reply("invalid COPY progress"),
                (confirmed != 0).then_some(IoProgress::Write {
                    bytes_written: confirmed,
                }),
            );
        }
    };
    let bytes_written = confirmed.saturating_add(additional);
    let progress = (bytes_written != 0).then_some(IoProgress::Write { bytes_written });
    if state == FailureState::Unknown {
        OpError::unknown(cause, progress)
    } else {
        OpError::failed(cause, progress)
    }
}

#[cfg(test)]
#[test]
fn copy_prefix_overflow_preserves_native_cause_and_certainty() {
    use crate::{FailureState, IoProgress, OpError};
    let error = add_copy_write_prefix(
        OpError::failed(
            std::io::Error::from_raw_os_error(libc::ENOSPC),
            Some(IoProgress::Write { bytes_written: 4 }),
        ),
        u64::MAX,
    );
    assert_eq!(error.state(), FailureState::Failed);
    assert_eq!(error.cause().raw_os_error(), Some(libc::ENOSPC));
    assert_eq!(
        error.progress(),
        Some(&IoProgress::Write {
            bytes_written: usize::MAX
        })
    );
}

/// Index-free cause construction and adapter diagnostics. These implementation
/// seams are not an application-facing replacement for std::io::Error.
pub mod errors {
    pub use crate::error::standard::{
        append_message, fanout, file_too_large, from_errno, from_rpc, from_shared, from_status,
        invalid_reply, message, operation, path, share_in_place, shared_source,
        suppress_interrupted, to_errno, transport, with_context, with_message,
    };
    pub use crate::outcome::share_op_cause;
}

/// Check both names before a copy backend normalizes paths or opens a destination.
pub fn validate_copy_paths(pair: &crate::ExtentPair) -> crate::OpResult<()> {
    if crate::path::requires_directory(&pair.src_path)
        || crate::path::requires_directory(&pair.dst_path)
    {
        return Err(crate::OpError::not_attempted(errors::from_errno(
            libc::ENOTDIR,
        )));
    }
    Ok(())
}

/// Validate directory-only syntax against the type returned by GETATTR.
pub fn validate_attr_path(attr: &crate::VfAttrs) -> IoResult<()> {
    if attr.ftype != crate::VfType::Directory
        && attr
            .file
            .path()
            .is_some_and(crate::path::requires_directory)
    {
        return Err(errors::from_errno(libc::ENOTDIR));
    }
    Ok(())
}

#[test]
fn buffered_zero_length_eof_is_rejected_before_ownership_conversion() {
    use crate::{FileOperand, IoProgress, OpError, ReadOp};
    let requests = [ReadOp::at(FileOperand::from_fd(7), 0, 0)];
    let replies = read_with_owned_buffers(&requests, |_, _| {
        Ok(vec![Ok(crate::ReadIntoResult {
            file: requests[0].file.clone(),
            offset: 0,
            bytes_read: 0,
            eof: true,
        })])
    })
    .unwrap();
    assert!(replies[0].is_err());
    let progress = IoProgress::Read(crate::api::ReadOutput::buffered(0, 0, true));
    let error = own_read_error(
        OpError::failed(std::io::Error::other("failed"), Some(progress)),
        0,
        Vec::new(),
    );
    assert_eq!(error.state(), crate::FailureState::Unknown);
    assert!(error.progress().is_none());
}
