//! Per-open read windows and bounded speculative data for a group of opens.
//! Payloads are owned by the planner. Bindings can use immutable byte buffers
//! directly without copying the data into a second allocation.
pub mod policy;
use crate::store::reserve;
use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering::Relaxed},
};

/// Byte budget shared by open windows and speculative groups. No disk
/// directory or object identity is needed. Each open owns its bytes.
#[derive(Clone)]
pub struct MemoryPool(Arc<Pool>);
struct Pool {
    limit: u64,
    used: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
    group_hits: AtomicU64,
    prefetched: AtomicU64,
    pressure: AtomicU64,
}

/// Snapshot of retained bytes and lifetime counters.
#[derive(Clone, Copy, Debug)]
pub struct MemoryStats {
    pub retained_bytes: u64,
    pub hits: u64,
    pub misses: u64,
    pub group_hits: u64,
    pub prefetched_bytes: u64,
    pub pressure: u64,
}

impl MemoryPool {
    /// Limit retained payload bytes across all clones, excluding caller-owned
    /// and in-flight buffers. Zero disables retention.
    pub fn new(limit: u64) -> Self {
        Self(Arc::new(Pool {
            limit,
            used: 0.into(),
            hits: 0.into(),
            misses: 0.into(),
            group_hits: 0.into(),
            prefetched: 0.into(),
            pressure: 0.into(),
        }))
    }
    pub fn stats(&self) -> MemoryStats {
        let p = &self.0;
        MemoryStats {
            retained_bytes: p.used.load(Relaxed),
            hits: p.hits.load(Relaxed),
            misses: p.misses.load(Relaxed),
            group_hits: p.group_hits.load(Relaxed),
            prefetched_bytes: p.prefetched.load(Relaxed),
            pressure: p.pressure.load(Relaxed),
        }
    }
    pub(crate) fn record(&self, hit: bool) {
        let p = &self.0;
        (if hit { &p.hits } else { &p.misses }).fetch_add(1, Relaxed);
    }
    pub(crate) fn record_pressure(&self) {
        self.0.pressure.fetch_add(1, Relaxed);
    }
    pub(crate) fn available(&self) -> u64 {
        self.0.limit.saturating_sub(self.0.used.load(Relaxed))
    }
    pub(crate) fn claim(&self, n: usize) -> bool {
        if let Some(r) = reserve(&self.0.used, n as u64, self.0.limit) {
            r.commit();
            true
        } else {
            self.record_pressure();
            false
        }
    }
    pub(crate) fn release(&self, n: u64) {
        if n != 0 {
            self.0.used.fetch_sub(n, Relaxed);
        }
    }
}

/// One open file's read-ahead state. Never share across independent opens.
pub struct ReadWindow<T> {
    pool: MemoryPool,
    data: Option<T>,
    range: Range<u64>,
    next: u64,
    ahead: u64,
}

/// The cached prefix (indices in the retained buffer) and optional source read.
#[derive(Debug, PartialEq)]
pub struct WindowPlan {
    pub prefix: Range<usize>,
    pub fetch: Range<u64>,
}

impl<T> Drop for ReadWindow<T> {
    fn drop(&mut self) {
        self.pool.release(self.range.end - self.range.start)
    }
}
impl<T> ReadWindow<T> {
    pub fn new(pool: &MemoryPool) -> Self {
        Self {
            pool: pool.clone(),
            data: None,
            range: 0..0,
            next: 0,
            ahead: 0,
        }
    }

    /// Plan a nonempty, size-clamped demand within the caller's read limit.
    /// Sequential misses grow up to four blocks. A seek resets speculation.
    pub fn plan(
        &mut self,
        demand: Range<u64>,
        size: u64,
        block: u64,
        limit: u64,
        alignment: u64,
    ) -> WindowPlan {
        if demand.is_empty() {
            return WindowPlan {
                prefix: 0..0,
                fetch: demand.start..demand.start,
            };
        }
        let mut start = demand.start;
        let sequential = self.next == start;
        self.next = demand.end;
        if !sequential {
            self.ahead = 0;
        }
        let mut prefix = 0..0;
        if self.range.contains(&start) {
            let stop = self.range.end.min(demand.end);
            prefix = (start - self.range.start) as usize..(stop - self.range.start) as usize;
            start = stop;
        }
        if start >= demand.end {
            self.pool.0.hits.fetch_add(1, Relaxed);
            return WindowPlan {
                prefix,
                fetch: start..start,
            };
        }
        self.pool.0.misses.fetch_add(1, Relaxed);
        self.ahead = self
            .ahead
            .saturating_mul(2)
            .max(block)
            .min(block.saturating_mul(4))
            .min(1 << 20);
        let limit = limit.min(
            self.pool
                .available()
                .saturating_add(self.range.end - self.range.start)
                .max(demand.end - start),
        );
        let unit = alignment.max(1);
        let mut lo = start;
        let aligned = start / unit * unit;
        if prefix.is_empty() && demand.end - start < unit && demand.end - aligned <= limit {
            lo = aligned;
        }
        let cap = size.min(lo.saturating_add(limit));
        let demand_len = demand.end - start;
        let end = if demand_len > block.saturating_mul(2) {
            demand.end
        } else {
            // For a block-sized request retain the next block as well.
            let target = if demand_len == block {
                demand.end.saturating_add(self.ahead)
            } else {
                lo.saturating_add(self.ahead).max(demand.end)
            };
            let rounded = target.checked_next_multiple_of(unit).unwrap_or(target);
            let boundary = cap / unit * unit;
            if rounded > cap && cap < size && boundary >= demand.end {
                boundary
            } else {
                rounded.min(cap)
            }
        };
        WindowPlan {
            prefix,
            fetch: lo..end,
        }
    }
    /// Is the full interval already available in this window?
    pub fn covers(&self, range: Range<u64>) -> bool {
        self.range.start <= range.start && self.range.end >= range.end
    }

    /// Return the current payload, if any.
    pub fn data(&self) -> Option<&T> {
        self.data.as_ref()
    }
    /// Replace the current window with exactly the bytes actually received.
    pub fn fill(&mut self, offset: u64, length: usize, data: T) {
        self.pool.release(self.range.end - self.range.start);
        self.range = 0..0;
        self.data = None;
        let Some(end) = offset.checked_add(length as u64) else {
            return;
        };
        if length == 0 || !self.pool.claim(length) {
            return;
        }
        self.range = offset..end;
        self.data = Some(data);
    }
}

/// One pending speculative range per sibling, keyed by a group-local open ID.
/// These bytes never authorize reuse by a different open or group.
pub struct ReadGroup<T> {
    pool: MemoryPool,
    pending: HashMap<usize, (u64, usize, T)>,
    order: VecDeque<usize>,
    bytes: usize,
}

impl<T> Drop for ReadGroup<T> {
    fn drop(&mut self) {
        self.pool.release(self.bytes as u64)
    }
}
impl<T> ReadGroup<T> {
    pub fn new(pool: &MemoryPool) -> Self {
        Self {
            pool: pool.clone(),
            pending: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
        }
    }

    /// Return retained speculative bytes across all waves.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Consume a pending range only when it covers the required demand.
    pub fn take(&mut self, id: usize, range: Range<u64>) -> Option<(usize, T)> {
        // Discard obsolete speculation on a seek, including whole-file
        // reads that supersede a shorter pending prefix.
        let (start, len, data) = self.pending.remove(&id)?;
        self.order.retain(|key| *key != id);
        self.bytes -= len;
        self.pool.release(len as u64);
        if range.start > range.end
            || start > range.start
            || start.saturating_add(len as u64) < range.end
        {
            return None;
        }
        self.pool.0.group_hits.fetch_add(1, Relaxed);
        Some(((range.start - start) as usize, data))
    }

    /// Keep only complete speculative responses and respect the aggregate cap.
    pub fn retain(&mut self, id: usize, offset: u64, len: usize, data: T, budget: usize) {
        if len == 0
            || len > budget
            || offset.checked_add(len as u64).is_none()
            || self.pending.contains_key(&id)
        {
            return;
        }
        // Reserve the net increase before eviction. A failed speculative
        // fill must not discard siblings when another open holds the pool.
        let mut recycled = 0;
        for key in &self.order {
            if self.bytes - recycled <= budget - len {
                break;
            }
            recycled += self.pending[key].1;
        }
        if len > recycled && !self.pool.claim(len - recycled) {
            return;
        }
        while self.bytes > budget - len {
            let oldest = self.order.pop_front().expect("accounted sibling");
            self.bytes -= self.pending.remove(&oldest).expect("pending sibling").1;
        }
        self.pool.release(recycled.saturating_sub(len) as u64);
        self.pool.0.prefetched.fetch_add(len as u64, Relaxed);
        self.bytes += len;
        self.order.push_back(id);
        self.pending.insert(id, (offset, len, data));
    }

    /// Plan demand first. Speculation never exceeds one block per sibling.
    pub fn batch(
        &self,
        start: u64,
        end: Option<u64>,
        block: u64,
        budget: u64,
        count: usize,
    ) -> ReadBatch<'_, T> {
        ReadBatch {
            group: self,
            start,
            end,
            block,
            remaining: budget,
            slots: count,
            demand: true,
        }
    }
}

/// Incremental selection avoids walking the rest of a large group once full.
pub struct ReadBatch<'a, T> {
    group: &'a ReadGroup<T>,
    start: u64,
    end: Option<u64>,
    block: u64,
    remaining: u64,
    slots: usize,
    demand: bool,
}
impl<T> ReadBatch<'_, T> {
    /// Stop enumerating opens once the batch is full.
    pub fn full(&self) -> bool {
        !self.demand && (self.remaining == 0 || self.slots == 0)
    }
    /// Submit the demand first, then candidates with a compatible cache policy.
    pub fn select(&mut self, id: usize, size: u64, cursor: u64) -> Option<u64> {
        if self.full() {
            return None;
        }
        let demand = std::mem::take(&mut self.demand);
        let mut length = self
            .end
            .unwrap_or(size)
            .min(size)
            .saturating_sub(self.start);
        if !demand {
            if self.end.is_some() && cursor > self.start || self.group.pending.contains_key(&id) {
                return None;
            }
            length = length.min(self.block);
            if length > self.remaining {
                return None;
            }
        }
        if length == 0 {
            return None;
        }
        self.remaining = self.remaining.saturating_sub(length);
        if demand {
            self.remaining = self.remaining.min(self.group.pool.available());
        }
        self.slots = self.slots.saturating_sub(1);
        if demand && self.end.is_some() && length > self.block.saturating_mul(2) {
            self.slots = 0
        }
        Some(length)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn growth_seek_alignment_and_short_fills() {
        let pool = MemoryPool::new(65536);
        let mut w = ReadWindow::new(&pool);
        assert_eq!(w.plan(701..790, 65536, 4096, 8192, 4096).fetch, 0..4096);
        w.fill(0, 800, ());
        let plan = w.plan(790..810, 65536, 4096, 8192, 4096);
        assert_eq!(plan.prefix, 790..800);
        assert_eq!(plan.fetch, 800..8192);
        w.fill(800, 7392, ());
        assert!(w.plan(810..8192, 65536, 4096, 8192, 4096).fetch.is_empty());
        assert_eq!(
            w.plan(8192..8200, 65536, 4096, 32768, 4096).fetch,
            8192..24576
        );
        assert_eq!(w.plan(83..91, 65536, 4096, 4096, 4096).fetch, 0..4096);
        assert_eq!(w.plan(83..91, 65536, 4096, 8, 4096).fetch, 83..91);
        assert_eq!(
            w.plan(65530..65534, 65536, 4096, 4096, 4096).fetch,
            61440..65536
        );
    }
    #[test]
    fn shared_limit_releases_windows_and_siblings() {
        let pool = MemoryPool::new(16);
        let mut w = ReadWindow::new(&pool);
        let mut g = ReadGroup::new(&pool);
        w.fill(0, 8, 1);
        g.retain(0, 0, 8, 2, 8);
        assert_eq!(pool.stats().retained_bytes, 16);
        let mut other = ReadWindow::new(&pool);
        other.fill(0, 1, 3);
        assert!(other.data().is_none());
        assert_eq!(pool.stats().pressure, 1);
        g.retain(1, 0, 8, 4, 8);
        assert!(g.take(0, 0..8).is_none());
        assert_eq!(g.take(1, 4..8), Some((4, 4)));
        assert_eq!(pool.stats().retained_bytes, 8);
        drop(w);
        assert_eq!(pool.stats().retained_bytes, 0);
    }
    #[test]
    fn uncacheable_speculation_preserves_pending_siblings() {
        let pool = MemoryPool::new(8);
        let mut window = ReadWindow::new(&pool);
        window.fill(0, 4, ());
        let mut group = ReadGroup::new(&pool);
        group.retain(1, 0, 1, (), 4);
        group.retain(2, 0, 3, (), 4);
        // Replacing the oldest sibling would free only one byte.
        group.retain(3, 0, 2, (), 5);
        assert_eq!(pool.stats().pressure, 1);
        assert_eq!(group.bytes(), 4);
        drop(window);
        group.retain(3, 0, 2, (), 5);
        assert_eq!(pool.stats().retained_bytes, 5);
        assert!(group.take(1, 0..1).is_none());
        group.retain(4, 0, 1, (), 2);
        assert_eq!(pool.stats().retained_bytes, 1);
        assert_eq!(group.take(4, 0..1), Some((0, ())));
        assert_eq!(pool.stats().retained_bytes, 0);
    }

    #[test]
    fn uncacheable_overflowing_speculation_is_discarded() {
        let pool = MemoryPool::new(8);
        let mut group = ReadGroup::new(&pool);
        group.retain(1, u64::MAX - 1, 2, (), 8);
        assert_eq!(group.bytes(), 0);
        group.retain(1, u64::MAX - 1, 1, (), 8);
        assert_eq!(group.take(1, u64::MAX - 1..u64::MAX), Some((0, ())));
    }

    #[test]
    fn siblings_obey_count_cursor_and_byte_limits() {
        let pool = MemoryPool::new(1024);
        let mut group = ReadGroup::new(&pool);
        group.retain(2, 0, 8, (), 32);
        let mut plan = group.batch(0, Some(16), 8, 28, 4);
        assert_eq!(plan.select(0, 100, 0), Some(16));
        assert_eq!(plan.select(1, 100, 1), None);
        assert_eq!(plan.select(2, 100, 0), None);
        assert_eq!(plan.select(3, 100, 0), Some(8));
        assert_eq!(plan.select(4, 100, 0), None);
        assert_eq!(plan.select(5, 4, 0), Some(4));
        assert!(plan.full());
        assert!(group.take(2, 0..9).is_none());
        assert_eq!(group.bytes(), 0);
        let mut plan = group.batch(0, None, 8, 32, 1);
        assert_eq!(plan.select(0, 20, 0), Some(20));
        assert!(plan.full());
    }
}
