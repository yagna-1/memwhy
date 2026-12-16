//! Finding glibc's arenas in a process whose libc is stripped.
//!
//! `main_arena` is recognised by shape: all 254 bin pointers either point
//! back at their own bin header or into writable memory, `top` is either the
//! initial value or in writable memory, and `next` points back at the arena
//! or at another arena. Random data does not look like that. The arenas of
//! other threads are then followed through `next` and each one is confirmed
//! through the `heap_info` that sits at the start of its 64 MiB-aligned heap.

use std::collections::HashSet;

use crate::decoder::Target;
use crate::proc::{MapPath, Mapping, Memory, MemoryExt};

use super::layout::{word, ArenaLayout, ARENA_LAYOUTS, BIN_POINTERS, HEAP_MAX_SIZE, NFASTBINS};

/// How much of a candidate data segment is scanned, in total.
const SCAN_CAP: u64 = 64 << 20;
/// Size of one scan window.
const SCAN_WINDOW: usize = 1 << 20;

/// One `malloc_state`.
#[derive(Debug, Clone)]
pub(super) struct Arena {
    /// Address of the structure.
    pub addr: u64,
    /// Layout it was recognised with.
    pub layout: ArenaLayout,
    /// The arena that grows with `brk` (it lives in libc's data segment).
    pub main: bool,
    /// Current `top` chunk.
    pub top: u64,
    /// Heads of the fast bins.
    pub fastbins: [u64; NFASTBINS],
    /// `system_mem`: bytes obtained from the system.
    pub system_mem: u64,
    /// `top` still has its initial value: the arena has never allocated.
    pub never_used: bool,
    /// `next` pointer.
    pub next: u64,
}

/// What discovery found.
#[derive(Debug, Default)]
pub(super) struct Discovery {
    /// Main arena first, then the others in `next` order.
    pub arenas: Vec<Arena>,
    /// Remarks in plain words.
    pub notes: Vec<String>,
    /// Number of distinct glibc copies that were looked at.
    pub copies_seen: usize,
    /// Number of copies in which a main arena was found.
    pub copies_with_arena: usize,
}

fn rw_mapped(maps: &[Mapping], addr: u64) -> bool {
    let idx = maps.partition_point(|m| m.end <= addr);
    maps.get(idx)
        .is_some_and(|m| m.start <= addr && m.perms.read && m.perms.write)
}

/// Decides whether `buf` (starting at the arena) is a `malloc_state` at
/// address `addr`. Returns the parsed arena when it is.
pub(super) fn parse_arena(
    buf: &[u8],
    addr: u64,
    l: &ArenaLayout,
    maps: &[Mapping],
) -> Option<Arena> {
    if buf.len() < usize::try_from(l.size).ok()? {
        return None;
    }
    let bins_base = addr.checked_add(l.bins)?;
    for k in 0..(BIN_POINTERS as u64 / 2) {
        let own = bins_base.wrapping_add(k * 16).wrapping_sub(16);
        for slot in 0..2 {
            let v = word(buf, l.bins + k * 16 + slot * 8);
            let ok = v == own || (v != 0 && v % 16 == 0 && rw_mapped(maps, v));
            if !ok {
                return None;
            }
        }
    }
    let initial_top = bins_base.wrapping_sub(16);
    let top = word(buf, l.top);
    let never_used = top == initial_top;
    if !never_used && !(top % 16 == 0 && rw_mapped(maps, top)) {
        return None;
    }
    let next = word(buf, l.next);
    if next != addr && !(next != 0 && next % 8 == 0 && rw_mapped(maps, next)) {
        return None;
    }
    let mut fastbins = [0u64; NFASTBINS];
    for (i, f) in fastbins.iter_mut().enumerate() {
        *f = word(buf, l.fast + (i as u64) * 8);
    }
    Some(Arena {
        addr,
        layout: *l,
        main: false,
        top,
        fastbins,
        system_mem: word(buf, l.system_mem),
        never_used,
        next,
    })
}

fn read_arena(mem: &dyn Memory, addr: u64, l: &ArenaLayout, maps: &[Mapping]) -> Option<Arena> {
    let mut buf = vec![0u8; usize::try_from(l.size).ok()?];
    mem.read_exact_at(addr, &mut buf).ok()?;
    parse_arena(&buf, addr, l, maps)
}

/// Writable mappings that belong to one libc image, plus the zero-filled
/// tail that follows it.
fn data_mappings<'a>(maps: &'a [Mapping], start: u64, end: u64) -> Vec<&'a Mapping> {
    let mut out: Vec<&Mapping> = maps
        .iter()
        .filter(|m| {
            m.end > start && m.start < end && m.perms.read && m.perms.write && !m.perms.shared
        })
        .collect();
    if let Some(tail) = maps
        .iter()
        .find(|m| m.start == end && m.perms.read && m.perms.write && m.is_anonymous_like())
    {
        out.push(tail);
    }
    out
}

/// Scans the data of one libc copy for `main_arena`.
fn find_main_in_image(
    t: &Target,
    mem: &dyn Memory,
    start: u64,
    end: u64,
    symbol: Option<u64>,
) -> Option<Arena> {
    if let Some(sym) = symbol {
        for l in &ARENA_LAYOUTS {
            if let Some(a) = read_arena(mem, sym, l, t.maps) {
                return Some(a);
            }
        }
    }
    let mut scanned = 0u64;
    let mut buf = vec![0u8; SCAN_WINDOW];
    for m in data_mappings(t.maps, start, end) {
        let mut pos = m.start;
        while pos < m.end && scanned < SCAN_CAP {
            if t.limits.expired() {
                return None;
            }
            let want = usize::try_from(m.end - pos)
                .unwrap_or(usize::MAX)
                .min(SCAN_WINDOW);
            let window = buf.get_mut(..want)?;
            let got = t.mem.read_prefix(pos, window);
            scanned = scanned.saturating_add(got as u64);
            let data = buf.get(..got)?;
            let max_size = ARENA_LAYOUTS.iter().map(|l| l.size).max().unwrap_or(0);
            let last_start = (got as u64).saturating_sub(max_size);
            let mut off = 0u64;
            while off <= last_start {
                let slice = usize::try_from(off).ok().and_then(|o| data.get(o..))?;
                for l in &ARENA_LAYOUTS {
                    if let Some(mut a) = parse_arena(slice, pos + off, l, t.maps) {
                        a.main = true;
                        return Some(a);
                    }
                }
                off += 8;
            }
            if got == 0 {
                // Unreadable or swapped out here: move on one page.
                pos = pos.saturating_add(4096);
            } else if pos.saturating_add(got as u64) >= m.end {
                break;
            } else {
                // Overlap windows so an arena at the edge is not cut in half.
                pos = pos.saturating_add((got as u64).saturating_sub(max_size).max(4096));
            }
        }
    }
    None
}

/// Finds every glibc arena of the process.
pub(super) fn discover(t: &Target, mem: &dyn Memory) -> Discovery {
    let mut d = Discovery::default();
    let mut images: Vec<(String, u64, u64, Option<u64>)> = Vec::new();
    for libc in &t.exe.libcs {
        if libc.kind != crate::proc::LibcKind::Glibc {
            continue;
        }
        images.push((
            libc.image.path.to_string_lossy().into_owned(),
            libc.image.map_start,
            libc.image.map_end,
            libc.image.symbol("main_arena"),
        ));
    }
    d.copies_seen = images.len();
    let mut seen_addrs: HashSet<u64> = HashSet::new();
    for (label, start, end, sym) in images {
        let Some(mut main) = find_main_in_image(t, mem, start, end, sym) else {
            d.notes.push(format!(
                "the glibc copy {label} is loaded but its malloc arena could not be found"
            ));
            continue;
        };
        main.main = true;
        if seen_addrs.contains(&main.addr) {
            continue;
        }
        d.copies_with_arena = d.copies_with_arena.saturating_add(1);
        let main_index = d.arenas.len();
        let mut layout = main.layout;
        let mut cur = main.next;
        // Where the main arena may really start, whichever layout is right.
        let bins_base = main.addr.saturating_add(main.layout.bins);
        let main_addrs: Vec<u64> = ARENA_LAYOUTS
            .iter()
            .map(|l| bins_base.saturating_sub(l.bins))
            .collect();
        seen_addrs.extend(main_addrs.iter().copied());
        d.arenas.push(main);
        let mut steps = 0usize;
        while !main_addrs.contains(&cur) && cur != 0 && steps < t.limits.max_arenas {
            steps += 1;
            if !seen_addrs.insert(cur) {
                break;
            }
            // A non-main arena sits at the start of a 64 MiB-aligned heap,
            // and the first word of that heap points back at the arena.
            let base = cur & !(HEAP_MAX_SIZE - 1);
            let confirmed = mem.read_u64(base).is_ok_and(|ar_ptr| ar_ptr == cur)
                && cur.saturating_sub(base) < 0x1000;
            if !confirmed {
                d.notes.push(format!(
                    "arena list stopped at {cur:#x}: it is not at the start of a heap"
                ));
                break;
            }
            // The two layouts differ only by the 8 bytes of `have_fastchunks`,
            // so the main arena looks the same under both, one address apart.
            // A thread arena has a known address and settles which is right.
            let layouts = std::iter::once(layout)
                .chain(ARENA_LAYOUTS.iter().copied().filter(|l| *l != layout));
            let Some(a) = layouts
                .into_iter()
                .find_map(|l| read_arena(mem, cur, &l, t.maps))
            else {
                d.notes.push(format!(
                    "arena at {cur:#x} did not look like a malloc_state"
                ));
                break;
            };
            if a.layout != layout {
                layout = a.layout;
                if let Some(m) = d.arenas.get_mut(main_index) {
                    let bins_base = m.addr.saturating_add(m.layout.bins);
                    m.addr = bins_base.saturating_sub(layout.bins);
                    m.layout = layout;
                }
            }
            cur = a.next;
            d.arenas.push(a);
        }
    }
    d
}

/// A hint that the program uses another allocator, for the idle case.
pub(super) fn other_allocator_hint(t: &Target) -> Option<String> {
    let names = [
        ("jemalloc", "jemalloc"),
        ("tcmalloc", "tcmalloc"),
        ("mimalloc", "mimalloc"),
        ("snmalloc", "snmalloc"),
        ("libhoard", "Hoard"),
    ];
    for m in t.maps {
        if let MapPath::File(p) = &m.path {
            let n = p.file_name()?.to_string_lossy().to_ascii_lowercase();
            if let Some((_, label)) = names.iter().find(|(k, _)| n.contains(k)) {
                return Some(format!("{label} is loaded ({})", p.display()));
            }
        }
    }
    for (symbol, label) in [
        ("je_malloc", "jemalloc"),
        ("tc_malloc", "tcmalloc"),
        ("mi_malloc", "mimalloc"),
    ] {
        if t.exe.symbol(symbol).is_some() {
            return Some(format!("{label} is linked into the executable"));
        }
    }
    None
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
    use crate::decoders::glibc::testkit::SyntheticProcess;

    #[test]
    fn finds_main_arena_by_shape_in_an_unstripped_free_image() {
        let p = SyntheticProcess::build(&crate::decoders::glibc::testkit::Spec::small_main_heap());
        let t = p.target();
        let d = discover(&t, t.mem);
        assert_eq!(d.arenas.len(), 1);
        assert!(d.arenas[0].main);
        assert_eq!(d.arenas[0].addr, p.main_arena);
    }

    #[test]
    fn random_data_is_not_an_arena() {
        let maps = vec![Mapping::new(
            0x1000,
            0x3000,
            crate::proc::Perms::parse("rw-p"),
            MapPath::Anonymous,
        )];
        let buf = vec![0xabu8; 4000];
        for l in &ARENA_LAYOUTS {
            assert!(parse_arena(&buf, 0x1000, l, &maps).is_none());
        }
        let zeros = vec![0u8; 4000];
        for l in &ARENA_LAYOUTS {
            assert!(parse_arena(&zeros, 0x1000, l, &maps).is_none());
        }
    }
}
