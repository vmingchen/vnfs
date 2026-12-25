//! Missing-range planning for a caller-owned persistent sparse file.
use std::ops::Range;

/// Only complete fills may be marked resident. When full blocks exceed the
/// byte budget, read exact gaps and leave the validity map unchanged.
#[derive(Debug, PartialEq)]
pub struct SparsePlan {
    pub gaps: Vec<Range<u64>>,
    pub hits: u64,
    pub publish: bool,
}

impl SparsePlan {
    /// Coalesce adjacent missing blocks, respecting the exclusive end and
    /// the short last block. The caller validates the returned-data budget.
    pub fn plan<E>(
        demand: Range<u64>,
        size: u64,
        unit: std::num::NonZeroU64,
        limit: u64,
        mut resident: impl FnMut(u64) -> Result<bool, E>,
    ) -> Result<Self, E> {
        let mut result = Self {
            gaps: Vec::new(),
            hits: 0,
            publish: true,
        };
        let unit = unit.get();
        if demand.is_empty() || demand.start >= size {
            return Ok(result);
        }
        for block in demand.start / unit..demand.end.min(size).div_ceil(unit) {
            if resident(block)? {
                result.hits += 1;
                continue;
            }
            let start = block * unit;
            let end = start.saturating_add(unit).min(size);
            if let Some(last) = result.gaps.last_mut()
                && last.end == start
            {
                last.end = end;
            } else {
                result.gaps.push(start..end);
            }
        }
        let bytes: u64 = result.gaps.iter().map(|r| r.end - r.start).sum();
        if bytes > limit {
            result.publish = false;
            for gap in &mut result.gaps {
                gap.start = gap.start.max(demand.start);
                gap.end = gap.end.min(demand.end);
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sparse_boundaries_and_budget() {
        let plan = |range, limit| {
            SparsePlan::plan(range, 19, 4.try_into().unwrap(), limit, |b| {
                Ok::<_, ()>(b == 2)
            })
            .unwrap()
        };
        assert_eq!(plan(1..18, 15).gaps, vec![0..8, 12..19]);
        let clipped = plan(1..18, 14);
        assert!(!clipped.publish);
        assert_eq!(clipped.gaps, vec![1..8, 12..18]);
        assert_eq!(clipped.hits, 1);
        assert!(plan(8..12, 4).gaps.is_empty());
        assert!(plan(9..9, 1).gaps.is_empty());
        assert!(plan(19..25, 1).gaps.is_empty());
    }
}
