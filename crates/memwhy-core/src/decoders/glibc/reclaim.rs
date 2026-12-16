//! Predicts what `malloc_trim(0)` would give back.
//!
//! `malloc_trim` first merges fast-bin chunks with their free neighbours,
//! then returns every whole page inside a free chunk, leaving the 48-byte
//! chunk header in place, and finally shrinks the main heap's `brk` by the
//! whole pages of its top chunk. This module reproduces those steps on the
//! chunk lists; the core then counts which of those pages are resident.

use crate::model::ByteRange;

use super::caches::Cached;
use super::layout::{align_down, align_up};

/// Bytes of chunk header glibc keeps when it releases the inside of a free chunk.
const KEPT_HEADER: u64 = 48;
/// `MINSIZE`, kept in the top chunk when `brk` shrinks, plus one.
const TOP_KEEP: u64 = 33;

/// Computes the page ranges `malloc_trim` would release.
///
/// `free_chunks` are free chunks in the normal bins; `fast` are fast-bin
/// chunks; `tops` are `(top chunk, end of heap)` of the main arena.
pub(super) fn reclaimable_ranges(
    free_chunks: &[(u64, u64)],
    fast: &[Cached],
    tops: &[(u64, u64)],
    page: u64,
) -> Vec<ByteRange> {
    let mut runs: Vec<(u64, u64)> = free_chunks
        .iter()
        .copied()
        .chain(fast.iter().map(|c| (c.addr, c.size)))
        .collect();
    runs.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(runs.len());
    for (a, s) in runs {
        match merged.last_mut() {
            Some(l) if l.0 + l.1 >= a => {
                let end = (l.0 + l.1).max(a + s);
                l.1 = end - l.0;
            }
            _ => merged.push((a, s)),
        }
    }
    let mut out = Vec::new();
    for (top, end) in tops {
        // A free run that touches the top chunk becomes part of it.
        let start = match merged.iter().position(|(a, s)| a + s == *top) {
            Some(i) => {
                let (a, _) = merged.remove(i);
                a
            }
            None => *top,
        };
        let first = align_up(start.saturating_add(TOP_KEEP), page);
        let last = align_down(*end, page);
        if first < last {
            out.push(ByteRange {
                start: first,
                len: last - first,
            });
        }
    }
    for (a, s) in merged {
        let first = align_up(a.saturating_add(KEPT_HEADER), page);
        let last = align_down(a.saturating_add(s), page);
        if first < last {
            out.push(ByteRange {
                start: first,
                len: last - first,
            });
        }
    }
    out.sort_by_key(|r| r.start);
    out
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]
mod tests {
    use super::*;

    #[test]
    fn whole_pages_inside_a_free_chunk_are_reclaimable() {
        let r = reclaimable_ranges(&[(0x1010, 0x4000)], &[], &[], 4096);
        // Header keeps 0x1010..0x1040, so the first full page starts at 0x2000;
        // the chunk ends at 0x5010, so the last full page ends at 0x5000.
        assert_eq!(
            r,
            vec![ByteRange {
                start: 0x2000,
                len: 0x3000
            }]
        );
    }

    #[test]
    fn small_chunks_give_nothing() {
        assert!(reclaimable_ranges(&[(0x1010, 0xff0)], &[], &[], 4096).is_empty());
    }

    #[test]
    fn fast_chunks_merge_with_free_neighbours() {
        // Two fast chunks of 0x20 sit between two free chunks: together they
        // form one big free run.
        let fast = [
            Cached {
                addr: 0x3000,
                size: 0x20,
            },
            Cached {
                addr: 0x3020,
                size: 0x20,
            },
        ];
        let r = reclaimable_ranges(&[(0x1000, 0x2000), (0x3040, 0x2000)], &fast, &[], 4096);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].start, 0x2000);
        assert_eq!(r[0].start + r[0].len, 0x5000);
    }

    #[test]
    fn top_chunk_of_main_heap_is_trimmed_after_merging_the_free_run_before_it() {
        let r = reclaimable_ranges(&[(0x10000, 0x2000)], &[], &[(0x12000, 0x40000)], 4096);
        // The free run touches top, so top starts at 0x10000.
        assert_eq!(
            r,
            vec![ByteRange {
                start: 0x11000,
                len: 0x40000 - 0x11000
            }]
        );
    }
}
