//! Resolve overlapping physical chunks to non-overlapping logical reads.
//! Callers validate extents before planning. Sorted disjoint layouts
//! bypass this planner.
use super::pb::FileChunk;
use std::collections::BTreeSet;
use std::ops::Range;

#[derive(Debug)]
pub(super) struct Span<'a> {
    index: usize,
    pub chunk: &'a FileChunk,
    pub range: Range<u64>,
}

// Gzip and authenticated chunks require a complete GET. Merge visible pieces and apply
// winners oldest first, so all gaps between pieces are overwritten
// by the newer winners. Plain chunks can still use precise byte ranges.
pub(super) fn reads(chunks: &[FileChunk], window: Range<u64>) -> Vec<Span<'_>> {
    let mut spans = visible(chunks, window);
    let full = |s: &Span| s.chunk.is_compressed || !s.chunk.cipher_key.is_empty();
    if spans.iter().any(full) {
        spans.sort_unstable_by_key(|s| (s.chunk.modified_ts_ns, s.index, s.range.start));
        spans.dedup_by(|next, prev| {
            if next.index == prev.index && full(next) {
                prev.range.end = next.range.end;
                true
            } else {
                false
            }
        });
    }
    spans
}

fn visible(chunks: &[FileChunk], window: Range<u64>) -> Vec<Span<'_>> {
    let mut events = Vec::new();
    for (index, c) in chunks.iter().enumerate() {
        let offset = c.offset as u64;
        let start = offset.max(window.start);
        let end = (offset + c.size).min(window.end);
        if start < end {
            events.push((start, true, index));
            events.push((end, false, index));
        }
    }
    events.sort_unstable();
    // Match SeaweedFS Point.newerThan. A later input wins timestamp ties.
    let mut active = BTreeSet::<(i64, usize)>::new();
    let mut spans: Vec<Span<'_>> = Vec::new();
    let mut pos = window.start;
    for (at, start, index) in events {
        if at > pos
            && let Some(&(_, i)) = active.last()
        {
            let chunk = &chunks[i];
            if let Some(last) = spans.last_mut()
                && std::ptr::eq(last.chunk, chunk)
                && last.range.end == pos
            {
                last.range.end = at;
            } else {
                spans.push(Span {
                    index: i,
                    chunk,
                    range: pos..at,
                });
            }
        }
        let key = (chunks[index].modified_ts_ns, index);
        if start {
            active.insert(key);
        } else {
            active.remove(&key);
        }
        pos = at;
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gzip_base_downloaded_once_before_newer_patches() {
        let chunk = |offset, size, modified_ts_ns| FileChunk {
            offset,
            size,
            modified_ts_ns,
            is_compressed: true,
            ..Default::default()
        };
        let chunks = [
            chunk(2, 2, 3),
            chunk(0, 10, 1),
            chunk(1, 5, 2),
            chunk(7, 1, 1),
        ];
        let spans = reads(&chunks, 0..10);
        assert_eq!(spans.len(), 4);
        let mut out = [0; 10];
        for s in spans {
            out[s.range.start as usize..s.range.end as usize].fill(s.index);
        }
        assert_eq!(out, [1, 2, 0, 0, 2, 2, 1, 3, 1, 1]);
    }

    #[test]
    fn hidden_chunks_are_not_scheduled() {
        let chunk = |offset, size, modified_ts_ns| FileChunk {
            offset,
            size,
            modified_ts_ns,
            ..Default::default()
        };
        let chunks = [
            chunk(1, 2, 2),
            chunk(0, 8, 3),
            chunk(3, 3, 3),
            chunk(4, 1, 1),
        ];
        let spans = visible(&chunks, 1..7);
        assert_eq!(spans.len(), 3);
        for (span, (index, range)) in spans.iter().zip([(1, 1..3), (2, 3..6), (1, 6..7)]) {
            assert!(std::ptr::eq(span.chunk, &chunks[index]));
            assert_eq!(span.range, range);
        }
    }
    #[test]
    fn matches_byte_oracle_for_sparse_overwrites_and_clipped_ranges() {
        let mut seed = 327_u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            seed >> 32
        };
        for base in [0, 1_u64 << 34] {
            for _ in 0..200 {
                let mut chunks = vec![];
                for _ in 0..next() % 40 {
                    chunks.push(FileChunk {
                        offset: (base + next() % 64) as i64,
                        size: next() % 27,
                        modified_ts_ns: (next() % 5) as i64,
                        ..Default::default()
                    });
                }
                let window = base + next() % 32..base + 32 + next() % 60;
                let mut actual = vec![None; (window.end - window.start) as usize];
                for span in visible(&chunks, window.clone()) {
                    for pos in span.range {
                        assert!(
                            actual[(pos - window.start) as usize]
                                .replace(span.chunk)
                                .is_none()
                        );
                    }
                }
                for (pos, got) in window.zip(actual) {
                    let expected = chunks
                        .iter()
                        .filter(|c| (c.offset as u64..c.offset as u64 + c.size).contains(&pos))
                        .max_by_key(|c| c.modified_ts_ns);
                    assert_eq!(got, expected);
                }
            }
        }
    }
}
