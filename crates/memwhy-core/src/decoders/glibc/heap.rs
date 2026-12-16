//! Heap regions of an arena and the streaming walk over their chunks.
//!
//! A heap is read in bounded windows, never as a whole, and only the chunk
//! headers inside each window are looked at. A chunk is in use when the
//! `PREV_INUSE` bit of the chunk after it is set; chunks that sit in the
//! tcache or in fast bins look in use and are corrected afterwards by
//! `caches`.

use crate::decoder::{Claim, Target};
use crate::model::BucketKind;
use crate::proc::{MapPath, Mapping, Memory, MemoryExt};

use super::caches::tcache_layout_for;
use super::discover::Arena;
use super::layout::{
    align_up, chunk_size, size_class_index, word, CHUNK_ALIGN, FENCEPOST, HEAP_MAX_SIZE, MIN_CHUNK,
    PREV_INUSE, SIZE_CLASSES,
};

pub(super) const OWNER: &str = "glibc";

/// One run of chunks to walk.
#[derive(Debug, Clone)]
pub(super) struct Region {
    /// Index into the discovered arenas.
    pub arena: usize,
    /// Start of the heap header (heap_info and arena) or of the mapping.
    pub base: u64,
    /// Address of the first chunk.
    pub start: u64,
    /// End of the committed memory.
    pub end: u64,
    /// The top chunk when it lies in this region.
    pub top: Option<u64>,
    /// Region belongs to the main arena (grows with `brk`).
    pub main: bool,
}

/// Collects the regions of one arena. Remarks go into `notes`.
pub(super) fn regions_of(
    t: &Target,
    mem: &dyn Memory,
    index: usize,
    arena: &Arena,
    taken: &mut Vec<u64>,
    notes: &mut Vec<String>,
) -> Vec<Region> {
    if arena.never_used {
        return Vec::new();
    }
    if arena.main {
        return main_regions(t, index, arena, taken, notes);
    }
    let mask = !(HEAP_MAX_SIZE - 1);
    let first_heap = arena.addr & mask;
    let header_size = arena.addr.saturating_sub(first_heap);
    let mut out = Vec::new();
    let mut h = arena.top & mask;
    let mut guard = 0usize;
    while h != 0 && guard < t.limits.max_heaps_per_arena {
        guard += 1;
        let (ar_ptr, prev, size) =
            match (mem.read_u64(h), mem.read_u64(h + 8), mem.read_u64(h + 16)) {
                (Ok(a), Ok(p), Ok(s)) => (a, p, s),
                _ => {
                    notes.push(format!("heap at {h:#x} could not be read"));
                    break;
                }
            };
        if ar_ptr != arena.addr || !(4096..=HEAP_MAX_SIZE).contains(&size) {
            notes.push(format!(
                "heap at {h:#x} does not belong to its arena; skipped"
            ));
            break;
        }
        let Some(m) = t.mapping_at(h) else {
            notes.push(format!("heap at {h:#x} is not mapped"));
            break;
        };
        let end = (h + size).min(merged_end(t, m, false));
        let start = if h == first_heap {
            align_up(arena.addr + arena.layout.size, CHUNK_ALIGN)
        } else {
            align_up(h + header_size, CHUNK_ALIGN)
        };
        let top = (out.is_empty() && arena.top >= start && arena.top < end).then_some(arena.top);
        taken.push(h);
        out.push(Region {
            arena: index,
            base: h,
            start,
            end,
            top,
            main: false,
        });
        if prev == 0 || prev % HEAP_MAX_SIZE != 0 || prev == h {
            break;
        }
        h = prev;
    }
    out
}

/// Whether `next` carries on the heap that `m` belongs to. madvise, mlock,
/// `PR_SET_VMA_ANON_NAME` and similar calls split one heap into several
/// touching mappings that differ only in their flags, so a chunk can straddle
/// the boundary. Only private read-write memory with no file behind it joins.
fn continues(m: &Mapping, next: &Mapping, heap_only: bool) -> bool {
    let plain = |x: &Mapping| x.perms.read && x.perms.write && !x.perms.exec && !x.perms.shared;
    let kind_ok = if heap_only {
        matches!(next.path, MapPath::Heap)
    } else {
        matches!(next.path, MapPath::Heap) || next.is_anonymous_like()
    };
    next.start == m.end && plain(m) && plain(next) && kind_ok
}

/// End of the run of touching mappings that starts with `m`.
fn merged_end(t: &Target, m: &Mapping, heap_only: bool) -> u64 {
    let first = t
        .maps
        .partition_point(|x| x.end <= m.start)
        .saturating_add(1);
    let mut end = m.end;
    let mut last = m;
    for next in t.maps.iter().skip(first).take(t.limits.max_mappings) {
        if !continues(last, next, heap_only) {
            break;
        }
        end = next.end;
        last = next;
    }
    end
}

fn main_regions(
    t: &Target,
    index: usize,
    arena: &Arena,
    taken: &mut Vec<u64>,
    notes: &mut Vec<String>,
) -> Vec<Region> {
    let mut out = Vec::new();
    for m in t.maps.iter().filter(|m| matches!(m.path, MapPath::Heap)) {
        if taken.contains(&m.start) {
            continue;
        }
        let end = merged_end(t, m, true);
        // Every piece of a split heap is covered by the first one's region.
        taken.extend(
            t.maps
                .iter()
                .filter(|x| matches!(x.path, MapPath::Heap) && x.start >= m.start && x.end <= end)
                .map(|x| x.start),
        );
        let top = (arena.top >= m.start && arena.top < end).then_some(arena.top);
        out.push(Region {
            arena: index,
            base: m.start,
            start: m.start,
            end,
            top,
            main: true,
        });
    }
    let top_in_region = out.iter().any(|r| r.top.is_some());
    if !top_in_region {
        // brk could not grow, so glibc continued in a plain mapping.
        match t.mapping_at(arena.top) {
            Some(m) if m.perms.read && m.perms.write && !taken.contains(&m.start) => {
                taken.push(m.start);
                notes.push(
                    "the main arena continues in an ordinary mapping instead of [heap]".to_string(),
                );
                let end = merged_end(t, m, false);
                out.push(Region {
                    arena: index,
                    base: m.start,
                    start: m.start,
                    end,
                    top: Some(arena.top),
                    main: true,
                });
            }
            _ => {}
        }
    }
    out
}

/// Earlier regions of a main arena that could not grow with brk. Each time
/// brk failed, glibc mapped a new region and closed the old one with two
/// fence posts, so a private read-write anonymous mapping that ends in that
/// pattern and starts with a plausible chunk belongs to the arena. Mappings
/// that are already taken (heaps of thread arenas) are left out.
pub(super) fn fenced_regions(
    t: &Target,
    mem: &dyn Memory,
    index: usize,
    taken: &[u64],
    known: &[Region],
) -> Vec<Region> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while let Some(m) = t.maps.get(i) {
        let end = merged_end(t, m, false);
        // Skip past every mapping merged into this run.
        let next = t.maps.partition_point(|x| x.start < end);
        i = next.max(i + 1);
        let plain = m.perms.read && m.perms.write && !m.perms.exec && !m.perms.shared;
        if !plain
            || !m.is_anonymous_like()
            || taken.contains(&m.start)
            || known.iter().any(|r| r.start < end && m.start < r.end)
            || end - m.start < 4096
        {
            continue;
        }
        let (Ok(first), Ok(f1), Ok(f2)) = (
            mem.read_u64(m.start + 8),
            mem.read_u64(end - 24),
            mem.read_u64(end - 8),
        ) else {
            continue;
        };
        let size = chunk_size(first);
        let fence_pair = chunk_size(f1) == FENCEPOST
            && f1 & PREV_INUSE != 0
            && chunk_size(f2) <= FENCEPOST
            && f2 & PREV_INUSE != 0;
        if fence_pair && size >= MIN_CHUNK && size % CHUNK_ALIGN == 0 && m.start + size <= end {
            out.push(Region {
                arena: index,
                base: m.start,
                start: m.start,
                end,
                top: None,
                main: true,
            });
        }
        if out.len() >= 4096 {
            break;
        }
    }
    out
}

/// Totals for one size class.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ClassAcc {
    pub blocks: u64,
    pub bytes: u64,
}

/// Everything one walk of one region produced.
#[derive(Debug)]
pub(super) struct WalkResult {
    /// Claims in address order.
    pub claims: Vec<Claim>,
    /// Free chunks that sit in the normal bins, as `(address, size)`.
    pub free_chunks: Vec<(u64, u64)>,
    /// In-use chunks whose size matches a tcache structure.
    pub tcache_candidates: Vec<(u64, u64)>,
    /// Chunks in use, by size class.
    pub live: Vec<ClassAcc>,
    /// Free chunks between live blocks, by size class.
    pub free: Vec<ClassAcc>,
    /// Bytes the walk could not decode.
    pub bad_bytes: u64,
    /// Bytes in the unused top chunk.
    pub top_bytes: u64,
    /// Bytes in fence posts.
    pub fence_bytes: u64,
    /// The walk stopped because a limit was reached.
    pub truncated: bool,
}

impl WalkResult {
    fn new() -> WalkResult {
        WalkResult {
            claims: Vec::new(),
            free_chunks: Vec::new(),
            tcache_candidates: Vec::new(),
            live: vec![ClassAcc::default(); SIZE_CLASSES],
            free: vec![ClassAcc::default(); SIZE_CLASSES],
            bad_bytes: 0,
            top_bytes: 0,
            fence_bytes: 0,
            truncated: false,
        }
    }

    fn push(&mut self, start: u64, len: u64, kind: BucketKind) {
        if len == 0 {
            return;
        }
        if let Some(last) = self.claims.last_mut() {
            if last.end() == start && last.kind == kind {
                last.len += len;
                return;
            }
        }
        self.claims.push(Claim {
            start,
            len,
            kind,
            owner: OWNER,
        });
    }
}

/// A sliding window over target memory. It starts small and grows while the
/// walk moves forward, and shrinks back when the walk has to jump, so a
/// heap of a few huge blocks is not read in full.
struct Window<'a> {
    mem: &'a dyn Memory,
    buf: Vec<u8>,
    base: u64,
    len: usize,
    grow: usize,
    max: usize,
}

const FIRST_WINDOW: usize = 4096;

/// A top chunk that ends less than a page before the end of its mapping owns
/// the rest: brk heaps end at the break, which is not page aligned.
const TOP_TAIL_SLACK: u64 = 4096;

impl<'a> Window<'a> {
    fn new(mem: &'a dyn Memory, max: usize) -> Window<'a> {
        Window {
            mem,
            buf: Vec::new(),
            base: 0,
            len: 0,
            grow: FIRST_WINDOW,
            max: max.max(FIRST_WINDOW),
        }
    }

    /// Makes `[addr, addr + need)` available. `limit` is the end of the
    /// region; the window never reads past it.
    fn ensure(&mut self, addr: u64, need: usize, limit: u64) -> bool {
        let win_end = self.base + self.len as u64;
        if addr >= self.base && addr + need as u64 <= win_end {
            return true;
        }
        // A small hop past the end of the window is still the same walk. A
        // hop longer than the window means the heap holds big blocks and the
        // bytes in between need not be read.
        let continuing = addr >= self.base
            && addr.saturating_sub(win_end) <= u64::try_from(self.grow).unwrap_or(0);
        self.grow = if continuing {
            (self.grow.saturating_mul(2)).min(self.max)
        } else {
            FIRST_WINDOW
        };
        let room = usize::try_from(limit.saturating_sub(addr)).unwrap_or(usize::MAX);
        let want = self.grow.min(room).max(need.min(room));
        if self.buf.len() < want {
            self.buf.resize(want, 0);
        }
        let Some(slice) = self.buf.get_mut(..want) else {
            return false;
        };
        let got = self.mem.read_prefix(addr, slice);
        self.base = addr;
        self.len = got;
        got >= need
    }

    fn word_at(&self, addr: u64) -> Option<u64> {
        let off = usize::try_from(addr.checked_sub(self.base)?).ok()?;
        if off.checked_add(8)? > self.len {
            return None;
        }
        Some(word(&self.buf, off as u64))
    }
}

/// Walks one region from its first chunk to the top chunk or the end.
pub(super) fn walk_region(
    t: &Target,
    mem: &dyn Memory,
    region: &Region,
    top: Option<u64>,
) -> WalkResult {
    let mut top = top;
    let mut out = WalkResult::new();
    let end = region.end;
    let mut w = Window::new(mem, t.limits.read_chunk);
    let mut a = region.start;
    // The chunk whose in-use state is decided by the next header.
    let mut pending: Option<(u64, u64)> = None;
    let mut steps = 0u64;
    // The previous chunk was the first of a pair of fence posts.
    let mut after_fence = false;

    macro_rules! settle {
        ($prev:expr, $used:expr) => {{
            let (pa, ps): (u64, u64) = $prev;
            let class = size_class_index(ps);
            if $used {
                out.push(pa, ps, BucketKind::Live);
                if let Some(c) = out.live.get_mut(class) {
                    c.blocks += 1;
                    c.bytes += ps;
                }
                if tcache_layout_for(ps).is_some() {
                    out.tcache_candidates.push((pa, ps));
                }
            } else {
                out.push(pa, ps, BucketKind::Fragmented);
                if let Some(c) = out.free.get_mut(class) {
                    c.blocks += 1;
                    c.bytes += ps;
                }
                match out.free_chunks.last_mut() {
                    Some(l) if l.0 + l.1 == pa => l.1 += ps,
                    _ => out.free_chunks.push((pa, ps)),
                }
            }
        }};
    }

    loop {
        if top == Some(a) {
            if let Some(p) = pending.take() {
                settle!(p, true);
            }
            // The top chunk normally runs to the end of the region. When the
            // main arena could not grow with brk it continues in a mapping
            // that earlier mappings of the arena sit right behind, so more
            // chunks follow the top chunk.
            let top_end = w
                .ensure(a + 8, 8, end)
                .then(|| w.word_at(a + 8))
                .flatten()
                .map(chunk_size)
                .filter(|s| *s >= MIN_CHUNK && s % CHUNK_ALIGN == 0)
                .and_then(|s| a.checked_add(s))
                .filter(|e| *e <= end && end - *e >= TOP_TAIL_SLACK);
            let stop = top_end.unwrap_or(end);
            out.push(a, stop.saturating_sub(a), BucketKind::UnusedTop);
            out.top_bytes += stop.saturating_sub(a);
            if top_end.is_none() {
                return out;
            }
            top = None;
            a = stop;
            continue;
        }
        if a >= end {
            if let Some(p) = pending.take() {
                settle!(p, true);
            }
            return out;
        }
        steps += 1;
        if steps > t.limits.max_walk_steps || (steps % 4096 == 0 && t.limits.expired()) {
            out.truncated = true;
            if let Some(p) = pending.take() {
                settle!(p, true);
            }
            out.push(a, end.saturating_sub(a), BucketKind::Unknown);
            out.bad_bytes += end.saturating_sub(a);
            return out;
        }
        if out.claims.len() >= t.limits.max_claims {
            out.truncated = true;
            if let Some(p) = pending.take() {
                settle!(p, true);
            }
            out.push(a, end.saturating_sub(a), BucketKind::Unknown);
            out.bad_bytes += end.saturating_sub(a);
            return out;
        }
        let field = if w.ensure(a + 8, 8, end) {
            w.word_at(a + 8)
        } else {
            None
        };
        // Fence posts close a heap that was outgrown: one of 16 bytes, then
        // one whose size field is zero.
        let size = field.map(|f| match chunk_size(f) {
            0 if after_fence || end.saturating_sub(a) == FENCEPOST => FENCEPOST,
            s => s,
        });
        let valid = match (field, size) {
            (Some(_), Some(s)) => {
                let straddles_top = top.is_some_and(|ta| a < ta && a.saturating_add(s) > ta);
                let fits = a.checked_add(s).is_some_and(|e| e <= end);
                let regular = s >= MIN_CHUNK && s % CHUNK_ALIGN == 0;
                let fence = s == FENCEPOST;
                fits && !straddles_top && (regular || fence)
            }
            _ => false,
        };
        let (Some(field), Some(size), true) = (field, size, valid) else {
            if let Some(p) = pending.take() {
                settle!(p, true);
            }
            out.push(a, end.saturating_sub(a), BucketKind::Unknown);
            out.bad_bytes += end.saturating_sub(a);
            return out;
        };
        if let Some(p) = pending.take() {
            settle!(p, field & PREV_INUSE != 0);
        }
        after_fence = size == FENCEPOST && !after_fence;
        if size == FENCEPOST {
            out.push(a, size, BucketKind::AllocatorOverhead);
            out.fence_bytes += size;
        } else {
            pending = Some((a, size));
        }
        a += size;
    }
}
