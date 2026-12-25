use crate::engine::{Admission, Blocks, Engine, Entry, Version};
use crate::store::reserve;
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::sync::{Arc, atomic::Ordering::Relaxed};
use std::time::Duration;
use vfsi_core::api::*;

/// A caller-authorized positional request. None forces direct I/O.
#[derive(Clone, Copy)]
pub struct Demand<'a> {
    pub admission: Option<&'a Admission>,
    pub offset: u64,
    pub length: usize,
}
#[derive(Debug, Clone, Copy)]
pub struct Miss {
    pub slot: usize,
    pub offset: u64,
    pub length: usize,
}

impl Blocks {
    // Check [first, end) by bitmap word, including unaligned edge words.
    fn all_valid(&self, mut first: u64, end: u64) -> bool {
        while first < end {
            let Some(segment) = self.valid.get(&(first / 512)) else {
                return false;
            };
            let word = segment[(first / 64 % 8) as usize];
            let shift = first % 64;
            let count = (end - first).min(64 - shift);
            if (word >> shift).trailing_ones() < count as u32 {
                return false;
            }
            first += count;
        }
        true
    }

    fn valid(&self, n: u64) -> bool {
        self.valid
            .get(&(n / 512))
            .is_some_and(|bits| bits[(n % 512 / 64) as usize] & (1 << (n % 64)) != 0)
    }
}

struct Plan {
    id: FsObjId,
    entry: Arc<Entry>,
    reserved: Vec<u64>,
    local: Vec<(u64, u64)>,
    misses: std::ops::Range<usize>,
    wait: bool,
    scan: bool,
    native_local: Option<OpResult<Vec<u8>>>,
}

impl Plan {
    fn release(&mut self) {
        if self.reserved.is_empty() {
            return;
        }
        let mut blocks = self.entry.blocks.lock().unwrap();
        for block in self.reserved.drain(..) {
            blocks.filling.remove(&block);
        }
        drop(blocks);
        self.entry.ready.notify_all();
    }
}
impl Drop for Plan {
    fn drop(&mut self) {
        self.release()
    }
}

fn direct(slot: usize, d: &Demand<'_>) -> Miss {
    Miss {
        slot,
        offset: d.offset,
        length: d.length,
    }
}

fn after_attempt(error: OpError, attempted: bool) -> OpError {
    if attempted && error.state() == FailureState::NotAttempted {
        OpError::failed(error.into_cause(), None)
    } else {
        error
    }
}

// Native misses never include speculative edges. Each intervening local
// span was read successfully before the source vector was submitted.
fn merge_native(
    d: &Demand<'_>,
    mut data: Vec<u8>,
    mut eof: bool,
    mut fragments: impl Iterator<Item = (Miss, OpResult<ReadOutput>)>,
) -> OpResult<ReadOutput> {
    let invalid = || {
        OpError::unknown(
            vfsi_core::internal::errors::invalid_reply("invalid partial cache response"),
            None,
        )
    };
    while let Some((m, row)) = fragments.next() {
        let at = (m.offset - d.offset) as usize;
        let read = match row {
            Ok(read) => read,
            Err(error) => {
                let (cause, state, progress) = error.into_parts();
                data.truncate(at);
                let mut prefix_eof = false;
                if let Some(progress) = progress {
                    let IoProgress::Read(prefix) = progress else {
                        return Err(invalid());
                    };
                    if state == FailureState::NotAttempted
                        || prefix.offset() != m.offset
                        || prefix.bytes_read() > m.length
                    {
                        return Err(invalid());
                    }
                    data.extend_from_slice(prefix.data().ok_or_else(invalid)?);
                    prefix_eof = prefix.eof();
                }
                let progress = (!data.is_empty())
                    .then(|| IoProgress::Read(ReadOutput::owned(d.offset, data, prefix_eof)));
                // Every hole was dispatched in the same wave. Later outcomes
                // affect certainty, but cannot extend the contiguous prefix.
                let mut state = state;
                for (_, later) in fragments {
                    match later {
                        Err(e) if e.state() == FailureState::Unknown => {
                            state = FailureState::Unknown;
                            break;
                        }
                        Err(e) if e.state() == FailureState::NotAttempted => {}
                        _ if state == FailureState::NotAttempted => state = FailureState::Failed,
                        _ => {}
                    }
                }
                return Err(match state {
                    FailureState::Unknown => OpError::unknown(cause, progress),
                    FailureState::NotAttempted if progress.is_none() => {
                        OpError::not_attempted(cause)
                    }
                    _ => OpError::failed(cause, progress),
                });
            }
        };
        if read.offset() != m.offset
            || read.bytes_read() > m.length
            || (read.bytes_read() == 0 && !read.eof())
        {
            return Err(invalid());
        }
        let bytes = read.data().ok_or_else(invalid)?;
        let end = at + bytes.len();
        data[at..end].copy_from_slice(bytes);
        if read.eof() || bytes.len() < m.length || end == data.len() {
            data.truncate(end);
            eof = read.eof();
            break;
        }
    }
    Ok(ReadOutput::owned(d.offset, data, eof))
}

impl Engine {
    fn dispatch(
        &self,
        demands: &[Demand<'_>],
        requests: &[Miss],
        fetch: &mut impl FnMut(&[Miss]) -> EachResult<ReadOutput>,
    ) -> EachResult<ReadOutput> {
        if requests.is_empty() {
            return Ok(vec![]);
        }
        self.count(|s| {
            s.source_batches += 1;
            s.source_reads += requests.len() as u64
        });
        let rows = fetch(requests)?;
        if rows.len() != requests.len() {
            return Ok(crate::integration::invalid_outcomes(requests.len()));
        }
        self.count(|s| {
            s.source_bytes += rows
                .iter()
                .flatten()
                .map(|r| r.bytes_read() as u64)
                .sum::<u64>()
        });
        // Pressure bypass and direct retries also supply size evidence.
        // Never take an inherited registry lock in a forked child.
        if self.0.store.pid == std::process::id() {
            // A later response can invalidate an earlier mixed read of the
            // same generation. Inspect the entire vector before publishing any
            // fills, including confirmed progress attached to an error.
            for (m, row) in requests.iter().zip(&rows) {
                let Some(a) = demands[m.slot].admission else {
                    continue;
                };
                if m.length == 0 {
                    continue;
                }
                let r = match row {
                    Ok(r) => r,
                    Err(e) => match e.progress() {
                        Some(IoProgress::Read(r)) => r,
                        _ => continue,
                    },
                };
                if r.offset() != m.offset || r.bytes_read() > m.length {
                    continue;
                }
                let Some(end) = m.offset.checked_add(r.bytes_read() as u64) else {
                    continue;
                };
                let Some(entry) = a.entry.upgrade() else {
                    continue;
                };
                if (r.bytes_read() > 0 && end > entry.size) || (r.eof() && end < entry.size) {
                    self.retire(a.id, &entry);
                }
            }
        }
        Ok(rows)
    }
    fn plan(
        &self,
        slot: usize,
        d: &Demand<'_>,
        misses: &mut Vec<Miss>,
        extra: &mut u64,
    ) -> Option<Plan> {
        let admission = d.admission?;
        let e = self.pin(admission)?;
        let end = d.offset.checked_add(d.length as u64)?;
        if d.length == 0 || end > i64::MAX as u64 {
            return None;
        }
        let unit = self.0.config.block;
        let mut p = Plan {
            id: admission.id,
            entry: e,
            reserved: vec![],
            local: vec![],
            misses: misses.len()..misses.len(),
            wait: false,
            scan: false,
            native_local: None,
        };
        // Track contiguous demand, excluding speculative expansion. This is a
        // hint only. Interleaved readers can reset it without changing results.
        let mut blocks = p.entry.blocks.lock().unwrap();
        // A large caller buffer can cover a very small file.
        let length = end.min(p.entry.size).saturating_sub(d.offset);
        blocks.run_bytes = if d.offset == blocks.run_end {
            blocks.run_bytes + length
        } else {
            length
        };
        const SCAN_THRESHOLD: u64 = 256 * 1024;
        p.scan =
            blocks.run_bytes >= SCAN_THRESHOLD && (d.offset == 0 || d.offset == blocks.run_end);
        blocks.run_end = end;
        let store = &self.0.store;
        if p.scan
            && blocks.valid.is_empty()
            && blocks.filling.is_empty()
            && store.bytes.load(Relaxed).saturating_add(length) > store.limit
        {
            drop(blocks);
            // Skip block reservations, but retain the plan so an unexpected
            // EOF or growth still retires this generation after dispatch.
            misses.push(direct(slot, d));
            p.misses.end = misses.len();
            self.count(|s| {
                s.scan_bypasses += 1;
                s.bypasses += 1;
            });
            return Some(p);
        }
        // A complete hit needs neither speculative edges nor a per-block plan.
        if end <= p.entry.size && blocks.all_valid(d.offset / unit, end.div_ceil(unit)) {
            drop(blocks);
            p.local.push((d.offset, end));
            return Some(p);
        }
        let mut start = d.offset;
        let mut stop = end;
        if *extra != 0 && end <= p.entry.size {
            let lo = start / unit * unit;
            let hi = end.next_multiple_of(unit).min(p.entry.size);
            let cost = (start - lo) + (hi - end);
            if cost <= *extra {
                start = lo;
                stop = hi;
                *extra -= cost
            }
        }
        let mut pos = start;
        while pos < stop {
            let block = pos / unit;
            let edge = ((block + 1) * unit).min(stop);
            let full = pos.is_multiple_of(unit)
                && edge >= ((block + 1) * unit).min(p.entry.size)
                && pos < p.entry.size;
            if pos < p.entry.size
                && edge <= p.entry.size
                && (blocks.valid(block) || blocks.filling.contains(&block))
            {
                p.wait |= !blocks.valid(block);
                let lo = pos.max(d.offset);
                let hi = edge.min(end);
                if let Some((_, last)) = p.local.last_mut()
                    && *last == lo
                {
                    *last = hi
                } else {
                    p.local.push((lo, hi))
                }
            } else {
                if full && !blocks.valid(block) && blocks.filling.insert(block) {
                    p.reserved.push(block)
                }
                if let Some(last) = misses.last_mut()
                    && last.slot == slot
                    && last.offset + last.length as u64 == pos
                {
                    last.length += (edge - pos) as usize;
                } else {
                    misses.push(Miss {
                        slot,
                        offset: pos,
                        length: (edge - pos) as usize,
                    })
                }
            }
            pos = edge;
        }
        p.misses.end = misses.len();
        drop(blocks);
        Some(p)
    }

    fn publish(&self, p: &Plan, offset: u64, bytes: &[u8]) {
        let unit = self.0.config.block;
        let end = offset + bytes.len() as u64;
        let e = &p.entry;
        let start = p.reserved.partition_point(|&block| block * unit < offset);
        let mut blocks = p.reserved[start..]
            .iter()
            .copied()
            .take_while(|&b| ((b + 1) * unit).min(e.size) <= end);
        let Some(first) = blocks.next() else { return };
        let last = blocks.last().unwrap_or(first);
        let lo = first * unit;
        let hi = ((last + 1) * unit).min(e.size);
        let store = &self.0.store;
        let bytes_needed = (hi - lo).next_multiple_of(store.unit);
        if !self.current(p.id, e) {
            return;
        }
        // Recheck at publication because other requests in this vector can
        // consume the remaining budget after planning.
        if p.scan && store.bytes.load(Relaxed).saturating_add(bytes_needed) > store.limit {
            self.count(|s| s.scan_bypasses += 1);
            return;
        }
        if (!p.scan && !self.make_room(bytes_needed)) || !store.room(bytes_needed) {
            self.count(|s| s.pressure += 1);
            return;
        }
        let Some(capacity) = reserve(&store.bytes, bytes_needed, store.limit) else {
            self.count(|s| s.pressure += 1);
            return;
        };
        let Some(data) = e
            .data
            .get_or_init(|| store.create(e.size, self.0.config.objects).ok())
        else {
            self.retire(p.id, e);
            self.count(|s| s.errors += 1);
            return;
        };
        // Only one producer owns each unit. A generation stays pinned and
        // its quota stays charged until all local writes have drained.
        let source = &bytes[(lo - offset) as usize..(hi - offset) as usize];
        let write = || {
            #[cfg(test)]
            {
                let errno = e.write_fault.swap(0, Relaxed);
                if errno != 0 {
                    data.file.write_all_at(&source[..source.len() / 2], lo)?;
                    return Err(io::Error::from_raw_os_error(errno));
                }
            }
            data.file.write_all_at(source, lo)
        };
        // Account before writing. A concurrent producer's metadata probe
        // can otherwise charge these blocks again as allocation overhead.
        capacity.commit();
        data.charge.fetch_add(bytes_needed, Relaxed);
        if write().is_err() {
            self.retire(p.id, e);
            self.count(|s| s.errors += 1);
            return;
        }
        let allocated = data.file.metadata().map(|m| m.blocks().saturating_mul(512));
        if let Ok(used) = allocated {
            let charged = data.charge.fetch_max(used, Relaxed);
            if used > charged {
                store.bytes.fetch_add(used - charged, Relaxed);
            }
        }
        if allocated.is_err() || store.bytes.load(Relaxed) > store.limit {
            self.retire(p.id, e);
            self.count(|s| s.errors += 1);
            return;
        }
        if !self.current(p.id, e) {
            return;
        }
        let mut map = e.blocks.lock().unwrap();
        for segment in first / 512..=last / 512 {
            use std::collections::btree_map::Entry;
            let bits = match map.valid.entry(segment) {
                Entry::Occupied(v) => v.into_mut(),
                Entry::Vacant(v) => {
                    // Charge for the bitmap plus tree nodes and allocator rounding.
                    const COST: u64 = 256;
                    let Some(memory) = reserve(&store.memory, COST, self.0.config.memory) else {
                        drop(map);
                        self.retire(p.id, e);
                        self.count(|s| s.pressure += 1);
                        return;
                    };
                    memory.commit();
                    data.metadata.fetch_add(COST, Relaxed);
                    v.insert([0; 8])
                }
            };
            let base = segment * 512;
            for b in first.max(base)..=last.min(base + 511) {
                bits[(b % 512 / 64) as usize] |= 1 << (b % 64);
            }
        }
        drop(map);
        self.count(|s| {
            s.fills += 1;
            s.stored_bytes += hi - lo;
            s.peak_metadata_bytes = s.peak_metadata_bytes.max(store.memory.load(Relaxed))
        });
    }

    fn local(&self, p: &Plan, d: &Demand<'_>, out: &mut [u8]) -> bool {
        let unit = self.0.config.block;
        let e = &p.entry;
        if !self.current(p.id, e) {
            return false;
        }
        if p.wait {
            self.count(|s| s.waits += 1);
            let needs = |m: &mut Blocks| {
                p.local.iter().any(|&(l, h)| {
                    (l / unit..h.div_ceil(unit)).any(|b| m.filling.contains(&b) && !m.valid(b))
                })
            };
            let (m, _) = e
                .ready
                .wait_timeout_while(e.blocks.lock().unwrap(), Duration::from_millis(50), needs)
                .unwrap();
            if p.local
                .iter()
                .any(|&(l, h)| !m.all_valid(l / unit, h.div_ceil(unit)))
            {
                return false;
            }
        }
        for &(lo, hi) in &p.local {
            let dest = &mut out[(lo - d.offset) as usize..(hi - d.offset) as usize];
            if e.sparse()
                .is_none_or(|data| data.file.read_exact_at(dest, lo).is_err())
            {
                self.retire(p.id, e);
                self.count(|s| s.errors += 1);
                return false;
            }
            self.count(|s| {
                s.local_reads += 1;
                s.local_read_bytes += hi - lo
            });
        }
        if !self.current(p.id, e) {
            return false;
        }
        if !p.local.is_empty() {
            e.protected.store(true, Relaxed);
        }
        self.count(|s| {
            s.hit_bytes += p.local.iter().map(|(a, b)| b - a).sum::<u64>();
            if p.misses.is_empty() {
                s.hits += 1
            }
        });
        true
    }

    pub fn read(
        &self,
        requests: &[Demand<'_>],
        budget: usize,
        fetch: impl FnMut(&[Miss]) -> EachResult<ReadOutput>,
    ) -> EachResult<ReadOutput> {
        vfsi_core::api::internal::public_read_results(
            self.read_inner(requests, budget, false, fetch),
        )
    }

    /// Native bindings expose confirmed prefixes on error. A fragment's
    /// prefix is not progress from the start of the caller's request.
    pub fn read_native(
        &self,
        requests: &[Demand<'_>],
        budget: usize,
        fetch: impl FnMut(&[Miss]) -> EachResult<ReadOutput>,
    ) -> EachResult<ReadOutput> {
        self.read_inner(requests, budget, true, fetch)
    }
    fn read_inner(
        &self,
        requests: &[Demand<'_>],
        budget: usize,
        native: bool,
        mut fetch: impl FnMut(&[Miss]) -> EachResult<ReadOutput>,
    ) -> EachResult<ReadOutput> {
        let total = requests
            .iter()
            .try_fold(0usize, |n, d| n.checked_add(d.length))
            .filter(|n| *n <= budget)
            .ok_or_else(vfsi_core::internal::errors::file_too_large)?;
        let all = || {
            requests
                .iter()
                .enumerate()
                .map(|(i, d)| direct(i, d))
                .collect::<Vec<_>>()
        };
        let cfg = &self.0.config;
        let mut extra = if native {
            0
        } else {
            cfg.speculative.min((budget - total) as u64)
        };
        let scratch = (total as u64)
            .saturating_mul(2)
            .saturating_add((requests.len() as u64).saturating_mul(512));
        let store = &self.0.store;
        let Some(_memory) = reserve(&store.inflight, scratch, cfg.inflight) else {
            self.count(|s| s.pressure += 1);
            return self.dispatch(requests, &all(), &mut fetch);
        };
        let _prefetch = reserve(&store.inflight, extra, cfg.inflight);
        if _prefetch.is_none() {
            extra = 0
        }
        let mut misses = Vec::new();
        let mut plans = Vec::with_capacity(requests.len());
        for (slot, d) in requests.iter().enumerate() {
            let index = misses.len();
            let mut plan = self.plan(slot, d, &mut misses, &mut extra);
            if plan.as_mut().is_some_and(|p| {
                if p.misses.len() > 128 {
                    return true;
                }
                if native && !p.local.is_empty() && !p.misses.is_empty() {
                    // Read local fragments before dispatch so an I/O failure
                    // cannot force replay of any confirmed remote prefix. A
                    // pending fill might itself belong to this batch.
                    if p.wait {
                        return true;
                    }
                    let mut data = vec![0; d.length];
                    if !self.local(p, d, &mut data) {
                        return true;
                    }
                    p.native_local = Some(Ok(data));
                }
                false
            }) {
                misses.truncate(index);
                // Keep the generation pin so even bypassed replies can
                // invalidate sibling reads. Release all fill reservations.
                let p = plan.as_mut().unwrap();
                p.release();
                p.local.clear();
                p.misses = index..index + 1;
                misses.push(direct(slot, d));
                self.count(|s| s.bypasses += 1);
            } else if plan.is_none() {
                misses.push(direct(slot, d));
                self.count(|s| s.bypasses += 1);
            }
            plans.push((index, plan));
        }
        let dispatched = match self.dispatch(requests, &misses, &mut fetch) {
            Ok(rows) => rows,
            Err(e)
                if misses.len() == requests.len()
                    && misses.iter().enumerate().all(|(i, m)| {
                        m.slot == i
                            && m.offset == requests[i].offset
                            && m.length == requests[i].length
                    }) =>
            {
                return Err(e);
            }
            Err(e) => misses
                .iter()
                .map(|_| {
                    Err(OpError::not_attempted(io::Error::new(
                        e.kind(),
                        e.to_string(),
                    )))
                })
                .collect(),
        };
        // Local writeback failures must not invalidate confirmed source
        // reads, so check mixed plans before any local writeback.
        for (_, plan) in &mut plans {
            if let Some(p) = plan
                && p.native_local.is_some()
                && !self.current(p.id, &p.entry)
            {
                let stale = io::Error::from_raw_os_error(libc::ESTALE);
                let uncertain = dispatched[p.misses.clone()]
                    .iter()
                    .any(|row| matches!(row, Err(error) if error.state() == FailureState::Unknown));
                p.native_local = Some(Err(if uncertain {
                    OpError::unknown(stale, None)
                } else {
                    OpError::failed(stale, None)
                }));
            }
        }
        for (_, plan) in &mut plans {
            let Some(p) = plan else { continue };
            for i in p.misses.clone() {
                let m = misses[i];
                if let Ok(r) = &dispatched[i]
                    && r.offset() == m.offset
                    && r.bytes_read() <= m.length
                    && let Some(data) = r.data()
                {
                    self.publish(p, m.offset, data);
                }
            }
            p.release();
        }
        let mut rows = dispatched.into_iter().map(Some).collect::<Vec<_>>();
        let mut results = Vec::with_capacity(requests.len());
        let mut retry = Vec::new();
        let mut prior_attempt = Vec::new();
        for (slot, (index, plan)) in plans.into_iter().enumerate() {
            let d = &requests[slot];
            let Some(mut p) = plan else {
                results.push(rows[index].take());
                continue;
            };
            if let Some(local) = p.native_local.take() {
                let data = match local {
                    Ok(data) => data,
                    Err(error) => {
                        results.push(Some(Err(error)));
                        continue;
                    }
                };
                let eof = matches!(p.entry.version, Version::Change(..))
                    && d.offset + d.length as u64 == p.entry.size;
                results.push(Some(merge_native(
                    d,
                    data,
                    eof,
                    p.misses
                        .clone()
                        .map(|i| (misses[i], rows[i].take().unwrap())),
                )));
                continue;
            }
            if p.local.is_empty()
                && p.misses.len() == 1
                && misses[index].offset == d.offset
                && misses[index].length == d.length
            {
                results.push(rows[index].take());
                continue;
            }
            if let Some(Ok(first)) = &rows.get(index).and_then(Option::as_ref)
                && !p.misses.is_empty()
                && misses[index].offset == d.offset
                && first.offset() == d.offset
                && first.bytes_read() < misses[index].length
                && first.bytes_read() <= d.length
            {
                results.push(rows[index].take());
                continue;
            }
            let mut data = vec![0; d.length];
            let mut complete = true;
            let mut failed = None;
            let mut attempted = false;
            for i in p.misses.clone() {
                let m = misses[i];
                let r = match rows[i].take().unwrap() {
                    Ok(r) => r,
                    Err(error) => {
                        attempted |= error.state() != FailureState::NotAttempted;
                        // A speculative edge can fail outside the requested
                        // span. Never replay uncertain or interrupted I/O.
                        if (m.offset >= d.offset
                            && m.offset + m.length as u64 <= d.offset + d.length as u64)
                            || error.state() == FailureState::Unknown
                            || error.cause().kind() == io::ErrorKind::Interrupted
                        {
                            failed = Some(error);
                        }
                        complete = false;
                        break;
                    }
                };
                attempted = true;
                if r.offset() != m.offset || r.bytes_read() > m.length || r.data().is_none() {
                    complete = false;
                    break;
                }
                let lo = m.offset.max(d.offset);
                let hi = (m.offset + r.bytes_read() as u64).min(d.offset + d.length as u64);
                if hi <= lo {
                    complete = false;
                    break;
                }
                data[(lo - d.offset) as usize..(hi - d.offset) as usize].copy_from_slice(
                    &r.data().unwrap()[(lo - m.offset) as usize..(hi - m.offset) as usize],
                );
                if r.bytes_read() < m.length {
                    // Preserve contiguous progress, including a resident prefix.
                    // Later ranges cannot fill the gap or turn it into an error.
                    data.truncate((hi - d.offset) as usize);
                    p.local.retain(|&(_, end)| end <= hi);
                    break;
                }
            }
            if complete && self.local(&p, d, &mut data) {
                let eof = matches!(p.entry.version, Version::Change(..))
                    && d.offset + data.len() as u64 == p.entry.size;
                results.push(Some(Ok(ReadOutput::owned(d.offset, data, eof))))
            } else {
                // All misses were submitted together, even when assembly
                // stopped early. Account for the rest before deciding to retry.
                for row in rows[p.misses.clone()].iter_mut().filter_map(Option::take) {
                    match row {
                        Err(e) if e.state() == FailureState::NotAttempted => {}
                        Err(e) if e.state() == FailureState::Unknown => {
                            attempted = true;
                            failed = Some(e);
                            break;
                        }
                        Err(e) if e.cause().kind() == io::ErrorKind::Interrupted => {
                            attempted = true;
                            failed.get_or_insert(e);
                        }
                        _ => attempted = true,
                    }
                }
                if let Some(error) = failed {
                    results.push(Some(Err(after_attempt(error, attempted))));
                    continue;
                }
                retry.push(direct(slot, d));
                prior_attempt.push(attempted);
                results.push(None)
            }
        }
        if !retry.is_empty() {
            match self.dispatch(requests, &retry, &mut fetch) {
                Ok(values) => {
                    for ((m, value), attempted) in retry.iter().zip(values).zip(prior_attempt) {
                        results[m.slot] = Some(value.map_err(|e| after_attempt(e, attempted)))
                    }
                }
                Err(e) => {
                    for (m, attempted) in retry.into_iter().zip(prior_attempt) {
                        let error = OpError::not_attempted(io::Error::new(e.kind(), e.to_string()));
                        results[m.slot] = Some(Err(after_attempt(error, attempted)))
                    }
                }
            }
        }
        Ok(results.into_iter().map(Option::unwrap).collect())
    }
}

#[test]
fn complete_hit_checks_both_edges_and_each_bitmap_segment() {
    let mut blocks = Blocks::default();
    blocks.valid.insert(0, [u64::MAX; 8]);
    assert!(!blocks.all_valid(63, 513));
    blocks.valid.insert(1, [u64::MAX; 8]);
    assert!(blocks.all_valid(63, 513));
    for hole in [62, 63, 64, 300, 511, 512, 513] {
        let word = (hole / 64 % 8) as usize;
        let bit = 1u64 << (hole % 64);
        blocks.valid.get_mut(&(hole / 512)).unwrap()[word] &= !bit;
        assert_eq!(blocks.all_valid(63, 513), !(63..513).contains(&hole));
        blocks.valid.get_mut(&(hole / 512)).unwrap()[word] |= bit;
    }
}
