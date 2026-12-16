//! Freed blocks that look in use: fast bins and the per-thread tcache.
//!
//! Both are singly linked lists threaded through the freed chunks. Since
//! glibc 2.32 the link is mangled with the address it is stored at ("safe
//! linking"); whether it is mangled is decided from the data, not from the
//! version, because distributions backport it.

use crate::decoder::Target;
use crate::proc::{Memory, MemoryExt};

use super::discover::Arena;
use super::heap::Region;
use super::layout::{
    chunk_size, half, word, SlotMeaning, TcacheLayout, MIN_CHUNK, NFASTBINS, TCACHE_LAYOUTS,
};

/// A freed chunk found in a cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Cached {
    /// Chunk address (not the user pointer).
    pub addr: u64,
    /// Chunk size.
    pub size: u64,
}

/// How list links are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Linking {
    /// Plain pointers.
    Raw,
    /// Pointers XOR-ed with the address they are stored at, shifted by 12.
    Safe,
}

impl Linking {
    /// The real next pointer of a link stored at `pos` with raw value `raw`.
    pub(super) fn reveal(self, pos: u64, raw: u64) -> u64 {
        match self {
            Linking::Raw => raw,
            Linking::Safe => (pos >> 12) ^ raw,
        }
    }
}

/// Addresses inside any decoded heap region.
pub(super) struct RegionIndex {
    spans: Vec<(u64, u64)>,
}

impl RegionIndex {
    pub(super) fn new(regions: &[Region]) -> RegionIndex {
        let mut spans: Vec<(u64, u64)> = regions.iter().map(|r| (r.start, r.end)).collect();
        spans.sort_unstable();
        RegionIndex { spans }
    }

    pub(super) fn contains(&self, addr: u64) -> bool {
        let idx = self.spans.partition_point(|s| s.1 <= addr);
        self.spans.get(idx).is_some_and(|s| s.0 <= addr)
    }
}

/// What the cache scan found.
#[derive(Debug, Default)]
pub(super) struct CacheScan {
    /// Chunks in fast bins.
    pub fast: Vec<Cached>,
    /// Chunks in tcache bins.
    pub tcache: Vec<Cached>,
    /// Chunks that hold a `tcache_perthread_struct`.
    pub tcache_structs: Vec<Cached>,
    /// Entries that failed validation and were ignored.
    pub rejected: u64,
    /// A list was cut short by a limit or a cycle.
    pub truncated: bool,
}

/// Detects whether links are mangled by trying both readings on samples.
pub(super) fn detect_linking(
    samples: &[(u64, u64)],
    index: &RegionIndex,
    version_hint_safe: bool,
) -> Linking {
    let valid = |v: u64| v == 0 || (v % 16 == 0 && index.contains(v));
    let (mut raw_ok, mut safe_ok) = (0u32, 0u32);
    for (pos, raw) in samples {
        if valid(Linking::Raw.reveal(*pos, *raw)) {
            raw_ok += 1;
        }
        if valid(Linking::Safe.reveal(*pos, *raw)) {
            safe_ok += 1;
        }
    }
    match safe_ok.cmp(&raw_ok) {
        std::cmp::Ordering::Greater => Linking::Safe,
        std::cmp::Ordering::Less => Linking::Raw,
        std::cmp::Ordering::Equal if version_hint_safe => Linking::Safe,
        std::cmp::Ordering::Equal => Linking::Raw,
    }
}

/// Reads the first link of every non-empty fast bin and tcache bin. These
/// samples decide the linking style.
pub(super) fn link_samples(
    mem: &dyn Memory,
    index: &RegionIndex,
    arenas: &[Arena],
    tcache_heads: &[u64],
) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for a in arenas {
        for head in a.fastbins.iter().filter(|h| **h != 0) {
            if let Ok(raw) = mem.read_u64(head + 16) {
                out.push((head + 16, raw));
            }
        }
    }
    // Candidates include ordinary blocks that happen to have the size of a
    // tcache structure, so only heads that point into a heap are read.
    for e in tcache_heads.iter().filter(|e| index.contains(**e)) {
        if let Ok(raw) = mem.read_u64(*e) {
            out.push((*e, raw));
        }
    }
    out
}

/// Follows one list. `first` is the chunk address of the first element,
/// `expect` returns the chunk size the bin must hold, `next_pos` converts a
/// chunk address to the address of its link.
struct ListWalk<'a> {
    mem: &'a dyn Memory,
    index: &'a RegionIndex,
    linking: Linking,
    max_steps: u64,
}

impl ListWalk<'_> {
    /// Walks a list whose elements must all be chunks of size `expect`.
    /// `user_ptrs` is true for tcache lists, whose links point at user
    /// pointers (chunk + 16) rather than chunks.
    fn run(
        &self,
        first: u64,
        expect: &dyn Fn(u64) -> bool,
        user_ptrs: bool,
        scan: &mut CacheScan,
        out: &mut Vec<Cached>,
    ) {
        let adj = if user_ptrs { 16 } else { 0 };
        let mut cur = first;
        let mut steps = 0u64;
        // Brent's cycle detection: compare against a checkpoint that moves
        // at powers of two.
        let (mut checkpoint, mut power) = (u64::MAX, 1u64);
        loop {
            if cur == 0 {
                return;
            }
            let chunk = cur.wrapping_sub(adj);
            if cur < adj || chunk % 16 != 0 || !self.index.contains(chunk) {
                scan.rejected += 1;
                return;
            }
            if cur == checkpoint || steps >= self.max_steps {
                scan.truncated = true;
                return;
            }
            steps += 1;
            if steps == power {
                checkpoint = cur;
                power = power.saturating_mul(2);
            }
            let mut hdr = [0u8; 16];
            if self.mem.read_exact_at(chunk + 8, &mut hdr).is_err() {
                scan.rejected += 1;
                return;
            }
            let size = chunk_size(word(&hdr, 0));
            if size < MIN_CHUNK || !expect(size) {
                scan.rejected += 1;
                return;
            }
            out.push(Cached { addr: chunk, size });
            let pos = chunk + 16;
            // A tcache link already holds the next user pointer, a fast bin
            // link the next chunk pointer; `adj` accounts for the difference.
            cur = self.linking.reveal(pos, word(&hdr, 8));
        }
    }
}

impl ListWalk<'_> {
    /// Like [`ListWalk::run`], but the head is read afresh on every attempt.
    /// A running program pops and pushes at the head of a list, so a head read
    /// earlier may be a chunk that has since been handed out and overwritten.
    /// A list that hits an invalid entry is read again, and the longest clean
    /// attempt is kept.
    fn run_fresh(
        &self,
        read_head: &dyn Fn() -> Option<u64>,
        expect: &dyn Fn(u64) -> bool,
        user_ptrs: bool,
        retries: u32,
        scan: &mut CacheScan,
        out: &mut Vec<Cached>,
    ) {
        let mut best: Option<(CacheScan, Vec<Cached>)> = None;
        for _ in 0..=retries {
            let Some(first) = read_head().filter(|h| *h != 0) else {
                return;
            };
            let mut local = CacheScan::default();
            let mut found = Vec::new();
            self.run(first, expect, user_ptrs, &mut local, &mut found);
            if local.rejected == 0 || local.truncated {
                scan.truncated |= local.truncated;
                out.extend(found);
                return;
            }
            if best.as_ref().is_none_or(|(_, b)| found.len() > b.len()) {
                best = Some((local, found));
            }
        }
        if let Some((local, found)) = best {
            scan.rejected += local.rejected;
            out.extend(found);
        }
    }
}

/// Walks the fast bins of every arena.
pub(super) fn scan_fastbins(
    t: &Target,
    mem: &dyn Memory,
    arenas: &[Arena],
    index: &RegionIndex,
    linking: Linking,
    scan: &mut CacheScan,
) {
    let walk = ListWalk {
        mem,
        index,
        linking,
        max_steps: t.limits.max_list_steps,
    };
    for a in arenas {
        for (i, head) in a.fastbins.iter().enumerate().take(NFASTBINS) {
            if *head == 0 {
                continue;
            }
            let want = MIN_CHUNK + 16 * i as u64;
            let slot = a.addr + a.layout.fast + 8 * i as u64;
            let mut found = Vec::new();
            walk.run_fresh(
                &|| mem.read_u64(slot).ok(),
                &|s| s == want,
                false,
                t.limits.torn_retries,
                scan,
                &mut found,
            );
            scan.fast.extend(found);
        }
    }
}

/// The tcache layout whose structure fits a chunk of `size`. A chunk carved
/// out of a free block that leaves less than a minimum chunk behind keeps the
/// remainder, so the structure's chunk may be 16 bytes larger than its size.
pub(super) fn tcache_layout_for(size: u64) -> Option<&'static TcacheLayout> {
    TCACHE_LAYOUTS
        .iter()
        .find(|l| size == l.chunk || size == l.chunk + 16)
}

/// Result of reading one tcache structure.
struct TcacheRead {
    heads: Vec<(usize, u64)>,
    empty_and_clean: bool,
}

fn read_tcache(mem: &dyn Memory, user: u64, l: &TcacheLayout) -> Option<TcacheRead> {
    let mut buf = vec![0u8; l.bytes];
    mem.read_exact_at(user, &mut buf).ok()?;
    let mut heads = Vec::new();
    for i in 0..l.bins {
        let e = word(&buf, l.entries + i as u64 * 8);
        if e != 0 {
            heads.push((i, e));
        }
    }
    let nums: Vec<u16> = (0..l.bins)
        .map(|i| match l.meaning {
            SlotMeaning::Count8 => u16::from(buf.get(i).copied().unwrap_or(0)),
            _ => half(&buf, i as u64 * 2),
        })
        .collect();
    let clean = match l.meaning {
        SlotMeaning::Count | SlotMeaning::Count8 => nums.iter().all(|n| *n == 0),
        SlotMeaning::SlotsLeft => {
            let first = nums.first().copied().unwrap_or(0);
            first != 0 && nums.iter().all(|n| *n == first)
        }
    };
    Some(TcacheRead {
        heads,
        empty_and_clean: clean,
    })
}

/// Whether a chunk of size `size` belongs in tcache bin `i`.
fn tcache_bin_fits(i: usize, size: u64, l: &TcacheLayout) -> bool {
    if i < 64 {
        size == MIN_CHUNK + 16 * i as u64
    } else {
        // Large bins hold sizes above the last small bin; the exact
        // boundaries depend on tunables, so only the range is checked.
        size > MIN_CHUNK + 16 * 63 && l.bins > 64
    }
}

/// First chunk of every region: a thread's tcache is the first thing its
/// arena ever allocates, which identifies one that is still empty.
pub(super) fn first_chunks(regions: &[Region]) -> Vec<u64> {
    regions.iter().map(|r| r.start).collect()
}

/// Reads the heads of the tcache bins of every candidate structure, without
/// judging them. Used to detect safe linking.
pub(super) fn tcache_heads(mem: &dyn Memory, candidates: &[(u64, u64)]) -> Vec<u64> {
    let mut out = Vec::new();
    for (chunk, size) in candidates {
        let Some(l) = tcache_layout_for(*size) else {
            continue;
        };
        if let Some(r) = read_tcache(mem, chunk + 16, l) {
            out.extend(r.heads.iter().map(|(_, e)| *e).take(4));
        }
    }
    out
}

/// Confirms tcache structures among the candidates and walks their bins.
pub(super) fn scan_tcaches(
    t: &Target,
    mem: &dyn Memory,
    candidates: &[(u64, u64)],
    firsts: &[u64],
    index: &RegionIndex,
    linking: Linking,
    scan: &mut CacheScan,
) {
    let walk = ListWalk {
        mem,
        index,
        linking,
        max_steps: t.limits.max_list_steps,
    };
    for (chunk, size) in candidates {
        let Some(l) = tcache_layout_for(*size) else {
            continue;
        };
        let Some(read) = read_tcache(mem, chunk + 16, l) else {
            continue;
        };
        let mut pass = 0usize;
        let mut fail = 0usize;
        for (i, e) in &read.heads {
            let ok = e % 16 == 0
                && e.checked_sub(16).is_some_and(|c| index.contains(c))
                && mem
                    .read_u64(e - 8)
                    .is_ok_and(|f| tcache_bin_fits(*i, chunk_size(f), l));
            if ok {
                pass += 1;
            } else {
                fail += 1;
            }
        }
        let confirmed_nonempty = pass >= 1 && fail * 4 <= pass;
        let confirmed_empty =
            read.heads.is_empty() && read.empty_and_clean && firsts.contains(chunk);
        if !confirmed_nonempty && !confirmed_empty {
            continue;
        }
        scan.tcache_structs.push(Cached {
            addr: *chunk,
            size: *size,
        });
        for (i, _) in read.heads {
            let slot = chunk + 16 + l.entries + 8 * i as u64;
            let mut found = Vec::new();
            walk.run_fresh(
                &|| mem.read_u64(slot).ok(),
                &|s| tcache_bin_fits(i, s, l),
                true,
                t.limits.torn_retries,
                scan,
                &mut found,
            );
            scan.tcache.extend(found);
        }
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

    fn index() -> RegionIndex {
        RegionIndex {
            spans: vec![(0x5555_0000_0000, 0x5555_0010_0000)],
        }
    }

    #[test]
    fn safe_linking_reveals_the_stored_pointer() {
        let pos = 0x5555_0000_2010u64;
        let next = 0x5555_0000_3000u64;
        let stored = (pos >> 12) ^ next;
        assert_eq!(Linking::Safe.reveal(pos, stored), next);
        assert_eq!(Linking::Raw.reveal(pos, next), next);
    }

    #[test]
    fn linking_is_decided_by_the_data() {
        let idx = index();
        let pos = 0x5555_0000_2010u64;
        let next = 0x5555_0000_3000u64;
        let safe_samples = vec![(pos, (pos >> 12) ^ next), (pos + 0x40, (pos + 0x40) >> 12)];
        let raw_samples = vec![(pos, next), (pos + 0x40, 0)];
        // The version hint points the wrong way on purpose; the data wins.
        assert_eq!(detect_linking(&safe_samples, &idx, false), Linking::Safe);
        assert_eq!(detect_linking(&raw_samples, &idx, true), Linking::Raw);
        assert_eq!(detect_linking(&[], &idx, true), Linking::Safe);
    }

    #[test]
    fn region_index_lookup() {
        let idx = index();
        assert!(idx.contains(0x5555_0000_0000));
        assert!(!idx.contains(0x5555_0010_0000));
        assert!(!idx.contains(0x1000));
    }
}
