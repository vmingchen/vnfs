//! Read policies for fixed headers and contiguous byte windows.
use super::ReadWindow;
use std::ops::Range;

/// How to maintain the resident range for a single open.
#[derive(Clone, Copy, Debug)]
pub enum RangePolicy {
    /// Keep only the first block. Reads beyond it go to the source.
    Header,
    /// Extend adjacent bytes in either direction. Trim old bytes on forward reads.
    Bytes { trim: bool },
}

/// A source range and the minimum exclusive end that must be reached
/// before appending an existing suffix or installing a complete header.
#[derive(Debug, PartialEq)]
pub struct RangePlan {
    pub fetch: Range<u64>,
    pub required_end: u64,
}

impl<T> ReadWindow<T> {
    /// Offsets covered by the retained payload.
    pub fn extent(&self) -> Range<u64> {
        self.range.clone()
    }

    /// Suggest one asynchronous read just past the current window.
    /// Wait for a sequential hit before speculating. The caller owns
    /// scheduling and must discard failed or superseded work.
    pub fn prefetch(&self, consumed: u64, size: u64, limit: u64) -> Option<Range<u64>> {
        let start = self.range.end;
        if consumed <= self.range.start || consumed > start || start >= size {
            return None;
        }
        let length = (start - self.range.start)
            .saturating_mul(2)
            .min(limit)
            .min(self.pool.available())
            .min(size - start);
        (length > 0).then_some(start..start + length)
    }

    /// Plan one size-clamped read within the caller's allocation limit.
    /// An empty fetch means the demand is already resident.
    pub fn plan_range(
        &self,
        policy: RangePolicy,
        demand: Range<u64>,
        size: u64,
        block: u64,
        limit: u64,
    ) -> RangePlan {
        let hit = self.covers(demand.clone());
        self.pool.record(hit);
        let (start, end) = (demand.start, demand.end);
        let direct = |fetch: Range<u64>| RangePlan {
            required_end: fetch.start,
            fetch,
        };
        if demand.is_empty() || hit {
            return direct(start..start);
        }
        match policy {
            RangePolicy::Header => {
                let boundary = block.min(size);
                if start >= boundary {
                    return direct(demand);
                }
                if self.range.start == 0 && self.range.end == boundary {
                    return direct(boundary..end);
                }
                if end.max(boundary) > limit {
                    return direct(demand);
                }
                RangePlan {
                    fetch: 0..end.max(boundary),
                    required_end: boundary,
                }
            }
            RangePolicy::Bytes { .. } => {
                // A short prepend cannot be concatenated with the old suffix.
                if start < self.range.start
                    && end <= self.range.end
                    && self.range.end - end <= block
                    && self.range.start - start <= limit
                {
                    return RangePlan {
                        fetch: start..self.range.start,
                        required_end: self.range.start,
                    };
                }
                let lo = if self.range.contains(&start) {
                    self.range.end
                } else {
                    start
                };
                let hi = end
                    .saturating_add(block)
                    .min(size)
                    .min(lo.saturating_add(limit));
                direct(lo..hi)
            }
        }
    }

    /// Choose the range to keep after a successful fill. Only adjacent
    /// responses can extend the old window. The returned interval may cover
    /// part of both buffers and is always contiguous.
    pub fn retain_range(&self, policy: RangePolicy, fill: Range<u64>, block: u64) -> Range<u64> {
        if fill.is_empty() {
            return 0..0;
        }
        match policy {
            RangePolicy::Header => {
                if fill.start == 0 {
                    0..block.min(fill.end)
                } else {
                    0..0
                }
            }
            RangePolicy::Bytes { trim } => {
                let mut keep = fill.clone();
                if self.range.end == fill.start {
                    keep.start = self.range.start
                }
                if self.range.start == fill.end {
                    keep.end = self.range.end
                }
                let capacity = self
                    .pool
                    .available()
                    .saturating_add(self.range.end - self.range.start);
                if keep.end - keep.start > capacity {
                    keep = fill.clone()
                }
                if trim && keep.end - keep.start > block.saturating_mul(2) {
                    if fill.start < self.range.start {
                        keep.end = keep.start.saturating_add(block.saturating_mul(2))
                    } else {
                        keep.start = keep.end.saturating_sub(block.saturating_mul(2))
                    }
                }
                keep
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryPool;
    #[test]
    fn header_bypasses_outside_and_respects_limit() {
        let mut w = ReadWindow::new(&MemoryPool::new(64));
        let p = RangePolicy::Header;
        assert_eq!(w.plan_range(p, 3..5, 16, 8, 16).fetch, 0..8);
        assert_eq!(w.plan_range(p, 5..10, 16, 8, 5).fetch, 5..10);
        w.fill(0, 8, ());
        assert_eq!(w.plan_range(p, 5..10, 16, 8, 5).fetch, 8..10);
        assert!(w.retain_range(p, 8..10, 8).is_empty());
    }
    #[test]
    fn prepend_and_trim_never_bridge_a_short_read() {
        let mut w = ReadWindow::new(&MemoryPool::new(64));
        w.fill(8, 8, ());
        let p = RangePolicy::Bytes { trim: true };
        assert_eq!(
            w.plan_range(p, 0..12, 32, 8, 16),
            RangePlan {
                fetch: 0..8,
                required_end: 8
            }
        );
        assert_eq!(w.retain_range(p, 0..5, 8), 0..5);
        assert_eq!(w.retain_range(p, 0..8, 8), 0..16);
        assert_eq!(w.retain_range(p, 16..32, 8), 16..32);
        assert_eq!(
            w.retain_range(RangePolicy::Bytes { trim: false }, 16..32, 8),
            8..32
        );
        assert_eq!(w.plan_range(p, 0..4, 32, 8, 4).fetch, 0..4);
    }
}

/// Immutable caller-provided parts or an eager whole-file snapshot.
/// The payloads are required inputs, separate from evictable read-ahead.
pub struct Regions<T>(Vec<(Range<u64>, T)>);

impl<T> Regions<T> {
    /// Sort and validate non-overlapping regions. The caller supplies the
    /// actual length of each payload. Empty ranges carry no data.
    pub fn new(mut parts: Vec<(Range<u64>, T)>, len: impl Fn(&T) -> usize) -> Option<Self> {
        parts.sort_unstable_by_key(|p| p.0.start);
        let mut end = 0;
        for (r, data) in &parts {
            if r.end.checked_sub(r.start)? != len(data) as u64 {
                return None;
            }
            if r.is_empty() {
                continue;
            }
            if r.start < end {
                return None;
            }
            end = r.end;
        }
        parts.retain(|p| !p.0.is_empty());
        Some(Self(parts))
    }

    /// Visit resident bytes in order. Missing spans after a known start
    /// may be zero-filled unless strict coverage was requested.
    pub fn visit(
        &self,
        demand: Range<u64>,
        strict: bool,
        mut copy: impl FnMut(usize, &T, Range<usize>),
    ) -> bool {
        if demand.is_empty() {
            return true;
        }
        let index = self.0.partition_point(|p| p.0.end <= demand.start);
        let mut cursor = demand.start;
        for (range, data) in &self.0[index..] {
            if range.start > cursor && (strict || cursor == demand.start) {
                return false;
            }
            if range.start >= demand.end {
                break;
            }
            let start = range.start.max(cursor);
            let end = range.end.min(demand.end);
            copy(
                (start - demand.start) as usize,
                data,
                (start - range.start) as usize..(end - range.start) as usize,
            );
            cursor = end;
            if cursor == demand.end {
                return true;
            }
        }
        !strict && cursor > demand.start
    }
}

#[test]
fn known_regions_do_not_shift_data_across_holes() {
    let regions = Regions::new(vec![(5..7, b"ef"), (0..2, b"ab"), (2..4, b"cd")], |b| {
        b.len()
    })
    .unwrap();
    let mut output = [0; 6];
    assert!(regions.visit(1..7, false, |at, b, r| {
        output[at..at + r.len()].copy_from_slice(&b[r])
    }));
    assert_eq!(&output, b"bcd\0ef");
    assert!(!regions.visit(1..7, true, |_, _, _| {}));
    assert!(!regions.visit(4..6, false, |_, _, _| {}));
    assert!(Regions::new(vec![(0..2, &b"ab"[..]), (1..1, b"")], |b| b.len()).is_some());
    assert!(Regions::new(vec![(0..2, b"ab"), (1..3, b"bc")], |b| b.len()).is_none());
    assert!(Regions::new(vec![(1..4, b"ab")], |b| b.len()).is_none());
}

#[test]
fn prefetch_respects_size_capacity_and_demand() {
    let pool = crate::memory::MemoryPool::new(12);
    let mut window = ReadWindow::new(&pool);
    window.fill(10, 5, ());
    assert_eq!(window.prefetch(10, 40, 20), None);
    assert_eq!(window.prefetch(12, 40, 20), Some(15..22));
    assert_eq!(window.prefetch(15, 40, 3), Some(15..18));
    assert_eq!(window.prefetch(15, 16, 3), Some(15..16));
    assert_eq!(window.prefetch(15, 15, 3), None);
}
