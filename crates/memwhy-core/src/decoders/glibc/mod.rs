//! The glibc malloc decoder.
//!
//! It supports glibc 2.26 to 2.42 on 64-bit Linux, statically or dynamically
//! linked, without symbols. Layouts are recognised from the bytes in the
//! target, not from the version string.
//!
//! Modules: `discover` finds the arenas, `heap` walks their chunks in
//! bounded windows, `caches` finds freed blocks that look in use (fast bins
//! and tcache), `mmapped` finds blocks that have a mapping of their own,
//! `reclaim` predicts what `malloc_trim` would release and `assemble`
//! combines it all.

mod assemble;
mod caches;
mod discover;
mod heap;
mod layout;
mod mmapped;
mod reclaim;
#[cfg(test)]
mod testkit;
#[cfg(test)]
mod tests;

use crate::decoder::{Claim, Decoded, Decoder, Detection, Target};
use crate::error::DecodeError;
use crate::model::{BucketKind, Confidence};
use crate::proc::{CachedMemory, LibcKind, MapPath, Memory, MemoryExt};

use assemble::{apply_overrides, arena_stats, build_stats, overrides_of, Override, Tally};
use caches::{
    detect_linking, first_chunks, link_samples, scan_fastbins, scan_tcaches, tcache_heads,
    CacheScan, RegionIndex,
};
use discover::{discover, other_allocator_hint};
use heap::{fenced_regions, regions_of, walk_region, Region, WalkResult, OWNER};

/// The glibc decoder. Register it with `Box::new(GlibcDecoder)`.
#[derive(Debug, Default, Clone, Copy)]
pub struct GlibcDecoder;

impl Decoder for GlibcDecoder {
    fn name(&self) -> &'static str {
        OWNER
    }

    fn detect(&self, t: &Target) -> Detection {
        let libcs: Vec<_> = t
            .exe
            .libcs
            .iter()
            .filter(|l| l.kind == LibcKind::Glibc)
            .collect();
        let Some(first) = libcs.first() else {
            return Detection::Absent;
        };
        let evidence = if first.static_in_exe {
            "glibc is linked into the executable".to_string()
        } else {
            format!("{} is mapped", first.image.path.display())
        };
        Detection::Present {
            version: first.version.clone(),
            evidence,
        }
    }

    fn decode(&self, t: &Target) -> Result<Decoded, DecodeError> {
        decode(t)
    }
}

fn version_at_least(v: Option<&str>, major: u32, minor: u32) -> bool {
    let Some(v) = v else {
        return false;
    };
    let mut parts = v.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    let (a, b) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    (a, b) >= (major, minor)
}

/// Extra discovery attempts.
const DISCOVERY_RETRIES: u32 = 2;

/// Differences below this between what an arena owns and what was found are
/// rounding to pages, not missing mappings.
const MISSING_SLACK: u64 = 64 << 10;

/// Walks a region again while the target may have changed under the walk,
/// up to `torn_retries` times, and keeps the cleanest result. A walk that
/// finds the same undecodable bytes twice with `top` unchanged is not racing
/// with the target, so a third walk would only repeat it.
fn walk_best(t: &Target, mem: &dyn Memory, region: &Region, top_addr: u64) -> (WalkResult, bool) {
    let mut best: Option<(WalkResult, bool)> = None;
    let mut last_bad: Option<u64> = None;
    for _ in 0..=t.limits.torn_retries {
        let before = mem.read_u64(top_addr).ok();
        let top = region
            .top
            .and(before)
            .filter(|tp| *tp >= region.start && *tp < region.end);
        let result = walk_region(t, mem, region, top);
        let after = mem.read_u64(top_addr).ok();
        let torn = before != after;
        let score = result.bad_bytes + u64::from(torn);
        let stable = !torn && last_bad == Some(result.bad_bytes);
        last_bad = Some(result.bad_bytes);
        let better = best
            .as_ref()
            .is_none_or(|(b, bt)| score < b.bad_bytes + u64::from(*bt));
        if better {
            best = Some((result, torn));
        }
        if score == 0 || stable || t.limits.expired() {
            break;
        }
    }
    best.unwrap_or_else(|| {
        // The loop always runs once, so this is never reached; an empty walk
        // is the honest answer if it ever were.
        (walk_region(t, mem, region, None), false)
    })
}

fn decode(t: &Target) -> Result<Decoded, DecodeError> {
    // Discovery reads a handful of words that a running program may change
    // under the read, so it is repeated and the attempt that found the most
    // arenas is kept.
    let mut found = discover(t, t.mem);
    for _ in 0..DISCOVERY_RETRIES {
        let again = discover(t, t.mem);
        if again.arenas.len() > found.arenas.len() {
            found = again;
        }
    }
    if found.arenas.is_empty() {
        let why = if found.notes.is_empty() {
            "no glibc malloc arena was found in this process".to_string()
        } else {
            found.notes.join("; ")
        };
        return Err(DecodeError::Corrupt(why));
    }
    let mut notes: Vec<String> = found.notes.clone();
    let cache = CachedMemory::new(t.mem, 512);

    // Regions of every arena.
    let mut regions: Vec<Region> = Vec::new();
    let mut taken: Vec<u64> = Vec::new();
    for (i, a) in found.arenas.iter().enumerate() {
        regions.extend(regions_of(t, t.mem, i, a, &mut taken, &mut notes));
    }
    let main_index = found.arenas.iter().position(|a| a.main);
    let main_left_brk = regions.iter().any(|r| {
        r.main
            && t.mapping_at(r.base)
                .is_some_and(|m| m.path != MapPath::Heap)
    });
    if let (Some(i), true) = (main_index, main_left_brk) {
        let earlier = fenced_regions(t, t.mem, i, &taken, &regions);
        if !earlier.is_empty() {
            notes.push(format!(
                "{} earlier mappings of the main arena were found by their fence posts",
                earlier.len()
            ));
        }
        regions.extend(earlier);
    }
    regions.sort_by_key(|r| r.start);

    // Walk every region.
    let mut claims: Vec<Claim> = Vec::new();
    let mut tally = Tally::new();
    let mut free_chunks: Vec<(u64, u64)> = Vec::new();
    let mut candidates: Vec<(u64, u64)> = Vec::new();
    let (mut bad, mut top_bytes, mut fence_bytes) = (0u64, 0u64, 0u64);
    // A main arena that left brk may own mappings that could not be found.
    // Its own count of bytes obtained from the system says how much is missing.
    if main_left_brk {
        let located: u64 = regions
            .iter()
            .filter(|r| r.main)
            .map(|r| r.end.saturating_sub(r.start))
            .sum();
        let owned = found
            .arenas
            .iter()
            .find(|a| a.main)
            .map_or(0, |a| a.system_mem);
        if owned > located.saturating_add(MISSING_SLACK) {
            bad += owned - located;
            notes.push(format!(
                "{} bytes of the main arena lie in mappings that were not located",
                owned - located
            ));
        }
    }
    let (mut torn_any, mut truncated) = (false, false);
    for r in &regions {
        let Some(arena) = found.arenas.get(r.arena) else {
            continue;
        };
        let top_addr = arena.addr + arena.layout.top;
        let (w, torn) = walk_best(t, t.mem, r, top_addr);
        torn_any |= torn;
        truncated |= w.truncated;
        bad += w.bad_bytes;
        top_bytes += w.top_bytes;
        fence_bytes += w.fence_bytes;
        Tally::add(&mut tally.live, &w.live);
        Tally::add(&mut tally.free, &w.free);
        free_chunks.extend(w.free_chunks);
        candidates.extend(w.tcache_candidates);
        claims.extend(w.claims);
        if !arena.main && r.start > r.base {
            claims.push(Claim {
                start: r.base,
                len: r.start - r.base,
                kind: BucketKind::AllocatorOverhead,
                owner: OWNER,
            });
        }
    }

    // Freed blocks that look in use.
    let index = RegionIndex::new(&regions);
    let version = t
        .exe
        .libcs
        .iter()
        .find(|l| l.kind == LibcKind::Glibc)
        .and_then(|l| l.version.clone());
    let heads = tcache_heads(&cache, &candidates);
    let samples = link_samples(&cache, &index, &found.arenas, &heads);
    let linking = detect_linking(
        &samples,
        &index,
        version_at_least(version.as_deref(), 2, 32),
    );
    let mut scan = CacheScan::default();
    scan_fastbins(t, &cache, &found.arenas, &index, linking, &mut scan);
    scan_tcaches(
        t,
        &cache,
        &candidates,
        &first_chunks(&regions),
        &index,
        linking,
        &mut scan,
    );

    // Blocks with a mapping of their own.
    let mm = mmapped::scan_mmapped(t, &cache, &regions);
    claims.extend(mm.claims);
    Tally::add(&mut tally.live, &mm.live);

    claims.sort_by_key(|c| c.start);
    let mut overrides: Vec<Override> = overrides_of(&scan.fast, BucketKind::CachedFree);
    overrides.extend(overrides_of(&scan.tcache, BucketKind::CachedFree));
    let struct_overrides = overrides_of(&scan.tcache_structs, BucketKind::AllocatorOverhead);
    overrides.extend(struct_overrides);
    let offered = overrides.len();
    let (claims, applied) = apply_overrides(claims, overrides);
    let mut tcache_overhead = 0u64;
    for o in &applied {
        match o.kind {
            BucketKind::CachedFree => tally.reclassify(o.len, true),
            _ => {
                tally.reclassify(o.len, false);
                tcache_overhead += o.len;
            }
        }
    }
    let unmatched = offered.saturating_sub(applied.len());

    // Stats.
    let header_bytes: u64 = claims
        .iter()
        .filter(|c| c.kind == BucketKind::AllocatorOverhead)
        .map(|c| c.len)
        .sum();
    let mut stats = build_stats(
        &tally,
        top_bytes,
        header_bytes.max(fence_bytes + tcache_overhead),
    );
    stats.arenas = arena_stats(&found.arenas, &regions, &claims);
    let tops: Vec<(u64, u64)> = regions
        .iter()
        .filter(|r| r.main)
        .filter_map(|r| {
            let arena = found.arenas.get(r.arena)?;
            let top = t.mem.read_u64(arena.addr + arena.layout.top).ok()?;
            (top >= r.start && top < r.end).then_some((top, r.end))
        })
        .collect();
    stats.reclaimable_ranges = reclaim::reclaimable_ranges(
        &free_chunks,
        &scan.fast,
        &tops,
        crate::proc::pagemap::system_page_size(),
    );

    // Remarks and confidence.
    let mut reasons: Vec<String> = Vec::new();
    if bad > 0 {
        reasons.push(format!("{bad} bytes of heap could not be decoded"));
    }
    if torn_any {
        reasons.push("the heap changed while it was being read".to_string());
    }
    if truncated || mm.budget_hit || scan.truncated {
        reasons.push("a safety limit stopped part of the decode".to_string());
    }
    if scan.rejected > 0 || unmatched > 0 {
        reasons.push(format!(
            "{} cache entries did not match a block",
            scan.rejected + unmatched as u64
        ));
    }
    let n_arenas = found.arenas.len();
    notes.push(format!(
        "{n_arenas} arena{}, {} heap{}",
        if n_arenas == 1 { "" } else { "s" },
        regions.len(),
        if regions.len() == 1 { "" } else { "s" }
    ));
    if found.copies_seen > 1 {
        notes.push(format!(
            "{} copies of glibc are loaded; {} had a malloc arena that was decoded",
            found.copies_seen, found.copies_with_arena
        ));
    }
    if regions.is_empty() && mm.blocks == 0 {
        let hint = other_allocator_hint(t);
        notes.push(match hint {
            Some(h) => format!(
                "glibc malloc is linked in but unused; the program uses another allocator ({h})"
            ),
            None => "glibc malloc is linked in but has not been used".to_string(),
        });
    }
    let confidence = if reasons.is_empty() {
        Confidence::Exact
    } else {
        Confidence::Estimated(reasons.join("; "))
    };
    Ok(Decoded {
        claims,
        stats,
        confidence,
        notes,
    })
}
