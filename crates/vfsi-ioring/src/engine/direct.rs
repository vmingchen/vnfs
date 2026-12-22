//! Scoped submission for independent transfers. No kernel pointer escapes
//! the dynamic extent of run(), including on an early error or unwind.
use super::*;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use windows_sys::Win32::System::Threading::CreateEventW;

enum Batch<'a, 'b> {
    Read(&'a mut [ReadInto<'b>]),
    Owned(&'a mut [Read]),
    Write(&'a [Write<'b>]),
    Pool(&'a [(Arc<File>, u64)], bool),
}

// A queued but unsubmitted entry must also be abandoned on unwind.
// Keep the ring exclusively borrowed until every published entry is reaped.
struct Flight<'a> {
    ring: &'a mut RingIo,
    pending: usize,
    queued: bool,
    waited: bool,
    reaped: u64,
}
impl Flight<'_> {
    fn pop(&mut self) -> Option<IORING_CQE> {
        if let Some(c) = self.ring.pop_completion(self.waited) {
            self.pending -= 1;
            self.reaped += 1;
            return Some(c);
        }
        // A broken CQ must not release a buffer still in kernel use.
        // For asynchronous waves, wait for every outstanding entry without
        // popping it. Never publish a partially built wave during recovery.
        if !self.waited {
            let mut submitted = 0;
            if self.queued {
                // A wait-only submission would publish incomplete work.
                std::process::abort()
            }
            self.ring.stats.0.enters.fetch_add(1, Relaxed);
            // SAFETY: An empty SQ and exclusive access allow a wait-only submit.
            if unsafe {
                SubmitIoRing(
                    self.ring.handle,
                    self.pending as u32,
                    u32::MAX,
                    &mut submitted,
                )
            } != 0
            {
                // Returning or unwinding would permit use-after-free.
                std::process::abort()
            }
        }
        self.pending = 0;
        self.ring.poison();
        None
    }
}
impl Drop for Flight<'_> {
    fn drop(&mut self) {
        let failed = self.queued || self.pending != 0;
        while self.pending != 0 {
            self.pop();
        }
        if failed && !self.ring.handle.is_null() {
            self.ring.poison()
        }
    }
}

impl RingIo {
    fn enable_event(&mut self) -> bool {
        if self.event.is_some() {
            return true;
        }
        // SAFETY: No attributes or name, initially nonsignaled and auto-reset.
        let h = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if h.is_null() {
            return false;
        }
        // SAFETY: The successful call transferred a new event to this scope.
        let event = unsafe { OwnedHandle::from_raw_handle(h) };
        // SAFETY: The handle stays live through CloseIoRing on success.
        if unsafe { SetIoRingCompletionEvent(self.handle, h) } < 0 {
            return false;
        }
        self.event = Some(event);
        true
    }
    fn direct_width(&self, n: usize, size: usize) -> Option<usize> {
        if self.handle.is_null() || n == 0 || size == 0 || size > self.limit() {
            return None;
        }
        let width = (self.limit() / size).min(self.depth());
        // The general planner handles split entries and coalesced writes.
        if n > width && width < self.depth() && !self.limit().is_multiple_of(size) {
            return None;
        }
        Some(width)
    }
    pub(super) fn direct_reads(
        &mut self,
        ops: &mut [ReadInto<'_>],
    ) -> Option<Vec<OpResult<usize>>> {
        let size = ops.first()?.data.len();
        let width = self.direct_width(ops.len(), size)?;
        if ops
            .iter()
            .any(|op| op.data.len() != size || !valid_range(op.offset, size))
        {
            return None;
        }
        let n = ops.len();
        Some(self.run(Batch::Read(ops), n, width, size))
    }
    pub(super) fn direct_owned(&mut self, ops: &mut [Read]) -> Option<Vec<OpResult<usize>>> {
        let size = ops.first()?.data.len();
        let n = ops.len();
        let width = self.direct_width(n, size)?;
        if ops
            .iter()
            .any(|op| op.data.len() != size || !valid_range(op.offset, size))
        {
            return None;
        }
        Some(self.run(Batch::Owned(ops), n, width, size))
    }
    pub(super) fn direct_writes(&mut self, ops: &[Write<'_>]) -> Option<Vec<OpResult<usize>>> {
        if self.options.syscall_writes || self.extensions.write.is_none() {
            return None;
        }
        let size = ops.first()?.data.len();
        let width = self.direct_width(ops.len(), size)?;
        if ops
            .iter()
            .any(|op| op.data.len() != size || !valid_range(op.offset, size))
            || ops.windows(2).any(|w| {
                Arc::ptr_eq(&w[0].file, &w[1].file) && w[0].offset + size as u64 == w[1].offset
            })
        {
            return None;
        }
        Some(self.run(Batch::Write(ops), ops.len(), width, size))
    }
    pub(super) fn pool_batch(
        &mut self,
        ops: &[(Arc<File>, u64)],
        write: bool,
    ) -> Vec<OpResult<usize>> {
        self.run(Batch::Pool(ops, write), ops.len(), ops.len(), 4096)
    }
    fn run(
        &mut self,
        mut requests: Batch<'_, '_>,
        n: usize,
        width: usize,
        size: usize,
    ) -> Vec<OpResult<usize>> {
        let pooled = matches!(requests, Batch::Pool(..));
        let writing = matches!(requests, Batch::Write(_) | Batch::Pool(_, true));
        let (files, buffers) = if size == 4096
            && n <= width
            && (self.options.register_files || self.options.register_buffers)
        {
            self.prepare_tables(n, |i| match &requests {
                Batch::Pool(a, _) => &a[i].0,
                Batch::Read(a) => &a[i].file,
                Batch::Owned(a) => &a[i].file,
                Batch::Write(a) => &a[i].file,
            })
        } else {
            (false, false)
        };
        if self.handle.is_null() {
            return (0..n)
                .map(|_| {
                    Err(OpError::not_attempted(io::Error::other(
                        "registration retired ring",
                    )))
                })
                .collect();
        }
        assert!(!pooled || buffers, "pool requires live registration");
        let staged = buffers && !pooled;
        let use_address = pooled && self.options.pool_addresses;
        let indexed = buffers && !use_address;
        if staged && let Batch::Write(ops) = &requests {
            // SAFETY: Registration reserves at least n disjoint slots. Derive
            // the temporary staging borrow from the registered raw pointer
            // only while idle, before any entry references this storage.
            let slots = unsafe {
                std::slice::from_raw_parts_mut(self.registered.arena.as_mut_ptr(), n * size)
            };
            for (slot, op) in slots.chunks_exact_mut(size).zip(*ops) {
                slot.copy_from_slice(op.data)
            }
            self.stats
                .0
                .copied_write_bytes
                .fetch_add((n * size) as u64, Relaxed);
        }
        let depth = self.depth();
        // Cached single-page requests commonly complete inline. Avoid the
        // kernel wait setup and block only if the first pop is empty.
        let inline_probe = pooled && n == 1;
        let pipeline = n > width && width < depth && self.enable_event();
        // Keep common batches on the stack. Larger vectors stay bounded by input length.
        let mut inline = [None; 32];
        let mut heap;
        let results = if n <= inline.len() {
            &mut inline[..n]
        } else {
            heap = vec![None; n];
            &mut heap[..]
        };
        let mut sent = 0;
        let mut failure = None;
        let mut invalid = false;
        let mut flight = Flight {
            ring: self,
            pending: 0,
            queued: false,
            waited: false,
            reaped: 0,
        };
        let mut waves = 0;
        let mut pipelined = 0;
        // Only disjoint, full logical requests are admitted here. Neither
        // the descriptor slice nor the backing buffers move during this loop.
        'submit: while sent < n {
            let count = width.min(n - sent);
            while flight.pending + count > depth || (!pipeline && flight.pending != 0) {
                let Some(c) = flight.pop() else {
                    invalid = true;
                    break 'submit;
                };
                match results.get_mut(c.UserData) {
                    Some(slot @ None) => *slot = Some((c.ResultCode, c.Information)),
                    _ => invalid = true,
                }
            }
            for i in sent..sent + count {
                // Index only the unsent descriptor. Earlier buffers may still be in flight.
                let (handle, offset, ptr) = match &mut requests {
                    Batch::Pool(ops, _) => (
                        ops[i].0.as_raw_handle(),
                        ops[i].1,
                        flight
                            .ring
                            .registered
                            .arena
                            .as_mut_ptr()
                            .wrapping_add(i * size),
                    ),
                    Batch::Read(ops) => {
                        let op = &mut ops[i];
                        (op.file.as_raw_handle(), op.offset, op.data.as_mut_ptr())
                    }
                    Batch::Owned(ops) => {
                        let op = &mut ops[i];
                        (op.file.as_raw_handle(), op.offset, op.data.as_mut_ptr())
                    }
                    Batch::Write(ops) => {
                        let op = &ops[i];
                        (
                            op.file.as_raw_handle(),
                            op.offset,
                            op.data.as_ptr().cast_mut(),
                        )
                    }
                };
                let file = if files {
                    IORING_HANDLE_REF {
                        Kind: IORING_REF_REGISTERED,
                        Handle: IORING_HANDLE_REF_0 {
                            Index: flight.ring.registered.slots[i],
                        },
                    }
                } else {
                    IORING_HANDLE_REF {
                        Kind: IORING_REF_RAW,
                        Handle: IORING_HANDLE_REF_0 { Handle: handle },
                    }
                };
                let buf = if indexed {
                    IORING_BUFFER_REF {
                        Kind: IORING_REF_REGISTERED,
                        Buffer: IORING_BUFFER_REF_0 {
                            IndexAndOffset: IORING_REGISTERED_BUFFER {
                                BufferIndex: 0,
                                Offset: (i * size) as u32,
                            },
                        },
                    }
                } else {
                    IORING_BUFFER_REF {
                        Kind: IORING_REF_RAW,
                        Buffer: IORING_BUFFER_REF_0 {
                            Address: ptr.cast(),
                        },
                    }
                };
                let len = size as u32;
                #[cfg(test)]
                let len = len.min(flight.ring.short.unwrap_or(u32::MAX));
                flight.queued = true;
                // SAFETY: Borrowed reads are exclusive and writes use only
                // immutable input. Each range was length checked and remains
                // untouched until Flight drains all submitted operations.
                let hr = unsafe {
                    match writing {
                        false => {
                            BuildIoRingReadFile(flight.ring.handle, file, buf, len, offset, i, 0)
                        }
                        true => flight.ring.extensions.write.unwrap()(
                            flight.ring.handle,
                            file,
                            buf,
                            len,
                            offset,
                            FILE_WRITE_FLAGS_NONE,
                            i,
                            0,
                        ),
                    }
                };
                if hr < 0 {
                    failure = Some(hr);
                    break 'submit;
                }
            }
            #[cfg(test)]
            if flight.ring.fail_wave == Some(waves + 1) {
                failure = Some(0x80070005u32 as i32);
                break;
            }
            let mut submitted = 0;
            // SAFETY: The scope guard owns all submission and drain rights.
            // Neither no-wait nor an infinite wait uses a finite timeout.
            let hr = unsafe {
                SubmitIoRing(
                    flight.ring.handle,
                    if pipeline || inline_probe {
                        0
                    } else {
                        count as u32
                    },
                    u32::MAX,
                    &mut submitted,
                )
            };
            if hr < 0 && submitted == 0 {
                failure = Some(hr);
                break;
            }
            if flight.pending != 0 {
                pipelined += 1
            }
            flight.pending += count;
            flight.waited = !pipeline && !inline_probe && hr == 0 && submitted as usize == count;
            flight.queued = false;
            sent += count;
            waves += 1;
            if hr != 0 || submitted as usize != count {
                invalid = true;
                break;
            }
        }
        while flight.pending != 0 {
            let Some(c) = flight.pop() else {
                invalid = true;
                break;
            };
            match results.get_mut(c.UserData) {
                Some(slot @ None) => *slot = Some((c.ResultCode, c.Information)),
                _ => invalid = true,
            }
        }
        let reaped = flight.reaped;
        drop(flight);
        if invalid && !self.handle.is_null() {
            self.poison()
        }
        let stats = &self.stats.0;
        if files {
            stats.registered_files_used.fetch_add(sent as u64, Relaxed);
        }
        if indexed {
            stats
                .registered_buffers_used
                .fetch_add(sent as u64, Relaxed);
        }
        stats.waves.fetch_add(waves, Relaxed);
        stats.enters.fetch_add(waves, Relaxed);
        if pipelined != 0 {
            stats.pipelined_waves.fetch_add(pipelined, Relaxed);
        }
        let peak = (width.min(sent) * size) as u64;
        if peak > stats.peak_bytes.load(Relaxed) {
            stats.peak_bytes.fetch_max(peak, Relaxed);
        }
        stats.submissions.fetch_add(sent as u64, Relaxed);
        stats.completions.fetch_add(reaped, Relaxed);
        let mut read_bytes = 0;
        let mut write_bytes = 0;
        let out = results
            .iter()
            .copied()
            .enumerate()
            .map(|(i, c)| {
                if i >= sent {
                    return Err(OpError::not_attempted(
                        failure
                            .map(error)
                            .unwrap_or_else(|| io::Error::other("submission stopped")),
                    ));
                }
                let Some((status, count)) = c.filter(|_| !invalid) else {
                    return Err(OpError::unknown(io::ErrorKind::InvalidData.into(), None));
                };
                if !writing && status as u32 == 0x80070026 {
                    return Ok(0);
                }
                if status < 0 {
                    return Err(OpError::failed(error(status), None));
                }
                if count > size {
                    return Err(OpError::unknown(io::ErrorKind::InvalidData.into(), None));
                }
                if writing {
                    let (file, offset, data) = match &requests {
                        Batch::Write(ops) => (&ops[i].file, ops[i].offset, ops[i].data),
                        Batch::Pool(ops, true) => (
                            &ops[i].0,
                            ops[i].1,
                            &self.registered.arena[i * size..(i + 1) * size],
                        ),
                        _ => unreachable!(),
                    };
                    write_bytes += count as u64;
                    if count < size {
                        stats.short_writes.fetch_add(1, Relaxed);
                    }
                    let mut done = count;
                    if done == 0 {
                        return Err(OpError::failed(io::ErrorKind::WriteZero.into(), None));
                    }
                    while done < size {
                        stats.syscall_writes.fetch_add(1, Relaxed);
                        stats.write_retries.fetch_add(1, Relaxed);
                        let result = file.seek_write(&data[done..], offset + done as u64);
                        match result {
                            Ok(n) if n != 0 => {
                                stats.retry_write_bytes.fetch_add(n as u64, Relaxed);
                                done += n
                            }
                            other => {
                                return Err(OpError::failed(
                                    other
                                        .err()
                                        .unwrap_or_else(|| io::ErrorKind::WriteZero.into()),
                                    Some(IoProgress::Write {
                                        bytes_written: done,
                                    }),
                                ));
                            }
                        }
                    }
                    return Ok(done);
                }
                if staged {
                    let dest = match &mut requests {
                        Batch::Read(a) => &mut a[i].data[..count],
                        Batch::Owned(a) => &mut a[i].data[..count],
                        Batch::Write(_) | Batch::Pool(..) => unreachable!(),
                    };
                    dest.copy_from_slice(&self.registered.arena[i * size..i * size + count]);
                }
                read_bytes += count as u64;
                Ok(count)
            })
            .collect();
        if read_bytes != 0 {
            (if staged {
                &stats.copied_read_bytes
            } else {
                &stats.direct_read_bytes
            })
            .fetch_add(read_bytes, Relaxed);
        }
        if !staged && write_bytes != 0 {
            stats.direct_write_bytes.fetch_add(write_bytes, Relaxed);
        }
        out
    }
}
