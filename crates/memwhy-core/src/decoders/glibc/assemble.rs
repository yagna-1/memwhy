//! Putting the pieces together: correcting live blocks that are really
//! cached, and turning the counts into [`DecoderStats`].

use crate::decoder::Claim;
use crate::model::{ArenaStats, BucketKind, DecoderStats, SizeClass};

use super::caches::Cached;
use super::heap::{ClassAcc, Region};
use super::layout::{size_class_bound, size_class_index, SIZE_CLASSES};

/// A range inside a live block that is not live after all.
#[derive(Debug, Clone, Copy)]
pub(super) struct Override {
    pub addr: u64,
    pub len: u64,
    pub kind: BucketKind,
}

/// Splits live claims around the overrides. `claims` must be sorted by start.
/// Returns the new claims and the overrides that fitted inside a live block;
/// the others are dropped.
pub(super) fn apply_overrides(
    claims: Vec<Claim>,
    mut overrides: Vec<Override>,
) -> (Vec<Claim>, Vec<Override>) {
    overrides.sort_by_key(|o| o.addr);
    overrides.dedup_by_key(|o| o.addr);
    let mut out: Vec<Claim> = Vec::with_capacity(claims.len() + overrides.len());
    let mut applied = Vec::with_capacity(overrides.len());
    let mut oi = 0usize;
    let make = |start: u64, len: u64, kind: BucketKind| Claim {
        start,
        len,
        kind,
        owner: super::heap::OWNER,
    };
    for c in claims {
        if c.kind != BucketKind::Live {
            out.push(c);
            continue;
        }
        let mut pos = c.start;
        let end = c.end();
        while let Some(o) = overrides.get(oi) {
            if o.addr >= end {
                break;
            }
            oi += 1;
            let o_end = o.addr.saturating_add(o.len);
            if o.addr < pos || o_end > end {
                continue;
            }
            if o.addr > pos {
                out.push(make(pos, o.addr - pos, BucketKind::Live));
            }
            out.push(make(o.addr, o.len, o.kind));
            applied.push(*o);
            pos = o_end;
        }
        if pos < end {
            out.push(make(pos, end - pos, BucketKind::Live));
        }
    }
    (out, applied)
}

/// Turns overrides into [`Override`]s of one kind.
pub(super) fn overrides_of(chunks: &[Cached], kind: BucketKind) -> Vec<Override> {
    chunks
        .iter()
        .map(|c| Override {
            addr: c.addr,
            len: c.size,
            kind,
        })
        .collect()
}

/// Per-class totals while the decode is assembled.
pub(super) struct Tally {
    pub live: Vec<ClassAcc>,
    pub cached: Vec<ClassAcc>,
    pub free: Vec<ClassAcc>,
}

impl Tally {
    pub(super) fn new() -> Tally {
        Tally {
            live: vec![ClassAcc::default(); SIZE_CLASSES],
            cached: vec![ClassAcc::default(); SIZE_CLASSES],
            free: vec![ClassAcc::default(); SIZE_CLASSES],
        }
    }

    pub(super) fn add(dst: &mut [ClassAcc], src: &[ClassAcc]) {
        for (d, s) in dst.iter_mut().zip(src) {
            d.blocks += s.blocks;
            d.bytes += s.bytes;
        }
    }

    /// Moves one chunk from the live table to another table.
    pub(super) fn reclassify(&mut self, size: u64, to_cached: bool) {
        let class = size_class_index(size);
        if let Some(l) = self.live.get_mut(class) {
            l.blocks = l.blocks.saturating_sub(1);
            l.bytes = l.bytes.saturating_sub(size);
        }
        if to_cached {
            if let Some(c) = self.cached.get_mut(class) {
                c.blocks += 1;
                c.bytes += size;
            }
        }
    }
}

fn sum(t: &[ClassAcc]) -> (u64, u64) {
    t.iter()
        .fold((0, 0), |(b, n), c| (b + c.blocks, n + c.bytes))
}

/// Bytes per bucket kind inside `[start, end)` of a sorted claim list.
fn bytes_in(claims: &[Claim], start: u64, end: u64) -> [u64; 14] {
    let mut out = [0u64; 14];
    let lo = claims.partition_point(|c| c.end() <= start);
    for c in claims.iter().skip(lo) {
        if c.start >= end {
            break;
        }
        let a = c.start.max(start);
        let b = c.end().min(end);
        if let Some(slot) = out.get_mut(c.kind.index()) {
            *slot += b.saturating_sub(a);
        }
    }
    out
}

/// Builds the per-arena table.
pub(super) fn arena_stats(
    arenas: &[super::discover::Arena],
    regions: &[Region],
    claims: &[Claim],
) -> Vec<ArenaStats> {
    let mut out: Vec<ArenaStats> = arenas
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let mine: Vec<&Region> = regions.iter().filter(|r| r.arena == i).collect();
            let mut s = ArenaStats {
                address: a.addr,
                main: a.main,
                heaps: u32::try_from(mine.len()).unwrap_or(u32::MAX),
                system_bytes: a.system_mem,
                ..ArenaStats::default()
            };
            for r in mine {
                let b = bytes_in(claims, r.start, r.end);
                let get = |k: BucketKind| b.get(k.index()).copied().unwrap_or(0);
                s.live_bytes += get(BucketKind::Live);
                s.cached_bytes += get(BucketKind::CachedFree);
                s.free_bytes += get(BucketKind::Fragmented);
                s.top_bytes += get(BucketKind::UnusedTop);
            }
            s
        })
        .collect();
    out.sort_by_key(|a| {
        std::cmp::Reverse(a.live_bytes + a.cached_bytes + a.free_bytes + a.top_bytes)
    });
    out
}

/// Assembles the numbers the report shows.
pub(super) fn build_stats(tally: &Tally, top_bytes: u64, overhead_bytes: u64) -> DecoderStats {
    let (live_blocks, live_bytes) = sum(&tally.live);
    let (cached_blocks, cached_bytes) = sum(&tally.cached);
    let (free_blocks, free_bytes) = sum(&tally.free);
    let mut classes: Vec<SizeClass> = (0..SIZE_CLASSES)
        .filter_map(|i| {
            let l = tally.live.get(i).copied().unwrap_or_default();
            let c = tally.cached.get(i).copied().unwrap_or_default();
            let f = tally.free.get(i).copied().unwrap_or_default();
            if l.blocks + c.blocks + f.blocks == 0 {
                return None;
            }
            Some(SizeClass {
                size: size_class_bound(i),
                live_blocks: l.blocks,
                live_bytes: l.bytes,
                cached_blocks: c.blocks,
                cached_bytes: c.bytes,
                free_blocks: f.blocks,
                free_bytes: f.bytes,
            })
        })
        .collect();
    classes.sort_by_key(|c| std::cmp::Reverse(c.live_bytes + c.cached_bytes + c.free_bytes));
    DecoderStats {
        live_bytes,
        live_blocks,
        cached_bytes,
        cached_blocks,
        free_bytes,
        free_blocks,
        unused_top_bytes: top_bytes,
        overhead_bytes,
        arenas: Vec::new(),
        size_classes: classes,
        reclaimable_ranges: Vec::new(),
    }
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

    fn live(start: u64, len: u64) -> Claim {
        Claim {
            start,
            len,
            kind: BucketKind::Live,
            owner: "glibc",
        }
    }

    #[test]
    fn overrides_split_live_claims() {
        let claims = vec![live(100, 100)];
        let overrides = vec![
            Override {
                addr: 130,
                len: 20,
                kind: BucketKind::CachedFree,
            },
            Override {
                addr: 100,
                len: 10,
                kind: BucketKind::AllocatorOverhead,
            },
            Override {
                addr: 190,
                len: 50,
                kind: BucketKind::CachedFree,
            },
            Override {
                addr: 50,
                len: 10,
                kind: BucketKind::CachedFree,
            },
        ];
        let (out, applied) = apply_overrides(claims, overrides);
        let shape: Vec<_> = out.iter().map(|c| (c.start, c.len, c.kind)).collect();
        assert_eq!(
            shape,
            vec![
                (100, 10, BucketKind::AllocatorOverhead),
                (110, 20, BucketKind::Live),
                (130, 20, BucketKind::CachedFree),
                (150, 50, BucketKind::Live),
            ]
        );
        assert_eq!(applied.len(), 2);
    }

    #[test]
    fn overrides_never_touch_free_claims() {
        let claims = vec![Claim {
            start: 0,
            len: 100,
            kind: BucketKind::Fragmented,
            owner: "glibc",
        }];
        let (out, applied) = apply_overrides(
            claims,
            vec![Override {
                addr: 10,
                len: 10,
                kind: BucketKind::CachedFree,
            }],
        );
        assert_eq!(out.len(), 1);
        assert!(applied.is_empty());
    }
}
