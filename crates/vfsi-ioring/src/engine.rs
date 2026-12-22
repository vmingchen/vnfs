mod direct;
mod pool;
pub use pool::RegisteredPool;
mod registration;
use crate::{Options, Telemetry};
use std::{
    fs::File,
    io,
    mem::ManuallyDrop,
    os::windows::{fs::FileExt, io::AsRawHandle},
    sync::{Arc, atomic::Ordering::Relaxed},
};
use vfsi_core::{IoProgress, OpError, OpResult, api::SyncMode};
use vfsi_windows::{DescriptorIo, Read, ReadInto, Write};
use windows_sys::Win32::Storage::FileSystem::*;

#[derive(Clone, Copy)]
enum Kind {
    Read,
    Write,
    Flush(i32),
}

// The general planner owns final allocations or disjoint scratch ranges.
// Scoped transfers in direct.rs borrow buffers and drain before returning.
struct Job {
    file: Arc<File>,
    offset: u64,
    start: usize,
    size: usize,
    owned: Option<Vec<u8>>,
}
/// A single-owner ring. Every published buffer stays live until completion.
pub struct RingIo {
    handle: HIORING,
    extensions: crate::optional::Extensions,
    options: Options,
    stats: Telemetry,
    scratch: Vec<u8>,
    registered: registration::Tables,
    event: Option<std::os::windows::io::OwnedHandle>,
    #[cfg(test)]
    empty_pop: bool,
    #[cfg(test)]
    fail_pop: bool,
    #[cfg(test)]
    fail_wave: Option<u64>,
    #[cfg(test)]
    short: Option<u32>,
}
// SAFETY: The ring has no thread affinity, only &mut self submits work,
// and a failed drain retires it before control returns.
unsafe impl Send for RingIo {}
impl Drop for RingIo {
    fn drop(&mut self) {
        self.close()
    }
}
fn error(hr: i32) -> io::Error {
    if hr as u32 >> 16 == 0x8007 {
        io::Error::from_raw_os_error(hr & 0xffff)
    } else {
        io::Error::other(format!("I/O Ring HRESULT {hr:#x}"))
    }
}
impl RingIo {
    /// Create a descriptor executor with default limits. Use [Options::build_executor] for counters.
    pub fn new() -> io::Result<Self> {
        Self::build(Options::default()).map(|p| p.0)
    }
    pub(crate) fn build(options: Options) -> io::Result<(Self, Telemetry)> {
        let depth = options.depth.get();
        if depth > 4096 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut caps = std::mem::MaybeUninit::uninit();
        // SAFETY: A successful query initializes the complete capabilities record.
        let hr = unsafe { QueryIoRingCapabilities(caps.as_mut_ptr()) };
        if hr < 0 {
            return Err(error(hr));
        }
        // SAFETY: Checked the result of the synchronous query.
        let caps = unsafe { caps.assume_init() };
        let version = if caps.MaxVersion >= IORING_VERSION_3 {
            IORING_VERSION_3
        } else {
            IORING_VERSION_1
        };
        let mut handle = std::ptr::null_mut();
        // SAFETY: The output pointer is valid. Windows rounds queue sizes up.
        let hr = unsafe {
            CreateIoRing(
                version,
                IORING_CREATE_FLAGS {
                    Required: 0,
                    Advisory: 0,
                },
                depth,
                2 * depth,
                &mut handle,
            )
        };
        if hr < 0 {
            return Err(error(hr));
        }
        let stats = Telemetry::default();
        let ring = Self {
            handle,
            extensions: crate::optional::Extensions::load(handle),
            options,
            stats: stats.clone(),
            scratch: Vec::new(),
            registered: Default::default(),
            event: None,
            #[cfg(test)]
            empty_pop: false,
            #[cfg(test)]
            fail_pop: false,
            #[cfg(test)]
            fail_wave: None,
            #[cfg(test)]
            short: None,
        };
        // SAFETY: The newly constructed ring is live.
        if unsafe { IsIoRingOpSupported(handle, IORING_OP_READ) } == 0 {
            return Err(io::ErrorKind::Unsupported.into());
        }
        Ok((ring, stats))
    }
    fn close(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: Consume our unique handle once. Unconfirmed storage is retained.
            unsafe {
                CloseIoRing(std::mem::replace(&mut self.handle, std::ptr::null_mut()));
            }
        }
    }
    fn depth(&self) -> usize {
        self.options.depth.get() as usize
    }
    fn limit(&self) -> usize {
        self.options
            .bytes
            .get()
            .min(u32::MAX as usize)
            .min(isize::MAX as usize)
    }
    fn prepare_arena(&mut self, size: usize) {
        if self.scratch.capacity() < size {
            self.stats.0.scratch_growths.fetch_add(1, Relaxed);
            self.scratch.reserve_exact(size - self.scratch.len());
        }
        self.scratch.resize(size, 0);
    }
    // Only S_FALSE means empty. An infinite synchronous wait already
    // guarantees a completion, so even S_FALSE is unexpected after it.
    fn pop_completion(&mut self, mut waited: bool) -> Option<IORING_CQE> {
        let mut c = IORING_CQE {
            UserData: 0,
            ResultCode: 0,
            Information: 0,
        };
        loop {
            #[cfg(test)]
            if std::mem::take(&mut self.fail_pop) {
                return None;
            }
            let mut pop = || {
                // SAFETY: Exclusive access to the live ring and writable CQE.
                unsafe { PopIoRingCompletion(self.handle, &mut c) }
            };
            #[cfg(test)]
            let empty = std::mem::take(&mut self.empty_pop);
            #[cfg(not(test))]
            let empty = false;
            match if empty { 1 } else { pop() } {
                0 => return Some(c),
                1 if !waited => {
                    if let Some(event) = &self.event {
                        // SAFETY: The owned auto-reset event outlives this wait.
                        let status = unsafe {
                            windows_sys::Win32::System::Threading::WaitForSingleObject(
                                event.as_raw_handle(),
                                10,
                            )
                        };
                        if status == windows_sys::Win32::Foundation::WAIT_FAILED {
                            return None;
                        }
                    } else {
                        // Only a single pool entry can be outstanding without
                        // an event. The submission queue is empty at this point.
                        self.stats.0.enters.fetch_add(1, Relaxed);
                        // SAFETY: Exclusive, live ring. No new requests are built.
                        if unsafe { SubmitIoRing(self.handle, 1, u32::MAX, &mut 0) } != 0 {
                            return None;
                        }
                        waited = true;
                    }
                }
                _ => return None,
            }
        }
    }
    fn poison(&mut self) {
        self.stats.0.poisoned_executors.fetch_add(1, Relaxed);
        self.close();
    }
    fn wave(&mut self, kind: Kind, mut jobs: Vec<Job>) -> Vec<OpResult<Job>> {
        let n = jobs.len();
        if n == 0 {
            return Vec::new();
        }
        if self.handle.is_null() {
            return (0..n)
                .map(|_| Err(OpError::not_attempted(io::Error::other("retired I/O ring"))))
                .collect();
        }
        let bytes: usize = jobs.iter().map(|j| j.size).sum();
        // Check every address range before publishing any native pointer.
        let mut end = 0usize;
        for job in &jobs {
            if let Some(data) = &job.owned {
                assert_eq!(job.size, data.len());
            } else {
                assert_eq!(job.start, end);
                end = end.checked_add(job.size).expect("scratch range overflow");
                assert!(end <= self.scratch.len());
            }
        }
        assert!(n <= self.depth() && bytes <= self.limit());
        let mut results = vec![None; n];
        let arena = self.scratch.as_mut_ptr();
        for (i, job) in jobs.iter_mut().enumerate() {
            let file = IORING_HANDLE_REF {
                Kind: IORING_REF_RAW,
                Handle: IORING_HANDLE_REF_0 {
                    Handle: job.file.as_raw_handle(),
                },
            };
            let buf = IORING_BUFFER_REF {
                Kind: IORING_REF_RAW,
                Buffer: IORING_BUFFER_REF_0 {
                    Address: job
                        .owned
                        .as_mut()
                        .map_or_else(|| arena.wrapping_add(job.start), |v| v.as_mut_ptr())
                        .cast(),
                },
            };
            let len = job.size as u32;
            #[cfg(test)]
            let len = len.min(self.short.unwrap_or(u32::MAX));
            // SAFETY: Each job addresses a distinct initialized range and owns
            // a live handle. No entry is submitted until construction ends.
            let hr = unsafe {
                match kind {
                    Kind::Read => {
                        BuildIoRingReadFile(self.handle, file, buf, len, job.offset, i, 0)
                    }
                    Kind::Write => self.extensions.write.expect("write support checked")(
                        self.handle,
                        file,
                        buf,
                        len,
                        job.offset,
                        FILE_WRITE_FLAGS_NONE,
                        i,
                        0,
                    ),
                    Kind::Flush(mode) => self.extensions.flush.expect("flush support checked")(
                        self.handle,
                        file,
                        mode,
                        i,
                        0,
                    ),
                }
            };
            if hr < 0 {
                self.poison();
                return (0..n)
                    .map(|_| Err(OpError::not_attempted(error(hr))))
                    .collect();
            }
        }
        let using_arena = jobs.iter().any(|j| j.owned.is_none() && j.size != 0);
        let held = if using_arena {
            std::mem::take(&mut self.scratch)
        } else {
            Vec::new()
        };
        let retained = held.capacity() as u64
            + jobs
                .iter()
                .filter_map(|j| j.owned.as_ref())
                .map(|v| v.capacity() as u64)
                .sum::<u64>();
        let held = ManuallyDrop::new(held);
        let pending = ManuallyDrop::new(jobs);
        let mut submitted = 0;
        self.stats.0.enters.fetch_add(1, Relaxed);
        // SAFETY: Jobs remain owned by pending. INFINITE waits for the
        // full wave; no operation borrows a caller buffer.
        let hr = unsafe { SubmitIoRing(self.handle, n as u32, u32::MAX, &mut submitted) };
        self.stats.0.waves.fetch_add(1, Relaxed);
        self.stats.0.peak_bytes.fetch_max(bytes as u64, Relaxed);
        self.stats
            .0
            .submissions
            .fetch_add(submitted as u64, Relaxed);
        let mut valid = hr == 0 && submitted as usize == n;
        #[cfg(test)]
        if self.fail_wave == Some(self.stats.snapshot().waves) {
            valid = false
        }
        if valid {
            for _ in 0..n {
                let mut c = IORING_CQE {
                    UserData: 0,
                    ResultCode: 0,
                    Information: 0,
                };
                // SAFETY: Exclusive access and a valid output record.
                if unsafe { PopIoRingCompletion(self.handle, &mut c) } != 0 {
                    valid = false;
                    break;
                }
                self.stats.0.completions.fetch_add(1, Relaxed);
                match results.get_mut(c.UserData) {
                    Some(slot @ None) => *slot = Some((c.ResultCode, c.Information)),
                    _ => valid = false,
                }
            }
        }
        if !valid {
            // Never retry an ambiguous mutation or free a possibly live buffer.
            self.stats
                .0
                .retained_buffer_bytes
                .fetch_add(retained, Relaxed);
            self.stats
                .0
                .retained_descriptors
                .fetch_add(n as u64, Relaxed);
            self.poison();
            return (0..n)
                .map(|_| {
                    Err(OpError::unknown(
                        io::Error::other("unconfirmed I/O ring submission or completion"),
                        None,
                    ))
                })
                .collect();
        }
        if using_arena {
            self.scratch = ManuallyDrop::into_inner(held);
        }
        ManuallyDrop::into_inner(pending)
            .into_iter()
            .zip(results)
            .map(|(mut job, result)| {
                let (status, count) = result.expect("all completion indices verified");
                if matches!(kind, Kind::Read) && status as u32 == 0x80070026 {
                    job.size = 0;
                    return Ok(job);
                }
                if status < 0 {
                    return Err(OpError::failed(error(status), None));
                }
                if count > job.size {
                    return Err(OpError::unknown(io::ErrorKind::InvalidData.into(), None));
                }
                if matches!(kind, Kind::Write) && count < job.size {
                    self.stats.0.short_writes.fetch_add(1, Relaxed);
                }
                job.size = count;
                Ok(job)
            })
            .collect()
    }
}

fn valid_range(offset: u64, len: usize) -> bool {
    offset
        .checked_add(len as u64)
        .is_some_and(|end| end <= i64::MAX as u64)
}
fn with_prefix(e: OpError, read: vfsi_core::api::ReadOutput) -> OpError {
    let (cause, state, _) = e.into_parts();
    let progress = Some(IoProgress::Read(read));
    if state == vfsi_core::FailureState::Unknown {
        OpError::unknown(cause, progress)
    } else {
        OpError::failed(cause, progress)
    }
}
impl DescriptorIo for RingIo {
    fn closing(&mut self, file: &Arc<File>) {
        self.release_registered(file)
    }
    fn batch_depth(&self) -> Option<usize> {
        Some(self.depth())
    }
    fn check_write_admission(&self) -> io::Result<()> {
        if self.handle.is_null() {
            return Err(io::Error::other("retired I/O ring"));
        }
        Ok(())
    }
    fn read(&mut self, ops: Vec<Read>) -> Vec<io::Result<Vec<u8>>> {
        self.read_outcomes(ops)
            .into_iter()
            .map(|r| r.map_err(|e| e.into_parts().0))
            .collect()
    }
    fn read_outcomes(&mut self, mut ops: Vec<Read>) -> Vec<OpResult<Vec<u8>>> {
        let limit = self.limit();
        if self.options.cached_reads {
            self.stats.0.cache_misses.fetch_add(
                ops.iter()
                    .filter(|r| r.data.len() <= 65536 && !r.data.is_empty())
                    .count() as u64,
                Relaxed,
            );
        }
        if let Some(results) = self.direct_owned(&mut ops) {
            return ops
                .into_iter()
                .zip(results)
                .map(|(mut op, result)| {
                    result.map(|n| {
                        op.data.truncate(n);
                        op.data
                    })
                })
                .collect();
        }
        let direct = ops
            .iter()
            .try_fold(0usize, |n, r| n.checked_add(r.data.len()))
            .is_some_and(|n| n <= limit);
        if !direct {
            let mut borrowed: Vec<_> = ops
                .iter_mut()
                .map(|op| ReadInto {
                    file: op.file.clone(),
                    offset: op.offset,
                    data: &mut op.data,
                })
                .collect();
            let results = self.read_into(&mut borrowed);
            return ops
                .into_iter()
                .zip(results)
                .map(|(mut op, result)| match result {
                    Ok(n) => {
                        op.data.truncate(n);
                        Ok(op.data)
                    }
                    Err(e) => {
                        let Some(IoProgress::Read(prefix)) = e.progress() else {
                            return Err(e);
                        };
                        op.data.truncate(prefix.bytes_read());
                        Err(with_prefix(
                            e,
                            vfsi_core::api::ReadOutput::owned(op.offset, op.data, false),
                        ))
                    }
                })
                .collect();
        }
        let mut out: Vec<_> = ops.iter().map(|_| Ok(Vec::new())).collect();
        for (batch, slots) in ops
            .chunks_mut(self.depth())
            .zip(out.chunks_mut(self.depth()))
        {
            let mut indices = Vec::new();
            let mut jobs = Vec::new();
            for (i, op) in batch.iter_mut().enumerate() {
                if op.data.is_empty() {
                    continue;
                }
                if !valid_range(op.offset, op.data.len()) {
                    slots[i] = Err(OpError::not_attempted(io::ErrorKind::InvalidInput.into()));
                    continue;
                }
                indices.push(i);
                jobs.push(Job {
                    file: op.file.clone(),
                    offset: op.offset,
                    start: 0,
                    size: op.data.len(),
                    owned: Some(std::mem::take(&mut op.data)),
                });
            }
            for (i, result) in indices.into_iter().zip(self.wave(Kind::Read, jobs)) {
                slots[i] = result.map(|job| {
                    let mut data = job.owned.unwrap();
                    data.truncate(job.size);
                    data
                })
            }
        }
        out
    }
    fn read_into(&mut self, ops: &mut [ReadInto<'_>]) -> Vec<OpResult<usize>> {
        if let Some(results) = self.direct_reads(ops) {
            return results;
        }
        let mut out: Vec<_> = ops.iter().map(|_| Ok(0usize)).collect();
        let mut pending = std::collections::VecDeque::new();
        for (i, op) in ops.iter().enumerate() {
            if !valid_range(op.offset, op.data.len()) {
                out[i] = Err(OpError::not_attempted(io::ErrorKind::InvalidInput.into()));
            } else if !op.data.is_empty() {
                pending.push_back(i)
            }
        }
        while !pending.is_empty() {
            let mut bytes = 0;
            let mut jobs = Vec::new();
            let mut slots = Vec::new();
            while bytes < self.limit() && jobs.len() < self.depth() {
                let Some(i) = pending.pop_front() else { break };
                let op = &ops[i];
                let done = *out[i].as_ref().unwrap();
                let size = (op.data.len() - done).min(self.limit() - bytes);
                jobs.push(Job {
                    file: op.file.clone(),
                    offset: op.offset + done as u64,
                    start: bytes,
                    size,
                    owned: None,
                });
                bytes += size;
                slots.push((i, done, size));
                if done + size < op.data.len() {
                    break;
                }
            }
            self.prepare_arena(bytes);
            for ((i, done, size), result) in slots.into_iter().zip(self.wave(Kind::Read, jobs)) {
                let op = &mut ops[i];
                out[i] = match result {
                    Err(e) if done != 0 => Err(with_prefix(
                        e,
                        vfsi_core::api::ReadOutput::buffered(op.offset, done, false),
                    )),
                    Err(e) => Err(e),
                    Ok(job) => {
                        let end = done + job.size;
                        op.data[done..end]
                            .copy_from_slice(&self.scratch[job.start..job.start + job.size]);
                        self.stats
                            .0
                            .copied_read_bytes
                            .fetch_add(job.size as u64, Relaxed);
                        if job.size == size && end < op.data.len() {
                            pending.push_front(i)
                        }
                        Ok(end)
                    }
                };
            }
        }
        out
    }
    fn sync(&mut self, files: &[Arc<File>], mode: SyncMode) -> Vec<OpResult<()>> {
        if self.extensions.flush.is_none() && !self.handle.is_null() {
            return vfsi_windows::WindowsIo.sync(files, mode);
        }
        let kind = Kind::Flush(match mode {
            SyncMode::Data => FILE_FLUSH_DATA,
            _ => FILE_FLUSH_DEFAULT,
        });
        let mut results = Vec::with_capacity(files.len());
        for batch in files.chunks(self.depth()) {
            let jobs = batch
                .iter()
                .map(|f| Job {
                    file: f.clone(),
                    offset: 0,
                    start: 0,
                    size: 0,
                    owned: None,
                })
                .collect();
            results.extend(self.wave(kind, jobs).into_iter().map(|r| r.map(drop)));
        }
        results
    }
    fn write(&mut self, ops: &[Write<'_>]) -> Vec<OpResult<usize>> {
        use std::collections::VecDeque;
        if let Some(results) = self.direct_writes(ops) {
            return results;
        }
        let mut out: Vec<OpResult<usize>> = ops.iter().map(|_| Ok(0)).collect();
        let mut pending = VecDeque::new();
        for (i, op) in ops.iter().enumerate() {
            if op.data.is_empty() {
                continue;
            }
            if let Err(e) = self.check_write_admission() {
                out[i] = Err(OpError::not_attempted(e));
            } else if op
                .offset
                .checked_add(op.data.len() as u64)
                .is_none_or(|n| n > i64::MAX as u64)
            {
                out[i] = Err(OpError::not_attempted(io::ErrorKind::InvalidInput.into()));
            } else if self.options.syscall_writes || self.extensions.write.is_none() {
                self.stats.0.syscall_writes.fetch_add(1, Relaxed);
                out[i] = op
                    .file
                    .seek_write(op.data, op.offset)
                    .map_err(|e| OpError::failed(e, None));
            } else {
                pending.push_back(i)
            }
        }
        // Each logical input appears at most once per wave. Resume only
        // confirmed short transfers, ahead of the still untouched suffix.
        let mut retry = Vec::new();
        while !pending.is_empty() {
            let mut remaining = self.limit();
            let mut jobs: Vec<Job> = Vec::new();
            let mut groups: Vec<Vec<(usize, usize)>> = Vec::new();
            for _ in 0..self.depth() {
                if remaining == 0 {
                    break;
                }
                let Some(i) = pending.pop_front() else { break };
                let op = &ops[i];
                let done = *out[i].as_ref().unwrap();
                let size = remaining.min(op.data.len() - done);
                let offset = op.offset + done as u64;
                if !jobs.last().is_some_and(|job| {
                    Arc::ptr_eq(&job.file, &op.file) && job.offset + job.size as u64 == offset
                }) {
                    jobs.push(Job {
                        file: op.file.clone(),
                        offset,
                        start: self.limit() - remaining,
                        size: 0,
                        owned: None,
                    });
                    groups.push(Vec::new());
                }
                jobs.last_mut().unwrap().size += size;
                groups.last_mut().unwrap().push((i, size));
                remaining -= size;
            }
            self.prepare_arena(self.limit() - remaining);
            let mut pos = 0;
            for &(i, size) in groups.iter().flatten() {
                let done = *out[i].as_ref().unwrap();
                self.scratch[pos..pos + size].copy_from_slice(&ops[i].data[done..done + size]);
                pos += size;
            }
            for (group, result) in groups.into_iter().zip(self.wave(Kind::Write, jobs)) {
                let (mut bytes, error) = match result {
                    Ok(job) => {
                        let n = job.size;
                        (
                            n,
                            (n == 0)
                                .then(|| OpError::failed(io::ErrorKind::WriteZero.into(), None)),
                        )
                    }
                    Err(e) => (0, Some(e)),
                };
                if let Some(error) = error {
                    let (cause, state, _) = error.into_parts();
                    let causes = vfsi_core::internal::errors::fanout(cause, group.len());
                    for ((i, _), cause) in group.into_iter().zip(causes) {
                        let prefix = *out[i].as_ref().unwrap();
                        let progress = (prefix != 0).then_some(IoProgress::Write {
                            bytes_written: prefix,
                        });
                        out[i] = Err(match state {
                            vfsi_core::FailureState::Unknown => OpError::unknown(cause, progress),
                            vfsi_core::FailureState::NotAttempted if prefix == 0 => {
                                OpError::not_attempted(cause)
                            }
                            _ => OpError::failed(cause, progress),
                        });
                    }
                    continue;
                }
                for (i, size) in group {
                    let done = out[i].as_mut().unwrap();
                    *done += bytes.min(size);
                    bytes = bytes.saturating_sub(size);
                    if *done < ops[i].data.len() {
                        retry.push(i)
                    }
                }
            }
            for i in retry.drain(..).rev() {
                pending.push_front(i)
            }
        }
        out
    }
}

#[cfg(test)]
mod tests;
