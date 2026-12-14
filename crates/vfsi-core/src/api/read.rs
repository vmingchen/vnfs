use super::support::FsReadResult as OwnedReadResult;
use crate::{FailureState, IoProgress, OpError, OpResult, VecResult};
use std::path::Path;

/// One consuming read operation. Construction performs no I/O or allocation.
/// Caller buffers are borrowed only until `Vfsi::vread` returns, including on errors.
#[must_use = "configuration and requests have no effect until used"]
pub struct ReadOp<'a, H: crate::api::FileHandle + 'a> {
    source: OpSource<'a, H>,
}
enum OpSource<'a, H: crate::api::FileHandle + 'a> {
    Whole(&'a Path),
    Range(&'a H, u64, usize),
    Into(&'a H, u64, &'a mut [u8]),
}

#[derive(Clone, Copy)]
pub(super) enum ReadBounds {
    Whole(usize),
    Range(u64, usize),
    Buffered(u64, usize),
}

impl ReadBounds {
    pub(super) fn run_len(self) -> usize {
        match self {
            Self::Whole(count) => count,
            Self::Range(..) | Self::Buffered(..) => 1,
        }
    }

    pub(super) fn requested_len(&self) -> usize {
        match self {
            Self::Whole(_) => 0,
            Self::Range(_, length) | Self::Buffered(_, length) => *length,
        }
    }

    pub(super) fn check_success(
        self,
        read: ReadOutput,
        remaining: &mut usize,
    ) -> OpResult<ReadOutput> {
        let (buffered, bounds, whole) = match self {
            Self::Whole(_) => (false, None, true),
            Self::Range(offset, length) => (false, Some((offset, length)), false),
            Self::Buffered(offset, length) => (true, Some((offset, length)), false),
        };
        checked_read(Ok(read), buffered, bounds, whole, remaining)
    }
}

impl<H: crate::api::FileHandle> std::fmt::Debug for ReadOp<'_, H> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.source {
            OpSource::Whole(path) => formatter.debug_tuple("ReadOp::whole").field(path).finish(),
            OpSource::Range(_, _, length) => formatter
                .debug_struct("ReadOp::range")
                .field("length", length)
                .finish_non_exhaustive(),
            OpSource::Into(_, _, buffer) => formatter
                .debug_struct("ReadOp::into")
                .field("length", &buffer.len())
                .finish_non_exhaustive(),
        }
    }
}
impl<'a, H: crate::api::FileHandle + 'a> From<&'a str> for ReadOp<'a, H> {
    fn from(path: &'a str) -> Self {
        Self::whole(path)
    }
}
impl<'a, H: crate::api::FileHandle + 'a> From<&'a Path> for ReadOp<'a, H> {
    fn from(path: &'a Path) -> Self {
        Self::whole(path)
    }
}
impl<'a, H: crate::api::FileHandle + 'a> ReadOp<'a, H> {
    /// Collect a complete file; fail instead of truncating at the byte budget.
    pub fn whole<P: AsRef<Path> + ?Sized>(path: &'a P) -> Self {
        Self {
            source: OpSource::Whole(path.as_ref()),
        }
    }
    /// Allocate a positional range. Short progress and EOF are reported explicitly.
    pub fn range(file: &'a H, offset: u64, length: usize) -> Self {
        Self {
            source: OpSource::Range(file, offset, length),
        }
    }
    /// Fill caller storage at an absolute offset, without changing the cursor.
    /// The request length is `buffer.len()`. The successful byte count
    /// identifies valid bytes. On error the buffer's contents are unspecified.
    pub fn into(file: &'a H, offset: u64, buffer: &'a mut [u8]) -> Self {
        Self {
            source: OpSource::Into(file, offset, buffer),
        }
    }

    pub(super) fn bounds(&self) -> ReadBounds {
        match &self.source {
            OpSource::Whole(_) => ReadBounds::Whole(1),
            OpSource::Range(_, offset, length) => ReadBounds::Range(*offset, *length),
            OpSource::Into(_, offset, buffer) => ReadBounds::Buffered(*offset, buffer.len()),
        }
    }

    /// Inspect a complete-file path from an external `Vfsi` implementation.
    pub fn whole_file_path(&self) -> Option<&'a Path> {
        match &self.source {
            OpSource::Whole(path) => Some(*path),
            _ => None,
        }
    }
    /// Inspect the handle, absolute offset, and length of an allocating range.
    pub fn range_parts(&self) -> Option<(&'a H, u64, usize)> {
        match &self.source {
            OpSource::Range(file, offset, length) => Some((*file, *offset, *length)),
            _ => None,
        }
    }
    /// Borrow the handle, absolute offset, and caller storage for direct dispatch.
    pub fn buffer_parts_mut(&mut self) -> Option<(&'a H, u64, &mut [u8])> {
        match &mut self.source {
            OpSource::Into(file, offset, buffer) => Some((*file, *offset, buffer)),
            _ => None,
        }
    }
}

/// Bytes, starting offset, and EOF status for a read.
/// Application-facing reads return this for successful inputs. The value does
/// not borrow caller storage.
#[derive(Clone, PartialEq, Eq)]
pub struct ReadOutput {
    offset: u64,
    eof: bool,
    payload: ReadPayload,
}
#[derive(Clone, PartialEq, Eq)]
enum ReadPayload {
    Owned(Vec<u8>),
    Buffered(usize),
}
impl std::fmt::Debug for ReadOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadOutput")
            .field("offset", &self.offset())
            .field("bytes_read", &self.bytes_read())
            .field("eof", &self.eof())
            .field("data", &self.data())
            .finish()
    }
}
impl ReadOutput {
    /// Owned contents. The byte count is derived, never independently supplied.
    pub fn owned(offset: u64, data: Vec<u8>, eof: bool) -> Self {
        Self {
            offset,
            eof,
            payload: ReadPayload::Owned(data),
        }
    }
    /// Progress in caller storage, for implementing Vfsi. The implementation
    /// must keep bytes_read within the corresponding destination length.
    pub const fn buffered(offset: u64, bytes_read: usize, eof: bool) -> Self {
        Self {
            offset,
            eof,
            payload: ReadPayload::Buffered(bytes_read),
        }
    }
    pub const fn offset(&self) -> u64 {
        self.offset
    }
    /// Number of valid bytes in owned data or caller-provided storage.
    pub const fn bytes_read(&self) -> usize {
        match &self.payload {
            ReadPayload::Owned(data) => data.len(),
            ReadPayload::Buffered(count) => *count,
        }
    }
    pub const fn eof(&self) -> bool {
        self.eof
    }
    pub fn data(&self) -> Option<&[u8]> {
        match &self.payload {
            ReadPayload::Owned(data) => Some(data.as_slice()),
            ReadPayload::Buffered(_) => None,
        }
    }
    pub fn into_data(self) -> Option<Vec<u8>> {
        match self.payload {
            ReadPayload::Owned(data) => Some(data),
            ReadPayload::Buffered(_) => None,
        }
    }
    pub const fn is_buffered(&self) -> bool {
        matches!(&self.payload, ReadPayload::Buffered(_))
    }
}

/// Fluent configuration must be retained; discarding a changed copy is diagnosed.
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// use vfsi_core::api::ReadOptions;
/// let options = ReadOptions::new();
/// options.with_max_total_bytes(std::num::NonZeroUsize::new(4096).unwrap());
/// ```
///
/// Aggregate logical byte budget, defaulting to the client's policy (16 MiB).
/// Range request lengths must fit even if EOF returns fewer bytes. Complete
/// files share the remaining returned-data budget and fail rather than truncate.
///
/// ```
/// use std::num::NonZeroUsize;
/// use vfsi_core::api::ReadOptions;
/// let inherited = ReadOptions::new();
/// let limited = inherited.with_max_total_bytes(NonZeroUsize::new(4096).unwrap());
/// assert_eq!(limited.max_total_bytes(), NonZeroUsize::new(4096));
/// assert_eq!(limited.max_total_bytes_or(8192), 4096);
/// assert_eq!(inherited.max_total_bytes(), None);
/// assert_eq!(inherited.max_total_bytes_or(8192), 8192);
/// ```
/// Overrides require an explicitly validated nonzero value.
///
/// ```compile_fail
/// use vfsi_core::api::ReadOptions;
/// ReadOptions::new().with_max_total_bytes(std::num::NonZeroUsize::new(0));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "configuration and requests have no effect until used"]
pub struct ReadOptions {
    max_total_bytes: Option<std::num::NonZeroUsize>,
}
impl ReadOptions {
    /// Inherit the client's aggregate read budget.
    pub const fn new() -> Self {
        Self {
            max_total_bytes: None,
        }
    }
    /// Override the aggregate budget for this call. New options inherit client policy.
    /// Only nonzero overrides are representable. Stream larger files instead
    /// of raising this when bounded memory is required.
    pub const fn with_max_total_bytes(mut self, bytes: std::num::NonZeroUsize) -> Self {
        self.max_total_bytes = Some(bytes);
        self
    }
    /// Return the configured override, not the effective client budget.
    /// `None` inherits the client's budget; it does not mean unlimited.
    pub const fn max_total_bytes(self) -> Option<std::num::NonZeroUsize> {
        self.max_total_bytes
    }
    /// Resolve an inherited aggregate budget against the client's default.
    pub fn max_total_bytes_or(self, default: usize) -> usize {
        self.max_total_bytes
            .map_or(default, std::num::NonZeroUsize::get)
    }
}

impl Default for ReadOptions {
    fn default() -> Self {
        Self::new()
    }
}
/// Discard native error data after read validation and budget accounting.
pub fn public_read_results(mut result: VecResult<ReadOutput>) -> VecResult<ReadOutput> {
    if let Ok(outcomes) = &mut result {
        for outcome in outcomes {
            if let Err(error) = outcome {
                error.discard_read_progress();
            }
        }
    }
    result
}

pub fn consume_ops<'a, H: crate::api::FileHandle + 'a, R, B>(
    ops: impl IntoIterator<Item = ReadOp<'a, H>>,
    budget: usize,
    range: impl Fn(&'a H, u64, usize) -> R,
    into: impl Fn(&'a H, u64, &'a mut [u8]) -> B,
    owned: impl FnOnce(&[ReadRequest<'a, R>], usize) -> VecResult<OwnedReadResult>,
    buffers: impl FnOnce(&mut [B], usize) -> VecResult<crate::api::ReadIntoResult>,
) -> VecResult<ReadOutput> {
    let mut ops = ops.into_iter();
    let Some(first) = ops.next() else {
        return Ok(Vec::new());
    };
    let second = ops.next();
    if second.is_none() {
        let (offset, length, whole) = match &first.source {
            OpSource::Whole(_) => (0, 0, true),
            OpSource::Range(_, offset, length) => (*offset, *length, false),
            OpSource::Into(_, offset, buffer) => (*offset, buffer.len(), false),
        };
        if length > budget {
            return Err(std::io::Error::from_raw_os_error(libc::EFBIG));
        }
        let mut remaining = budget;
        let request = match first.source {
            OpSource::Whole(path) => ReadRequest::whole_file(path),
            OpSource::Range(file, offset, length) => {
                ReadRequest::range(range(file, offset, length))
            }
            OpSource::Into(file, offset, buffer) => {
                return Ok(
                    read_phase(buffers(&mut [into(file, offset, buffer)], budget), 1)
                        .into_iter()
                        .map(|result| {
                            checked_read(
                                result.map(|read| {
                                    ReadOutput::buffered(read.offset, read.bytes_read, read.eof)
                                }),
                                true,
                                Some((offset, length)),
                                false,
                                &mut remaining,
                            )
                        })
                        .collect(),
                );
            }
        };
        return Ok(read_phase(owned(&[request], budget), 1)
            .into_iter()
            .map(|result| {
                checked_read(
                    result.map(|read| ReadOutput::owned(read.offset, read.data, read.eof)),
                    false,
                    (!whole).then_some((offset, length)),
                    whole,
                    &mut remaining,
                )
            })
            .collect());
    }
    let buffered_first = matches!(&first.source, OpSource::Into(..));
    let ops = std::iter::once(first).chain(second).chain(ops);
    // Bound speculative reservation for iterators with exaggerated size hints.
    let (lower, upper) = ops.size_hint();
    let capacity = upper
        .filter(|&upper| upper <= 1024)
        .unwrap_or(lower)
        .clamp(4, 1024);
    let mut owned_ops = Vec::with_capacity(if buffered_first { 0 } else { capacity });
    let mut owned_indices = Vec::new();
    let mut buffer_ops = Vec::with_capacity(if buffered_first { capacity } else { 0 });
    let mut buffer_indices = Vec::new();
    // Backend projections are opaque. Owned-only reads retain compact bounds.
    // Buffered-first batches reuse bounds storage as their final output: smaller
    // native slots cannot expand to ReadOutput in an in-place Vec collection.
    let mut compact_bounds = Vec::new();
    let mut expected: Vec<OpResult<ReadOutput>> = Vec::new();
    let mut mixed = false;
    let mut requested = 0usize;
    for (index, op) in ops.enumerate() {
        let bounds = match &op.source {
            OpSource::Whole(_) => None,
            OpSource::Range(_, offset, length) => Some((*offset, *length)),
            OpSource::Into(_, offset, buffer) => Some((*offset, buffer.len())),
        };
        let length = bounds.map_or(0, |(_, length)| length);
        if buffered_first {
            if let Some(bounds) = bounds {
                if expected.is_empty() {
                    expected.reserve(capacity);
                    expected.resize_with(index, || Ok(ReadOutput::buffered(0, 0, false)));
                }
                expected.push(Ok(ReadOutput::buffered(bounds.0, bounds.1, false)));
            } else if !expected.is_empty() {
                expected.push(Ok(ReadOutput::buffered(0, 0, false)));
            }
        } else if let Some(bounds) = bounds {
            if compact_bounds.is_empty() {
                compact_bounds.reserve(capacity);
                compact_bounds.resize(index, (0, 0));
            }
            compact_bounds.push(bounds);
        } else if !compact_bounds.is_empty() {
            compact_bounds.push((0, 0));
        }
        requested = requested
            .checked_add(length)
            .filter(|bytes| *bytes <= budget)
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EFBIG))?;
        match op.source {
            OpSource::Whole(path) => {
                if !mixed && !buffer_ops.is_empty() {
                    buffer_indices.extend(0..index);
                    mixed = true;
                }
                owned_ops.push(ReadRequest::whole_file(path));
                if mixed {
                    owned_indices.push(index);
                }
            }
            OpSource::Range(file, offset, length) => {
                if !mixed && !buffer_ops.is_empty() {
                    buffer_indices.extend(0..index);
                    mixed = true;
                }
                owned_ops.push(ReadRequest::range(range(file, offset, length)));
                if mixed {
                    owned_indices.push(index);
                }
            }
            OpSource::Into(file, offset, buffer) => {
                if !mixed && !owned_ops.is_empty() {
                    owned_indices.extend(0..index);
                    mixed = true;
                }
                buffer_ops.push(into(file, offset, buffer));
                if mixed {
                    buffer_indices.push(index);
                }
            }
        }
    }
    let buffer_count = buffer_ops.len();
    if buffer_count != 0 && !buffered_first {
        // Mixed owned-first cohorts need an output vector anyway. Promote
        // compact bounds before I/O, then fill their final slots directly.
        expected = std::mem::take(&mut compact_bounds)
            .into_iter()
            .map(|(offset, length)| Ok(ReadOutput::buffered(offset, length, false)))
            .collect();
    }
    let mut remaining = budget;
    if buffer_count != 0 {
        for (local, result) in read_phase(buffers(&mut buffer_ops, budget), buffer_count)
            .into_iter()
            .enumerate()
        {
            let index = if mixed { buffer_indices[local] } else { local };
            let bounds = expected[index].as_ref().expect("saved read bounds");
            let bounds = (bounds.offset(), bounds.bytes_read());
            expected[index] = checked_read(
                result.map(|read| ReadOutput::buffered(read.offset, read.bytes_read, read.eof)),
                true,
                Some(bounds),
                false,
                &mut remaining,
            );
        }
    }
    drop(buffer_ops);
    // An unsuccessful buffer phase must not discard known results or suppress
    // independent owned reads. Only confirmed data charges the shared budget.
    if owned_ops.is_empty() {
        return Ok(expected);
    }
    if buffer_count == 0 {
        return Ok(read_phase(owned(&owned_ops, remaining), owned_ops.len())
            .into_iter()
            .enumerate()
            .map(|(index, result)| {
                let whole = matches!(owned_ops[index].source, Source::Whole(_));
                let bounds = if whole {
                    None
                } else {
                    Some(compact_bounds[index])
                };
                checked_read(
                    result.map(|read| ReadOutput::owned(read.offset, read.data, read.eof)),
                    false,
                    bounds,
                    whole,
                    &mut remaining,
                )
            })
            .collect());
    }
    // The iterator borrows bounds from expected. Keep the mutable output update
    // in the same pass after reading that input's original bounds.
    for (local, result) in read_phase(owned(&owned_ops, remaining), owned_ops.len())
        .into_iter()
        .enumerate()
    {
        let index = owned_indices[local];
        let whole = matches!(owned_ops[local].source, Source::Whole(_));
        let bounds = if whole {
            None
        } else {
            let bounds = expected[index].as_ref().expect("saved read bounds");
            Some((bounds.offset(), bounds.bytes_read()))
        };
        expected[index] = checked_read(
            result.map(|read| ReadOutput::owned(read.offset, read.data, read.eof)),
            false,
            bounds,
            whole,
            &mut remaining,
        );
    }
    Ok(expected)
}

// After one phase has dispatched, a later phase's rejection belongs to its own
// NotAttempted slots. Never erase earlier completions with an outer error.
fn read_phase<T>(result: VecResult<T>, expected: usize) -> Vec<OpResult<T>> {
    match result {
        Ok(mut outcomes) if outcomes.len() <= expected => {
            outcomes.resize_with(expected, || {
                Err(OpError::unknown(
                    crate::internal::errors::invalid_reply("missing read outcome"),
                    None,
                ))
            });
            outcomes
        }
        Ok(_) => (0..expected)
            .map(|_| {
                Err(OpError::unknown(
                    crate::internal::errors::invalid_reply("too many read outcomes"),
                    None,
                ))
            })
            .collect(),
        Err(cause) => crate::internal::errors::fanout(cause, expected)
            .map(|cause| Err(OpError::not_attempted(cause)))
            .collect(),
    }
}

fn checked_read(
    result: OpResult<ReadOutput>,
    buffered: bool,
    expected: Option<(u64, usize)>,
    whole: bool,
    remaining: &mut usize,
) -> OpResult<ReadOutput> {
    let progress = match &result {
        Ok(read) => Some(read),
        Err(error) => match error.progress() {
            None => None,
            Some(IoProgress::Read(read)) if error.state() != FailureState::NotAttempted => {
                Some(read)
            }
            _ => {
                return Err(OpError::unknown(
                    crate::internal::errors::invalid_reply("invalid read failure progress"),
                    None,
                ));
            }
        },
    };
    if let Some(read) = progress {
        let valid = read.is_buffered() == buffered
            && read.bytes_read() <= *remaining
            && read
                .offset()
                .checked_add(read.bytes_read() as u64)
                .is_some()
            && expected.is_none_or(|(offset, length)| {
                read.offset() == offset
                    && read.bytes_read() <= length
                    && (length != 0 || !read.eof())
                    && (result.is_err() || length == 0 || read.bytes_read() != 0 || read.eof())
            })
            && (!whole || read.offset() == 0 && (result.is_err() || read.eof()));
        if !valid {
            return Err(OpError::unknown(
                crate::internal::errors::invalid_reply(
                    "invalid read offset, length, payload or byte budget",
                ),
                None,
            ));
        }
        *remaining -= read.bytes_read();
    }
    result
}

fn checked_owned(
    result: OpResult<OwnedReadResult>,
    whole: bool,
    remaining: &mut usize,
) -> OpResult<OwnedReadResult> {
    checked_read(
        result.map(|read| ReadOutput::owned(read.offset, read.data, read.eof)),
        false,
        None,
        whole,
        remaining,
    )
    .map(|read| {
        let offset = read.offset();
        let eof = read.eof();
        OwnedReadResult {
            offset,
            eof,
            data: read.into_data().expect("owned read result"),
        }
    })
}
/// Internal projection for the native owned-result batch path.
pub struct ReadRequest<'a, R> {
    pub(crate) source: Source<'a, R>,
}
pub(crate) enum Source<'a, R> {
    Whole(&'a Path),
    Range(R),
}
impl<'a, R> ReadRequest<'a, R> {
    /// Read a complete path within the aggregate budget, without manual OPEN/CLOSE.
    pub fn whole_file<P: AsRef<Path> + ?Sized>(path: &'a P) -> Self {
        Self {
            source: Source::Whole(path.as_ref()),
        }
    }
    /// Wrap a positional request, preserving short results and EOF.
    pub fn range(request: R) -> Self {
        Self {
            source: Source::Range(request),
        }
    }
    /// Borrow the backend-defined range request, or return `None` for a whole file.
    /// External [`crate::api::Vfsi`] implementations can use this together with
    /// a whole-file dispatch path without exposing handles.
    pub fn range_ref(&self) -> Option<&R> {
        match &self.source {
            Source::Range(request) => Some(request),
            _ => None,
        }
    }
}
impl<'a, R> From<R> for ReadRequest<'a, R> {
    fn from(request: R) -> Self {
        Self::range(request)
    }
}
pub fn read_batch<R>(
    requests: &[ReadRequest<'_, R>],
    budget: usize,
    read_ranges: impl FnOnce(&[&R], usize) -> VecResult<OwnedReadResult>,
    read_paths: impl FnOnce(&[&Path], usize) -> VecResult<Vec<u8>>,
) -> VecResult<OwnedReadResult> {
    if requests.is_empty() {
        return Ok(Vec::new());
    }
    let paths_first = matches!(requests[0].source, Source::Whole(_));
    let mut paths = Vec::with_capacity(if paths_first { requests.len() } else { 0 });
    let mut ranges = Vec::with_capacity(if paths_first { 0 } else { requests.len() });
    for r in requests {
        match &r.source {
            Source::Whole(path) => paths.push(*path),
            Source::Range(range) => ranges.push(range),
        }
    }
    // Keep index bookkeeping out of homogeneous hot loops altogether.
    // Only a mixed batch pays for a second pass and its exact-sized maps.
    let (mut path_indices, mut range_indices) = (Vec::new(), Vec::new());
    if !paths.is_empty() && !ranges.is_empty() {
        path_indices.reserve(paths.len());
        range_indices.reserve(ranges.len());
        for (i, request) in requests.iter().enumerate() {
            match request.source {
                Source::Whole(_) => path_indices.push(i),
                Source::Range(_) => range_indices.push(i),
            }
        }
    }
    let mut remaining = budget;
    let range_results: Vec<_> = if ranges.is_empty() {
        Vec::new()
    } else {
        read_phase(read_ranges(&ranges, budget), ranges.len())
            .into_iter()
            .map(|result| checked_owned(result, false, &mut remaining))
            .collect()
    };
    let path_results: Vec<_> = if paths.is_empty() {
        Vec::new()
    } else {
        read_phase(read_paths(&paths, remaining), paths.len())
            .into_iter()
            .map(|result| {
                checked_owned(
                    result.map(|data| OwnedReadResult {
                        offset: 0,
                        data,
                        eof: true,
                    }),
                    true,
                    &mut remaining,
                )
            })
            .collect()
    };
    if paths.is_empty() {
        return Ok(range_results);
    }
    if ranges.is_empty() {
        return Ok(path_results);
    }
    let mut output: Vec<Option<OpResult<OwnedReadResult>>> =
        (0..requests.len()).map(|_| None).collect();
    for (index, result) in range_indices.into_iter().zip(range_results) {
        output[index] = Some(result);
    }
    for (index, result) in path_indices.into_iter().zip(path_results) {
        output[index] = Some(result);
    }
    Ok(output
        .into_iter()
        .map(|slot| slot.expect("every owned read input assigned"))
        .collect())
}

#[cfg(test)]
mod option_layout_tests {
    use super::ReadOptions;
    use std::num::NonZeroUsize;
    #[test]
    fn read_options_are_one_word_and_keep_inheritance_distinct() {
        assert_eq!(
            std::mem::size_of::<ReadOptions>(),
            std::mem::size_of::<usize>()
        );
        let mut options = ReadOptions::new();
        assert_eq!(options.max_total_bytes_or(7), 7);
        for bytes in [1, 42, usize::MAX] {
            let limit = NonZeroUsize::new(bytes).unwrap();
            options = options.with_max_total_bytes(limit);
            assert_eq!(options.max_total_bytes(), Some(limit));
            assert_eq!(options.max_total_bytes_or(7), bytes);
        }
        options = ReadOptions::new();
        assert_eq!(options.max_total_bytes(), None);
        assert_eq!(options.max_total_bytes_or(7), 7);
        assert_eq!(
            options.max_total_bytes_or(0),
            0,
            "an inherited zero policy must not become unlimited"
        );
    }
}

#[cfg(test)]
mod compact_read_tests {
    use super::*;
    #[test]
    fn zero_length_ranges_do_not_establish_whole_file_eof() {
        let mut remaining = 0;
        for eof in [true, false] {
            let owned = ReadOutput::owned(0, Vec::new(), eof);
            let buffered = ReadOutput::buffered(0, 0, eof);
            assert_eq!(
                ReadBounds::Range(0, 0)
                    .check_success(owned, &mut remaining)
                    .is_err(),
                eof
            );
            assert_eq!(
                ReadBounds::Buffered(0, 0)
                    .check_success(buffered, &mut remaining)
                    .is_err(),
                eof
            );
        }
        ReadBounds::Whole(1)
            .check_success(ReadOutput::owned(0, Vec::new(), true), &mut remaining)
            .unwrap();
    }

    #[test]
    fn compact_read_results_preserve_owned_and_buffered_empty_progress() {
        if cfg!(target_pointer_width = "64") {
            assert_eq!(std::mem::size_of::<ReadOutput>(), 40);
        }
        let owned = ReadOutput::owned(7, Vec::new(), true);
        const BUFFERED: ReadOutput = ReadOutput::buffered(7, 0, true);
        assert_eq!(owned.bytes_read(), 0);
        assert_eq!(owned.offset(), BUFFERED.offset());
        assert_eq!(owned.eof(), BUFFERED.eof());
        assert_eq!(owned.data(), Some(b"".as_slice()));
        assert_eq!(BUFFERED.data(), None);
        assert_ne!(owned, BUFFERED);
        assert!(!owned.is_buffered());
        assert!(BUFFERED.is_buffered());
        assert_eq!(owned.clone().into_data(), Some(Vec::new()));
        assert_eq!(BUFFERED.clone().into_data(), None);
        let data = vec![1, 2, 3];
        let pointer = data.as_ptr();
        let result = ReadOutput::owned(9, data, false);
        assert_eq!(result.bytes_read(), 3);
        let extracted = result.into_data().unwrap();
        assert_eq!(extracted.as_ptr(), pointer);
        assert_eq!(
            ReadOutput::buffered(0, usize::MAX, false).bytes_read(),
            usize::MAX
        );
    }
}
