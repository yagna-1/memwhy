//! Blocks that glibc serves with a mapping of their own.
//!
//! Such a block starts with a chunk header whose `IS_MMAPPED` bit is set and
//! whose size is the length of the block, a whole number of pages. That
//! shape is checked at the start of every candidate mapping and at the end
//! of every block found, which follows runs of adjacent blocks the kernel
//! merged into one mapping. Left-over budget is spent probing page starts
//! inside mappings where a block may sit after a foreign neighbour.

use crate::decoder::{Claim, Target};
use crate::model::BucketKind;
use crate::proc::{Mapping, Memory};

use super::heap::{ClassAcc, Region, OWNER};
use super::layout::{size_class_index, IS_MMAPPED, MMAP_UNIT, SIZE_BITS, SIZE_CLASSES};

/// What the scan found.
pub(super) struct MmapScan {
    pub claims: Vec<Claim>,
    pub live: Vec<ClassAcc>,
    pub blocks: u64,
    pub bytes: u64,
    /// The probe budget ran out before every mapping was fully checked.
    pub budget_hit: bool,
}

fn block_at(mem: &dyn Memory, pos: u64, limit: u64) -> Option<u64> {
    let mut hdr = [0u8; 16];
    mem.read_exact_at(pos, &mut hdr).ok()?;
    let prev_size = u64::from_le_bytes(hdr.get(..8)?.try_into().ok()?);
    let field = u64::from_le_bytes(hdr.get(8..)?.try_into().ok()?);
    if prev_size != 0 || field & SIZE_BITS != IS_MMAPPED {
        return None;
    }
    let size = field & !SIZE_BITS;
    let fits = pos.checked_add(size).is_some_and(|e| e <= limit);
    (size >= MMAP_UNIT && size % MMAP_UNIT == 0 && fits).then_some(size)
}

fn candidate(m: &Mapping, regions: &[Region]) -> bool {
    m.is_anonymous_like()
        && m.perms.read
        && m.perms.write
        && !m.perms.shared
        && m.len() >= MMAP_UNIT
        && !regions.iter().any(|r| r.base < m.end && r.end > m.start)
}

/// Scans anonymous mappings outside the arenas' heaps.
pub(super) fn scan_mmapped(t: &Target, mem: &dyn Memory, regions: &[Region]) -> MmapScan {
    let mut out = MmapScan {
        claims: Vec::new(),
        live: vec![ClassAcc::default(); SIZE_CLASSES],
        blocks: 0,
        bytes: 0,
        budget_hit: false,
    };
    let record = |out: &mut MmapScan, pos: u64, size: u64| {
        let class = size_class_index(size);
        if let Some(c) = out.live.get_mut(class) {
            c.blocks += 1;
            c.bytes += size;
        }
        out.blocks += 1;
        out.bytes += size;
        match out.claims.last_mut() {
            Some(l) if l.end() == pos => l.len += size,
            _ => out.claims.push(Claim {
                start: pos,
                len: size,
                kind: BucketKind::Live,
                owner: OWNER,
            }),
        }
    };

    // Pass 1: mapping starts and the ends of blocks found.
    let mut leftovers: Vec<(u64, u64)> = Vec::new();
    for m in t.maps.iter().filter(|m| candidate(m, regions)) {
        if t.limits.expired() || out.claims.len() >= t.limits.max_claims {
            out.budget_hit = true;
            break;
        }
        let mut pos = m.start;
        while pos < m.end {
            match block_at(mem, pos, m.end) {
                Some(size) => {
                    record(&mut out, pos, size);
                    pos += size;
                }
                None => break,
            }
        }
        if pos < m.end {
            leftovers.push((pos, m.end));
        }
    }

    // Pass 2: probe page starts, smallest leftovers first so that many
    // small mappings are covered before one huge one eats the budget.
    leftovers.sort_by_key(|(s, e)| e - s);
    let mut budget = t.limits.max_probe_pages;
    'outer: for (start, end) in leftovers {
        let mut pos = start + MMAP_UNIT.min(end - start);
        while pos < end {
            if budget == 0 || t.limits.expired() {
                out.budget_hit = true;
                break 'outer;
            }
            budget -= 1;
            match block_at(mem, pos, end) {
                Some(size) => {
                    record(&mut out, pos, size);
                    pos += size;
                }
                None => pos += MMAP_UNIT,
            }
        }
    }
    out.claims.sort_by_key(|c| c.start);
    out
}
