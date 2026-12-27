//! Data-only bridges leave creation, publication and metadata policy to callers.
use crate::files::{OpenFlags, OpenOp, ReadOp, ReadOptions, StreamChunk};
use crate::{IoResult, StreamCompletion, StreamOptions, Vfsi, VfsiExt};
use std::{io::Write, num::NonZeroUsize, path::Path};
use vfsi_core::IndexedError;

/// Stream a source into a caller-owned writer with bounded read storage.
///
/// Does not open/truncate the destination, copy metadata, flush it, or replay
/// failed writes. Useful when source I/O is direct NFS but destinations must
/// retain kernel-client semantics. The caller owns any partial output on error.
pub fn copy_to_writer(
    source: &impl Vfsi,
    path: impl AsRef<Path>,
    writer: &mut impl Write,
    options: StreamOptions,
) -> IoResult<u64> {
    let mut written = [0];
    copy_to_writers_ordered(
        source,
        &[path.as_ref()],
        std::slice::from_mut(writer),
        &mut written,
        options,
        "copy_to_writer",
    )
    .map_err(IndexedError::into_cause)?;
    Ok(written[0])
}

/// Copy to lazily opened, caller-defined destinations in bounded groups.
///
/// `open(index)` is called at most once per input, after readable data or
/// successful completion of an empty source. Up to 32 writers are retained.
/// `finish(index, writer)` receives each owned writer after its source group
/// succeeds, stopping at the first open or finish failure. Flush buffered
/// writers there if needed. Calls can interleave and
/// are not atomic. On failure unfinished writers are dropped, potentially
/// with partial output. Native fallback is safe only before the first open.
///
/// Both callbacks and returned errors use the original input indices.
pub fn copy_with_writers<W: Write>(
    source: &impl Vfsi,
    paths: &[impl AsRef<Path>],
    options: impl Into<WriterCopyOptions>,
    open: impl Fn(usize) -> IoResult<W>,
    mut finish: impl FnMut(usize, W) -> IoResult<()>,
) -> crate::VResult<Vec<u64>> {
    let options = options.into();
    let capacity = options.round_robin_bytes.map_or(32, |budget| {
        writer_capacity(
            options.stream,
            budget.get().min(source.limits().max_read_bytes()),
        )
    });
    let mut lengths = Vec::with_capacity(paths.len());
    for group in paths.chunks(capacity) {
        let base = lengths.len();
        let mut writers: Vec<_> = (base..base + group.len())
            .map(|index| LazyWriter {
                index,
                open: &open,
                writer: None,
            })
            .collect();
        let copied = copy_to_writers(source, group, &mut writers, options)
            .map_err(|e| e.map_index(|i| base + i))?;
        for writer in writers {
            let index = writer.index;
            let owned = match writer.writer {
                Some(writer) => writer,
                None => open(index).map_err(|e| IndexedError::at(index, e))?,
            };
            finish(index, owned).map_err(|e| IndexedError::at(index, e))?;
        }
        lengths.extend(copied);
    }
    Ok(lengths)
}

struct LazyWriter<'a, W, F> {
    index: usize,
    open: &'a F,
    writer: Option<W>,
}
impl<W: Write, F: Fn(usize) -> IoResult<W>> Write for LazyWriter<'_, W, F> {
    fn write(&mut self, data: &[u8]) -> IoResult<usize> {
        self.write_all(data)?;
        Ok(data.len())
    }
    fn write_all(&mut self, data: &[u8]) -> IoResult<()> {
        if self.writer.is_none() {
            self.writer = Some((self.open)(self.index)?);
        }
        self.writer.as_mut().unwrap().write_all(data)
    }
    fn flush(&mut self) -> IoResult<()> {
        self.writer.as_mut().map_or(Ok(()), Write::flush)
    }
}

/// Scheduling for [copy_to_writers]; ordered streaming is the default.
///
/// Existing [StreamOptions] values convert to ordered writer copies.
/// This helper-specific policy does not change [Vfsi::vstream_each].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[must_use = "configuration must be passed to copy_to_writers"]
pub struct WriterCopyOptions {
    stream: StreamOptions,
    round_robin_bytes: Option<NonZeroUsize>,
}

impl WriterCopyOptions {
    pub const fn new() -> Self {
        Self {
            stream: StreamOptions::new(),
            round_robin_bytes: None,
        }
    }

    /// Opt into interleaved reads and writes within bounded file cohorts.
    ///
    /// Each round reads one chunk per active file, then delivers those chunks
    /// in input order. An earlier file need not finish before a sibling advances.
    /// At most 32 sources are open at once. The aggregate requested read payload
    /// is bounded by this budget and the client's read limit; chunks shrink when
    /// necessary to fit. This is not a process-RSS or destination-storage limit.
    ///
    /// Errors can leave several writers partial, including on a failed read or
    /// close. Errors do not describe a completed prefix. No output is replayed.
    pub const fn with_round_robin(mut self, max_read_bytes: NonZeroUsize) -> Self {
        self.round_robin_bytes = Some(max_read_bytes);
        self
    }
}

impl From<StreamOptions> for WriterCopyOptions {
    fn from(stream: StreamOptions) -> Self {
        Self {
            stream,
            ..Self::new()
        }
    }
}

/// Stream corresponding source paths into caller-owned writers.
/// By default, uses one ordered vector stream, preserving existing delivery and
/// early-stop behavior. Opt-in round-robin copies batch continuation reads too,
/// allowing several outputs to advance before any one file finishes.
/// Does not create, truncate, flush, or publish destinations. Writers may already
/// contain partial output on any error; neither reads nor writes are replayed.
/// Returns bytes written for each input only after every stream completes.
/// Writers start at their current position; source offsets start at zero.
/// Backend read-ahead may occur before a writer fails, but no writes are replayed.
///
/// ```no_run
/// use vnfs::files::{StreamOptions, Vfsi};
/// use vnfs::helpers::copy_to_writers;
/// # fn example(fs: &impl Vfsi) -> vnfs::VResult<()> {
/// let mut writers = [Vec::new(), Vec::new()];
/// let sizes = copy_to_writers(fs, &["/first", "/second"], &mut writers,
///     StreamOptions::new())?;
/// # let _ = sizes;
/// # Ok(())
/// # }
/// ```
///
/// Opt into a 2 MiB aggregate read window without changing ordered streams:
///
/// ```no_run
/// use std::num::NonZeroUsize;
/// use vnfs::{Vfsi, helpers::{copy_to_writers, WriterCopyOptions}};
/// # fn example(fs: &impl Vfsi) -> vnfs::VResult<()> {
/// let mut writers = [Vec::new(), Vec::new()];
/// let options = WriterCopyOptions::new()
///     .with_round_robin(NonZeroUsize::new(2 * 1024 * 1024).unwrap());
/// copy_to_writers(fs, &["/first", "/second"], &mut writers, options)?;
/// # Ok(())
/// # }
/// ```
pub fn copy_to_writers<P: AsRef<Path>, W: Write>(
    source: &impl Vfsi,
    paths: &[P],
    writers: &mut [W],
    options: impl Into<WriterCopyOptions>,
) -> crate::VResult<Vec<u64>> {
    if paths.len() != writers.len() {
        return Err(IndexedError::unattributed(
            std::io::Error::from_raw_os_error(libc::EINVAL),
        ));
    }
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let options = options.into();
    if let Some(budget) = options.round_robin_bytes {
        return copy_to_writers_round_robin(source, paths, writers, options.stream, budget);
    }
    let mut written = vec![0u64; paths.len()];
    let paths: Vec<&Path> = paths.iter().map(AsRef::as_ref).collect();
    copy_to_writers_ordered(
        source,
        &paths,
        writers,
        &mut written,
        options.stream,
        "copy_to_writers",
    )?;
    Ok(written)
}

fn copy_to_writers_ordered<W: Write>(
    source: &impl Vfsi,
    paths: &[&Path],
    writers: &mut [W],
    written: &mut [u64],
    options: StreamOptions,
    operation: &'static str,
) -> crate::VResult<()> {
    let mut write_error = None;
    // stream_files_with_options checks indices and cardinality and stops delivery on Break.
    // Keep a writer failure ahead of any later source or cleanup error.
    let mut deliver = |index: usize, chunk: StreamChunk| {
        let StreamChunk { offset, data, .. } = chunk;
        let next = writer_chunk_end(written[index], offset, data.len(), options)
            .map_err(|error| IndexedError::at(index, error))?;
        if !data.is_empty() {
            write_chunk(&mut writers[index], data, index, paths[index], operation)?;
        }
        written[index] = next;
        Ok(())
    };
    let completion =
        source.vstream_with(paths, options, |index, chunk| match deliver(index, chunk) {
            Ok(()) => Ok(std::ops::ControlFlow::Continue(())),
            Err(error) => {
                write_error = Some(error);
                Ok(std::ops::ControlFlow::Break(()))
            }
        });
    if let Some(error) = write_error {
        return Err(error);
    }
    for (index, completion) in completion?.into_iter().enumerate() {
        if completion != StreamCompletion::Complete {
            return Err(IndexedError::at(
                index,
                vfsi_core::internal::errors::with_context(
                    vfsi_core::internal::errors::transport(
                        vfsi_core::TransportKind::Other,
                        "incomplete source stream",
                    ),
                    operation,
                    paths[index],
                ),
            ));
        }
    }
    Ok(())
}

fn writer_capacity(options: StreamOptions, budget: usize) -> usize {
    (budget / options.chunk_size()).clamp(1, 32)
}

// This engine uses the portable vector operations, so backend implementations
// keep their existing ordered stream/cancellation contracts.
fn copy_to_writers_round_robin<P: AsRef<Path>, W: Write>(
    source: &impl Vfsi,
    paths: &[P],
    writers: &mut [W],
    options: StreamOptions,
    budget: NonZeroUsize,
) -> crate::VResult<Vec<u64>> {
    let budget = budget.get().min(source.limits().max_read_bytes());
    let Some(budget) = NonZeroUsize::new(budget) else {
        return Err(IndexedError::unattributed(
            std::io::Error::from_raw_os_error(libc::EFBIG),
        ));
    };
    let chunk = options.chunk_size().min(budget.get());
    let capacity = writer_capacity(options, budget.get());
    let reads = ReadOptions::new().with_max_total_bytes(budget);
    let mut written = vec![0u64; paths.len()];

    for (cohort, paths) in paths.chunks(capacity).enumerate() {
        let base = cohort * capacity;
        let opens: Vec<_> = paths
            .iter()
            .map(|path| OpenOp::for_positioned_io(path.as_ref(), OpenFlags::READ))
            .collect();
        let mut files = source.vopen_ops(&opens).map_err(|error| {
            writer_stream_error(error, base, |i| (i < paths.len()).then_some(i))
        })?;
        let operation = (|| {
            let mut active: Vec<_> = (0..files.len()).collect();
            let mut pending = Vec::with_capacity(active.len());
            while !active.is_empty() {
                pending.clear();
                let requests = active
                    .iter()
                    .map(|&i| ReadOp::range(&files[i], written[base + i], chunk));
                let results = source.vread_ops(requests, reads).map_err(|error| {
                    writer_stream_error(error, base, |i| active.get(i).copied())
                })?;
                for (&local, result) in active.iter().zip(results) {
                    let index = base + local;
                    if result.offset() != written[index] {
                        return Err(IndexedError::at(
                            index,
                            vfsi_core::internal::errors::invalid_reply(
                                "invalid writer stream offset",
                            ),
                        ));
                    }
                    let data = result.data().ok_or_else(|| {
                        IndexedError::at(
                            index,
                            vfsi_core::internal::errors::invalid_reply(
                                "missing writer stream data",
                            ),
                        )
                    })?;
                    if data.len() > chunk || (data.is_empty() && !result.eof()) {
                        return Err(IndexedError::at(
                            index,
                            vfsi_core::internal::errors::invalid_reply(
                                "invalid writer stream progress",
                            ),
                        ));
                    }
                    let next = written[index]
                        .checked_add(data.len() as u64)
                        .ok_or_else(|| {
                            IndexedError::at(
                                index,
                                std::io::Error::from_raw_os_error(libc::EOVERFLOW),
                            )
                        })?;
                    if !data.is_empty() {
                        write_chunk(
                            &mut writers[index],
                            data,
                            index,
                            opens[local].path(),
                            "copy_to_writers",
                        )?;
                    }
                    written[index] = next;
                    if !result.eof() {
                        pending.push(local);
                    }
                }
                std::mem::swap(&mut active, &mut pending);
            }
            Ok(())
        })();
        // Always close the entire opened cohort, including after read/write
        // failures. Preserve the operation error when cleanup also fails.
        let count = files.len();
        let close = source
            .vclose(&mut files)
            .map_err(|error| writer_stream_error(error, base, |i| (i < count).then_some(i)));
        operation?;
        close?;
    }
    Ok(written)
}

fn writer_chunk_end(
    written: u64,
    offset: u64,
    length: usize,
    options: StreamOptions,
) -> IoResult<u64> {
    if offset != written || length > options.chunk_size() {
        return Err(vfsi_core::internal::errors::invalid_reply(
            "invalid writer stream offset or chunk length",
        ));
    }
    written
        .checked_add(length as u64)
        .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EOVERFLOW))
}

fn write_chunk(
    writer: &mut impl Write,
    data: &[u8],
    index: usize,
    path: &Path,
    operation: &'static str,
) -> crate::VResult<()> {
    writer.write_all(data).map_err(|error| {
        IndexedError::at(
            index,
            vfsi_core::internal::errors::with_context(error, operation, path),
        )
    })
}

fn writer_stream_error(
    error: IndexedError,
    base: usize,
    input_index: impl FnOnce(usize) -> Option<usize>,
) -> IndexedError {
    match error.index() {
        None => error,
        Some(index) => match input_index(index) {
            Some(index) => error.map_index(|_| base + index),
            None => IndexedError::unattributed(vfsi_core::internal::errors::invalid_reply(
                "invalid writer stream error index",
            )),
        },
    }
}
