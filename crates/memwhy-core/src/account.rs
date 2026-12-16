//! Page accounting: turns decoder claims and the page table into bucket totals.
//!
//! Every resident page of every mapping is split between the claims that
//! overlap it; whatever no claim covers goes to the mapping's default bucket.
//! The buckets therefore add up to the resident total exactly, and
//! [`account`] checks that before returning.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use crate::decoder::Claim;
use crate::error::AccountError;
use crate::limits::Limits;
use crate::model::{BucketKind, ByteRange};
use crate::proc::{MapPath, Mapping, PageMap, ReadError, PRESENT_BIT, SWAPPED_BIT};

/// Pages read from the page table per call. Small enough that the kernel
/// never holds its memory-map lock for long on the target's behalf.
const PAGEMAP_CHUNK: usize = 16_384;

/// Largest mapping (in pages) that gets a full residency bitmap. Bigger
/// mappings are counted by streaming and their claims are ignored.
const MAX_RESIDENCY_PAGES: u64 = 1 << 26;

/// Everything the accounting step needs.
pub struct AccountInput<'a> {
    /// Mappings sorted by address.
    pub mappings: &'a [Mapping],
    /// The page table.
    pub pagemap: &'a dyn PageMap,
    /// Claims per decoder, highest priority first. Each list must already be
    /// normalised with [`normalize_claims`].
    pub claim_sets: &'a [Vec<Claim>],
    /// The main executable, so its data pages count as program files.
    pub exe_path: Option<&'a Path>,
    /// Safety limits.
    pub limits: &'a Limits,
}

/// Resident and swapped bytes for one bucket.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BucketTotals {
    /// Resident bytes.
    pub bytes: u64,
    /// Bytes on swap.
    pub swap_bytes: u64,
}

/// Resident bytes of one mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MappingResident {
    /// Resident bytes.
    pub resident: u64,
    /// Swapped bytes.
    pub swap: u64,
    /// The bucket holding most of the mapping's resident bytes.
    pub dominant: BucketKind,
}

/// The outcome of accounting.
#[derive(Debug)]
pub struct Accounting {
    /// Page size used.
    pub page_size: u64,
    /// Resident bytes counted from the page table.
    pub rss_bytes: u64,
    /// Swapped bytes counted from the page table.
    pub swap_bytes: u64,
    /// Totals, indexed by [`BucketKind::index`].
    pub buckets: Vec<BucketTotals>,
    /// Resident bytes per (bucket, owner).
    pub owners: BTreeMap<(BucketKind, String), u64>,
    /// True for buckets that include bytes classified by a heuristic.
    pub estimated: Vec<bool>,
    /// Resident bytes claimed per decoder, in the order of the claim sets.
    pub set_resident: Vec<u64>,
    /// One entry per input mapping.
    pub mapping_usage: Vec<MappingResident>,
    /// Mappings whose page table could not be read.
    pub unreadable_mappings: u32,
    /// Claimed mappings that were too large for a residency bitmap.
    pub oversized_mappings: u32,
    residency: Vec<Option<Residency>>,
}

impl Accounting {
    /// Totals of one bucket.
    pub fn bucket(&self, kind: BucketKind) -> BucketTotals {
        self.buckets.get(kind.index()).copied().unwrap_or_default()
    }

    /// Resident bytes inside `ranges`, for the mappings that decoders claimed.
    /// Ranges may overlap each other; callers pass disjoint ranges.
    pub fn resident_in(&self, mappings: &[Mapping], ranges: &[ByteRange]) -> u64 {
        let mut total = 0u64;
        for r in ranges {
            let end = r.start.saturating_add(r.len);
            let first = mappings.partition_point(|m| m.end <= r.start);
            for (i, m) in mappings.iter().enumerate().skip(first) {
                if m.start >= end {
                    break;
                }
                if let Some(Some(res)) = self.residency.get(i) {
                    let a = r.start.max(m.start);
                    let b = end.min(m.end);
                    total = total.saturating_add(res.resident_bytes(a, b));
                }
            }
        }
        total
    }
}

/// Makes one decoder's claims sorted, non-empty and disjoint.
///
/// Rule: the claim that starts first wins a byte; ties go to the claim that
/// came first in the list. Later claims are cut at the end of what is already
/// covered. Returns the claims and how many had to be cut or dropped.
pub fn normalize_claims(mut claims: Vec<Claim>) -> (Vec<Claim>, usize) {
    claims.retain(|c| c.len > 0 && c.start.checked_add(c.len).is_some());
    // Stable sort keeps list order for equal starts.
    claims.sort_by_key(|c| c.start);
    let mut out: Vec<Claim> = Vec::with_capacity(claims.len());
    let mut covered_to = 0u64;
    let mut repaired = 0usize;
    for mut c in claims {
        if c.start < covered_to {
            repaired = repaired.saturating_add(1);
            if c.end() <= covered_to {
                continue;
            }
            c.len = c.end().saturating_sub(covered_to);
            c.start = covered_to;
        }
        covered_to = c.end();
        // Merge with the previous claim when they touch and mean the same thing.
        if let Some(last) = out.last_mut() {
            if last.end() == c.start && last.kind == c.kind && last.owner == c.owner {
                last.len = last.len.saturating_add(c.len);
                continue;
            }
        }
        out.push(c);
    }
    (out, repaired)
}

/// How a mapping is classified when no decoder claims its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultClass {
    /// The bucket.
    pub kind: BucketKind,
    /// True when the choice rests on a heuristic.
    pub estimated: bool,
    /// Who to show as the owner.
    pub owner: String,
}

fn is_shared_object_name(p: &Path) -> bool {
    p.file_name().is_some_and(|n| {
        let n = n.to_string_lossy();
        n.ends_with(".so") || n.contains(".so.")
    })
}

/// Classifies every mapping by what backs it.
pub fn classify_mappings(maps: &[Mapping], exe_path: Option<&Path>) -> Vec<DefaultClass> {
    let mut code_files: HashSet<PathBuf> = HashSet::new();
    for m in maps {
        if let MapPath::File(p) = &m.path {
            if m.perms.exec || is_shared_object_name(p) || exe_path == Some(p.as_path()) {
                code_files.insert(p.clone());
            }
        }
    }
    let mut out = Vec::with_capacity(maps.len());
    for (i, m) in maps.iter().enumerate() {
        let prev = i.checked_sub(1).and_then(|j| maps.get(j));
        let class = match &m.path {
            MapPath::Heap => DefaultClass {
                kind: BucketKind::Anonymous,
                estimated: false,
                owner: "[heap]".to_string(),
            },
            MapPath::Stack => DefaultClass {
                kind: BucketKind::Stack,
                estimated: false,
                owner: "[stack]".to_string(),
            },
            MapPath::Special(s) if s.starts_with("[anon") => DefaultClass {
                kind: BucketKind::Anonymous,
                estimated: false,
                owner: s.clone(),
            },
            MapPath::Special(s) => DefaultClass {
                kind: BucketKind::Kernel,
                estimated: false,
                owner: s.clone(),
            },
            MapPath::Shared(s) => DefaultClass {
                kind: BucketKind::Shared,
                estimated: false,
                owner: s.clone(),
            },
            MapPath::File(p) => DefaultClass {
                kind: if code_files.contains(p) {
                    BucketKind::Code
                } else {
                    BucketKind::FileMapped
                },
                estimated: false,
                owner: m.display_path(),
            },
            MapPath::Anonymous => classify_anonymous(m, prev, &code_files),
        };
        out.push(class);
    }
    out
}

fn classify_anonymous(
    m: &Mapping,
    prev: Option<&Mapping>,
    code_files: &HashSet<PathBuf>,
) -> DefaultClass {
    let anon = DefaultClass {
        kind: BucketKind::Anonymous,
        estimated: false,
        owner: "[anonymous]".to_string(),
    };
    let Some(p) = prev else {
        return anon;
    };
    if p.end != m.start {
        return anon;
    }
    // The zero-filled tail of a library's data segment (.bss) follows its
    // last file-backed mapping directly.
    if let MapPath::File(path) = &p.path {
        if code_files.contains(path) && m.perms.write && !m.perms.shared {
            return DefaultClass {
                kind: BucketKind::Code,
                estimated: true,
                owner: p.display_path(),
            };
        }
    }
    // A thread stack is a writable mapping right after a small no-access
    // guard mapping.
    let guard = matches!(p.path, MapPath::Anonymous) && p.perms.is_none() && p.len() <= (1 << 20);
    if guard && m.perms.read && m.perms.write && !m.perms.shared && m.len() >= (64 << 10) {
        return DefaultClass {
            kind: BucketKind::Stack,
            estimated: true,
            owner: "[thread stack]".to_string(),
        };
    }
    anon
}

#[derive(Debug)]
struct Residency {
    base: u64,
    page_size: u64,
    present: Vec<u64>,
    swapped: Vec<u64>,
    present_prefix: Vec<u32>,
    swapped_prefix: Vec<u32>,
    pages: u64,
    present_total: u64,
    swapped_total: u64,
}

fn prefix_of(bits: &[u64]) -> Vec<u32> {
    let mut out = Vec::with_capacity(bits.len().saturating_add(1));
    let mut sum = 0u32;
    out.push(0);
    for w in bits {
        sum = sum.saturating_add(w.count_ones());
        out.push(sum);
    }
    out
}

fn bit(bits: &[u64], idx: u64) -> bool {
    let w = usize::try_from(idx / 64)
        .ok()
        .and_then(|i| bits.get(i))
        .copied()
        .unwrap_or(0);
    w & (1u64 << (idx % 64)) != 0
}

/// Number of set bits among pages `[a, b)`.
fn count_bits(bits: &[u64], prefix: &[u32], a: u64, b: u64) -> u64 {
    if b <= a {
        return 0;
    }
    let upto = |n: u64| -> u64 {
        let word = usize::try_from(n / 64).unwrap_or(usize::MAX);
        let whole = u64::from(prefix.get(word).copied().unwrap_or(0));
        let rem = n % 64;
        let partial = if rem == 0 {
            0
        } else {
            let w = bits.get(word).copied().unwrap_or(0);
            u64::from((w & ((1u64 << rem) - 1)).count_ones())
        };
        whole.saturating_add(partial)
    };
    upto(b).saturating_sub(upto(a))
}

impl Residency {
    fn build(pm: &dyn PageMap, m: &Mapping) -> Result<Residency, ReadError> {
        let ps = pm.page_size();
        let pages = m.len() / ps;
        let words = usize::try_from(pages.div_ceil(64)).unwrap_or(0);
        let mut present = vec![0u64; words];
        let mut swapped = vec![0u64; words];
        let first_page = m.start / ps;
        let mut buf = vec![0u64; PAGEMAP_CHUNK];
        let mut done = 0u64;
        while done < pages {
            let n =
                usize::try_from((pages - done).min(PAGEMAP_CHUNK as u64)).unwrap_or(PAGEMAP_CHUNK);
            let slice = buf
                .get_mut(..n)
                .ok_or(ReadError::Unmapped { addr: m.start })?;
            pm.read_entries(first_page.saturating_add(done), slice)?;
            for (i, e) in slice.iter().enumerate() {
                let idx = done.saturating_add(u64::try_from(i).unwrap_or(0));
                let (w, b) = (usize::try_from(idx / 64).unwrap_or(0), idx % 64);
                if e & PRESENT_BIT != 0 {
                    if let Some(x) = present.get_mut(w) {
                        *x |= 1u64 << b;
                    }
                } else if e & SWAPPED_BIT != 0 {
                    if let Some(x) = swapped.get_mut(w) {
                        *x |= 1u64 << b;
                    }
                }
            }
            done = done.saturating_add(n as u64);
        }
        let present_prefix = prefix_of(&present);
        let swapped_prefix = prefix_of(&swapped);
        let present_total = u64::from(present_prefix.last().copied().unwrap_or(0));
        let swapped_total = u64::from(swapped_prefix.last().copied().unwrap_or(0));
        Ok(Residency {
            base: m.start,
            page_size: ps,
            present,
            swapped,
            present_prefix,
            swapped_prefix,
            pages,
            present_total,
            swapped_total,
        })
    }

    fn bytes_in(&self, bits: &[u64], prefix: &[u32], a: u64, b: u64) -> u64 {
        let ps = self.page_size;
        let a = a.max(self.base);
        let limit = self.base.saturating_add(self.pages.saturating_mul(ps));
        let b = b.min(limit);
        if b <= a {
            return 0;
        }
        let first = (a - self.base) / ps;
        let last = (b - 1 - self.base) / ps;
        if first == last {
            return if bit(bits, first) { b - a } else { 0 };
        }
        let mut total = 0u64;
        if bit(bits, first) {
            total = total.saturating_add(self.base + (first + 1) * ps - a);
        }
        if bit(bits, last) {
            total = total.saturating_add(b - (self.base + last * ps));
        }
        total.saturating_add(count_bits(bits, prefix, first + 1, last).saturating_mul(ps))
    }

    fn resident_bytes(&self, a: u64, b: u64) -> u64 {
        self.bytes_in(&self.present, &self.present_prefix, a, b)
    }

    fn swapped_bytes(&self, a: u64, b: u64) -> u64 {
        self.bytes_in(&self.swapped, &self.swapped_prefix, a, b)
    }
}

/// Counts resident and swapped pages of a mapping without keeping them.
fn count_streaming(pm: &dyn PageMap, m: &Mapping) -> Result<(u64, u64), ReadError> {
    let ps = pm.page_size();
    let pages = m.len() / ps;
    let first_page = m.start / ps;
    let mut buf = vec![0u64; PAGEMAP_CHUNK];
    let (mut present, mut swapped) = (0u64, 0u64);
    let mut done = 0u64;
    while done < pages {
        let n = usize::try_from((pages - done).min(PAGEMAP_CHUNK as u64)).unwrap_or(PAGEMAP_CHUNK);
        let slice = buf
            .get_mut(..n)
            .ok_or(ReadError::Unmapped { addr: m.start })?;
        pm.read_entries(first_page.saturating_add(done), slice)?;
        for e in slice.iter() {
            if e & PRESENT_BIT != 0 {
                present += 1;
            } else if e & SWAPPED_BIT != 0 {
                swapped += 1;
            }
        }
        done = done.saturating_add(n as u64);
    }
    Ok((present.saturating_mul(ps), swapped.saturating_mul(ps)))
}

/// The slice of a sorted, disjoint claim list that overlaps `[start, end)`.
fn overlapping(claims: &[Claim], start: u64, end: u64) -> &[Claim] {
    let lo = claims.partition_point(|c| c.end() <= start);
    let hi = claims.partition_point(|c| c.start < end);
    claims.get(lo..hi.max(lo)).unwrap_or(&[])
}

/// Walks `[start, end)` and calls `f(seg_start, seg_end, winner)` for each
/// stretch with one winner. The winner is the claim from the highest-priority
/// set (lowest index) that covers the stretch, or `None` when no claim does.
fn resolve_segments(
    sets: &[&[Claim]],
    start: u64,
    end: u64,
    mut f: impl FnMut(u64, u64, Option<(usize, &Claim)>),
) {
    let mut cursor = vec![0usize; sets.len()];
    let mut pos = start;
    while pos < end {
        let mut winner: Option<(usize, &Claim)> = None;
        let mut boundary = end;
        for (s, claims) in sets.iter().enumerate() {
            let Some(cur) = cursor.get_mut(s) else {
                continue;
            };
            while claims.get(*cur).is_some_and(|c| c.end() <= pos) {
                *cur = cur.saturating_add(1);
            }
            if winner.is_some() {
                continue;
            }
            if let Some(c) = claims.get(*cur) {
                if c.start <= pos {
                    winner = Some((s, c));
                    boundary = boundary.min(c.end());
                } else {
                    boundary = boundary.min(c.start);
                }
            }
        }
        let seg_end = boundary.min(end).max(pos.saturating_add(1));
        f(pos, seg_end, winner);
        pos = seg_end;
    }
}

/// Splits every resident page of every mapping into buckets.
pub fn account(input: &AccountInput) -> Result<Accounting, AccountError> {
    let ps = input.pagemap.page_size();
    let classes = classify_mappings(input.mappings, input.exe_path);
    let mut acc = Accounting {
        page_size: ps,
        rss_bytes: 0,
        swap_bytes: 0,
        buckets: vec![BucketTotals::default(); BucketKind::ALL.len()],
        owners: BTreeMap::new(),
        estimated: vec![false; BucketKind::ALL.len()],
        set_resident: vec![0; input.claim_sets.len()],
        mapping_usage: Vec::with_capacity(input.mappings.len()),
        unreadable_mappings: 0,
        oversized_mappings: 0,
        residency: Vec::with_capacity(input.mappings.len()),
    };
    // Owners of claims are static names; count them cheaply first.
    let mut claim_owner_bytes: BTreeMap<(BucketKind, &'static str), u64> = BTreeMap::new();

    for (mi, m) in input.mappings.iter().enumerate() {
        let class = classes.get(mi).cloned().unwrap_or(DefaultClass {
            kind: BucketKind::Unknown,
            estimated: false,
            owner: String::new(),
        });
        let skip = m.is_empty() || m.start >= 0xffff_ffff_ff00_0000 || m.len() < ps;
        let overlaps: Vec<&[Claim]> = input
            .claim_sets
            .iter()
            .map(|c| overlapping(c, m.start, m.end))
            .collect();
        let has_claims = overlaps.iter().any(|s| !s.is_empty());
        let too_big = m.len() / ps > MAX_RESIDENCY_PAGES;
        if too_big && has_claims {
            acc.oversized_mappings = acc.oversized_mappings.saturating_add(1);
        }

        let (resident, swap, residency) = if skip {
            (0, 0, None)
        } else if has_claims && !too_big {
            match Residency::build(input.pagemap, m) {
                Ok(r) => (
                    r.present_total.saturating_mul(ps),
                    r.swapped_total.saturating_mul(ps),
                    Some(r),
                ),
                Err(_) => {
                    acc.unreadable_mappings = acc.unreadable_mappings.saturating_add(1);
                    (0, 0, None)
                }
            }
        } else {
            match count_streaming(input.pagemap, m) {
                Ok((r, s)) => (r, s, None),
                Err(_) => {
                    acc.unreadable_mappings = acc.unreadable_mappings.saturating_add(1);
                    (0, 0, None)
                }
            }
        };

        let mut local = [BucketTotals::default(); 14];
        let mut claimed = BucketTotals::default();
        if let Some(res) = &residency {
            resolve_segments(&overlaps, m.start, m.end, |a, b, winner| {
                let Some((set, claim)) = winner else {
                    return;
                };
                let r = res.resident_bytes(a, b);
                let s = res.swapped_bytes(a, b);
                if r == 0 && s == 0 {
                    return;
                }
                if let Some(t) = local.get_mut(claim.kind.index()) {
                    t.bytes = t.bytes.saturating_add(r);
                    t.swap_bytes = t.swap_bytes.saturating_add(s);
                }
                if let Some(x) = acc.set_resident.get_mut(set) {
                    *x = x.saturating_add(r);
                }
                let e = claim_owner_bytes
                    .entry((claim.kind, claim.owner))
                    .or_insert(0);
                *e = e.saturating_add(r);
                claimed.bytes = claimed.bytes.saturating_add(r);
                claimed.swap_bytes = claimed.swap_bytes.saturating_add(s);
            });
        }
        let rest = BucketTotals {
            bytes: resident.saturating_sub(claimed.bytes),
            swap_bytes: swap.saturating_sub(claimed.swap_bytes),
        };
        if rest.bytes > 0 || rest.swap_bytes > 0 {
            if let Some(t) = local.get_mut(class.kind.index()) {
                t.bytes = t.bytes.saturating_add(rest.bytes);
                t.swap_bytes = t.swap_bytes.saturating_add(rest.swap_bytes);
            }
            if class.estimated {
                if let Some(e) = acc.estimated.get_mut(class.kind.index()) {
                    *e = true;
                }
            }
            if rest.bytes > 0 {
                let e = acc
                    .owners
                    .entry((class.kind, class.owner.clone()))
                    .or_insert(0);
                *e = e.saturating_add(rest.bytes);
            }
        }
        let mut dominant = class.kind;
        let mut best = 0u64;
        for (i, t) in local.iter().enumerate() {
            if let Some(b) = acc.buckets.get_mut(i) {
                b.bytes = b.bytes.saturating_add(t.bytes);
                b.swap_bytes = b.swap_bytes.saturating_add(t.swap_bytes);
            }
            if t.bytes > best {
                best = t.bytes;
                dominant = BucketKind::ALL.get(i).copied().unwrap_or(class.kind);
            }
        }
        acc.rss_bytes = acc.rss_bytes.saturating_add(resident);
        acc.swap_bytes = acc.swap_bytes.saturating_add(swap);
        acc.mapping_usage.push(MappingResident {
            resident,
            swap,
            dominant,
        });
        acc.residency.push(residency);
    }

    for ((kind, owner), bytes) in claim_owner_bytes {
        let e = acc.owners.entry((kind, owner.to_string())).or_insert(0);
        *e = e.saturating_add(bytes);
    }
    // Claims that came from decoders carry that decoder's own confidence; the
    // caller merges it. Here only the sum is checked.
    let sum: u64 = acc.buckets.iter().map(|b| b.bytes).sum();
    let swap_sum: u64 = acc.buckets.iter().map(|b| b.swap_bytes).sum();
    if sum != acc.rss_bytes || swap_sum != acc.swap_bytes {
        return Err(AccountError::SumMismatch {
            buckets: sum,
            resident: acc.rss_bytes,
        });
    }
    Ok(acc)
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
    use crate::proc::{FakePageMap, Perms};
    use proptest::prelude::*;

    const PS: u64 = 4096;

    fn anon(start: u64, end: u64) -> Mapping {
        Mapping::new(start, end, Perms::parse("rw-p"), MapPath::Anonymous)
    }

    fn claim(start: u64, len: u64, kind: BucketKind) -> Claim {
        Claim {
            start,
            len,
            kind,
            owner: "t",
        }
    }

    fn run(maps: &[Mapping], pm: &FakePageMap, sets: &[Vec<Claim>]) -> Accounting {
        let normalized: Vec<Vec<Claim>> =
            sets.iter().map(|s| normalize_claims(s.clone()).0).collect();
        account(&AccountInput {
            mappings: maps,
            pagemap: pm,
            claim_sets: &normalized,
            exe_path: None,
            limits: &Limits::default(),
        })
        .unwrap()
    }

    #[test]
    fn unclaimed_memory_goes_to_the_default_bucket() {
        let maps = [anon(0x10000, 0x20000)];
        let mut pm = FakePageMap::new();
        pm.set_present(0x10000, 0x14000);
        let a = run(&maps, &pm, &[]);
        assert_eq!(a.rss_bytes, 4 * PS);
        assert_eq!(a.bucket(BucketKind::Anonymous).bytes, 4 * PS);
    }

    #[test]
    fn a_page_is_split_between_claims() {
        let maps = [anon(0x10000, 0x12000)];
        let mut pm = FakePageMap::new();
        pm.set_present(0x10000, 0x12000);
        // Page 0: 1000 live, 500 cached, rest default. Page 1 untouched by claims.
        let claims = vec![
            claim(0x10000, 1000, BucketKind::Live),
            claim(0x10000 + 1000, 500, BucketKind::CachedFree),
        ];
        let a = run(&maps, &pm, &[claims]);
        assert_eq!(a.bucket(BucketKind::Live).bytes, 1000);
        assert_eq!(a.bucket(BucketKind::CachedFree).bytes, 500);
        assert_eq!(a.bucket(BucketKind::Anonymous).bytes, 2 * PS - 1500);
        assert_eq!(a.rss_bytes, 2 * PS);
    }

    #[test]
    fn only_resident_pages_count() {
        let maps = [anon(0x10000, 0x14000)];
        let mut pm = FakePageMap::new();
        pm.set_present(0x11000, 0x12000);
        let claims = vec![claim(0x10000, 4 * PS, BucketKind::Live)];
        let a = run(&maps, &pm, &[claims]);
        assert_eq!(a.bucket(BucketKind::Live).bytes, PS);
        assert_eq!(a.rss_bytes, PS);
    }

    #[test]
    fn swap_is_reported_separately() {
        let maps = [anon(0x10000, 0x14000)];
        let mut pm = FakePageMap::new();
        pm.set_present(0x10000, 0x11000)
            .set_swapped(0x11000, 0x13000);
        let claims = vec![claim(0x10000, 4 * PS, BucketKind::Live)];
        let a = run(&maps, &pm, &[claims]);
        assert_eq!(a.rss_bytes, PS);
        assert_eq!(a.swap_bytes, 2 * PS);
        assert_eq!(a.bucket(BucketKind::Live).bytes, PS);
        assert_eq!(a.bucket(BucketKind::Live).swap_bytes, 2 * PS);
    }

    #[test]
    fn runtime_wins_over_allocator_inside_a_live_block() {
        let maps = [anon(0x10000, 0x12000)];
        let mut pm = FakePageMap::new();
        pm.set_present(0x10000, 0x12000);
        let runtime = vec![claim(0x10800, 0x800, BucketKind::RuntimeLive)];
        let allocator = vec![claim(0x10000, 0x2000, BucketKind::Live)];
        let a = run(&maps, &pm, &[runtime, allocator]);
        assert_eq!(a.bucket(BucketKind::RuntimeLive).bytes, 0x800);
        assert_eq!(a.bucket(BucketKind::Live).bytes, 0x2000 - 0x800);
        assert_eq!(a.set_resident, vec![0x800, 0x2000 - 0x800]);
    }

    #[test]
    fn normalize_cuts_overlaps_and_merges_neighbours() {
        let (n, repaired) = normalize_claims(vec![
            claim(100, 50, BucketKind::Live),
            claim(120, 100, BucketKind::Live),
            claim(0, 10, BucketKind::Fragmented),
            claim(130, 5, BucketKind::CachedFree),
            claim(500, 0, BucketKind::Live),
        ]);
        assert_eq!(repaired, 2);
        assert_eq!(n.len(), 2);
        assert_eq!(
            (n[0].start, n[0].len, n[0].kind),
            (0, 10, BucketKind::Fragmented)
        );
        // The two live claims touch after cutting and merge into [100, 220).
        assert_eq!(
            (n[1].start, n[1].len, n[1].kind),
            (100, 120, BucketKind::Live)
        );
    }

    #[test]
    fn code_and_bss_are_classified() {
        let mut lib = Mapping::new(
            0x1000,
            0x2000,
            Perms::parse("r-xp"),
            MapPath::File("/lib/libx.so".into()),
        );
        lib.inode = 5;
        let mut data = Mapping::new(
            0x2000,
            0x3000,
            Perms::parse("rw-p"),
            MapPath::File("/lib/libx.so".into()),
        );
        data.inode = 5;
        let bss = anon(0x3000, 0x4000);
        let datafile = Mapping::new(
            0x5000,
            0x6000,
            Perms::parse("r--s"),
            MapPath::File("/var/db.bin".into()),
        );
        let guard = Mapping::new(0x7000, 0x8000, Perms::parse("---p"), MapPath::Anonymous);
        let stack = anon(0x8000, 0x8000 + (8 << 20));
        let maps = vec![lib, data, bss, datafile, guard, stack];
        let c = classify_mappings(&maps, None);
        assert_eq!(c[1].kind, BucketKind::Code);
        assert_eq!(c[2].kind, BucketKind::Code);
        assert!(c[2].estimated);
        assert_eq!(c[3].kind, BucketKind::FileMapped);
        assert_eq!(c[5].kind, BucketKind::Stack);
    }

    /// A brute-force version of the rules, one byte at a time.
    fn oracle(
        maps: &[Mapping],
        resident: &[bool],
        sets: &[Vec<Claim>],
        defaults: &[BucketKind],
    ) -> Vec<u64> {
        let mut out = vec![0u64; 14];
        for (mi, m) in maps.iter().enumerate() {
            for addr in m.start..m.end {
                let page = (addr / PS) as usize;
                if !resident.get(page).copied().unwrap_or(false) {
                    continue;
                }
                let mut kind = defaults[mi];
                'sets: for set in sets {
                    // Within a set the claim that starts first wins; ties go to the earlier entry.
                    let mut best: Option<(u64, usize, BucketKind)> = None;
                    for (i, c) in set.iter().enumerate() {
                        if c.len > 0 && addr >= c.start && addr < c.start + c.len {
                            let key = (c.start, i);
                            if best.is_none_or(|(s, j, _)| key < (s, j)) {
                                best = Some((c.start, i, c.kind));
                            }
                        }
                    }
                    if let Some((_, _, k)) = best {
                        kind = k;
                        break 'sets;
                    }
                }
                out[kind.index()] += 1;
            }
        }
        out
    }

    fn kind_strategy() -> impl Strategy<Value = BucketKind> {
        prop::sample::select(vec![
            BucketKind::Live,
            BucketKind::CachedFree,
            BucketKind::Fragmented,
            BucketKind::UnusedTop,
            BucketKind::RuntimeLive,
            BucketKind::AllocatorOverhead,
        ])
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(300))]

        #[test]
        fn buckets_always_sum_to_resident_and_match_the_oracle(
            resident_bits in prop::collection::vec(any::<bool>(), 24),
            swapped_bits in prop::collection::vec(any::<bool>(), 24),
            raw_sets in prop::collection::vec(
                prop::collection::vec((0u64..24 * PS, 0u64..6 * PS, kind_strategy()), 0..12),
                0..4,
            ),
        ) {
            // Three mappings with a hole between them: pages 0-9, 12-17, 18-23.
            let maps = vec![
                anon(0, 10 * PS),
                anon(12 * PS, 18 * PS),
                Mapping::new(18 * PS, 24 * PS, Perms::parse("r--p"), MapPath::Special("[vvar]".into())),
            ];
            let defaults = [BucketKind::Anonymous, BucketKind::Anonymous, BucketKind::Kernel];
            let mut pm = FakePageMap::new();
            let mut resident = vec![false; 24];
            for (p, r) in resident_bits.iter().enumerate() {
                let in_map = p < 10 || (12..24).contains(&p);
                if !in_map { continue; }
                if *r {
                    pm.set_present(p as u64 * PS, (p as u64 + 1) * PS);
                    resident[p] = true;
                } else if swapped_bits[p] {
                    pm.set_swapped(p as u64 * PS, (p as u64 + 1) * PS);
                }
            }
            let sets: Vec<Vec<Claim>> = raw_sets
                .iter()
                .map(|s| s.iter().map(|(a, l, k)| claim(*a, *l, *k)).collect())
                .collect();
            let normalized: Vec<Vec<Claim>> = sets.iter().map(|s| normalize_claims(s.clone()).0).collect();
            for n in &normalized {
                for w in n.windows(2) {
                    prop_assert!(w[0].end() <= w[1].start);
                }
            }
            let a = account(&AccountInput {
                mappings: &maps,
                pagemap: &pm,
                claim_sets: &normalized,
                exe_path: None,
                limits: &Limits::default(),
            }).unwrap();
            let sum: u64 = a.buckets.iter().map(|b| b.bytes).sum();
            prop_assert_eq!(sum, a.rss_bytes);
            let expected_rss = resident.iter().enumerate()
                .filter(|(p, r)| **r && (*p < 10 || *p >= 12)).count() as u64 * PS;
            prop_assert_eq!(a.rss_bytes, expected_rss);
            let want = oracle(&maps, &resident, &sets, &defaults);
            for k in BucketKind::ALL {
                prop_assert_eq!(a.bucket(k).bytes, want[k.index()], "bucket {:?}", k);
            }
            let swap_sum: u64 = a.buckets.iter().map(|b| b.swap_bytes).sum();
            prop_assert_eq!(swap_sum, a.swap_bytes);
            let set_sum: u64 = a.set_resident.iter().sum();
            let claimed_kinds: u64 = [
                BucketKind::Live, BucketKind::CachedFree, BucketKind::Fragmented,
                BucketKind::UnusedTop, BucketKind::RuntimeLive, BucketKind::AllocatorOverhead,
            ].iter().map(|k| a.bucket(*k).bytes).sum();
            prop_assert_eq!(set_sum, claimed_kinds);
        }

        #[test]
        fn normalize_gives_sorted_disjoint_claims_that_cover_the_same_bytes(
            raw in prop::collection::vec((0u64..2000, 0u64..300, kind_strategy()), 0..40),
        ) {
            let claims: Vec<Claim> = raw.iter().map(|(a, l, k)| claim(*a, *l, *k)).collect();
            let (n, _) = normalize_claims(claims.clone());
            for w in n.windows(2) {
                prop_assert!(w[0].end() <= w[1].start);
            }
            for addr in 0..2400u64 {
                let before = claims.iter().any(|c| addr >= c.start && addr < c.start + c.len);
                let after = n.iter().any(|c| addr >= c.start && addr < c.end());
                prop_assert_eq!(before, after);
            }
        }
    }
}
