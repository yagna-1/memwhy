//! Tests of the whole glibc decoder on synthetic processes.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use super::testkit::{Item, Spec, SyntheticProcess, HEAP_START};
use super::*;
use crate::account::{account, AccountInput};
use crate::decoder::Decoder;
use crate::model::BucketKind;
use crate::proc::{FakeMemory, ReadError};

fn decode_spec(spec: &Spec) -> (SyntheticProcess, Decoded) {
    let p = SyntheticProcess::build(spec);
    let d = GlibcDecoder.decode(&p.target()).unwrap();
    (p, d)
}

fn check_exact(spec: &Spec) {
    let (p, d) = decode_spec(spec);
    let e = &p.expect;
    let s = &d.stats;
    // The tcache structures are allocator overhead and count as neither live
    // nor cached.
    assert_eq!(s.live_bytes, e.live_bytes, "live bytes");
    assert_eq!(s.live_blocks, e.live_blocks, "live blocks");
    assert!(
        s.overhead_bytes >= p.tcache_chunks.len() as u64 * spec.tcache.chunk,
        "overhead"
    );
    assert_eq!(s.cached_bytes, e.cached_bytes, "cached bytes");
    assert_eq!(s.cached_blocks, e.cached_blocks, "cached blocks");
    assert_eq!(s.free_bytes, e.free_bytes, "free bytes");
    assert_eq!(s.free_blocks, e.free_blocks, "free blocks");
    assert_eq!(s.unused_top_bytes, e.top_bytes, "top bytes");
    assert_eq!(d.confidence, Confidence::Exact, "{:?}", d.notes);
}

#[test]
fn recent_glibc_with_safe_linking() {
    check_exact(&Spec::small_main_heap());
}

#[test]
fn glibc_226_layout_with_plain_pointers() {
    check_exact(&Spec::small_main_heap().v226());
}

#[test]
fn a_tcache_structure_with_a_leftover_16_bytes_is_still_found() {
    for spec in [Spec::small_main_heap(), Spec::small_main_heap().v242()] {
        let spec = Spec {
            tcache_slack: 16,
            ..spec
        };
        let (p, d) = decode_spec(&spec);
        assert_eq!(d.stats.cached_bytes, p.expect.cached_bytes);
        assert_eq!(d.stats.live_bytes, p.expect.live_bytes);
        assert!(d.stats.overhead_bytes >= spec.tcache.chunk + 16);
    }
}

#[test]
fn glibc_228_has_one_byte_tcache_counts_and_a_smaller_structure() {
    let spec = Spec::small_main_heap().with_threads().v228();
    assert_eq!(spec.tcache.chunk, 0x250);
    check_exact(&spec);
    // The same structure found when it sits in a shared arena, 16 bytes larger.
    let slack = Spec {
        tcache_slack: 16,
        ..spec
    };
    let (p, d) = decode_spec(&slack);
    assert_eq!(d.stats.cached_bytes, p.expect.cached_bytes);
    assert_eq!(d.stats.live_bytes, p.expect.live_bytes);
}

#[test]
fn glibc_242_tcache_layout() {
    check_exact(&Spec::small_main_heap().v242());
}

#[test]
fn glibc_242_layout_with_a_misleading_version_string() {
    // The decoder must read the layout from the bytes, not from the version.
    let mut spec = Spec::small_main_heap().v242();
    spec.version = Some("2.28");
    check_exact(&spec);
    let mut spec = Spec::small_main_heap();
    spec.version = None;
    check_exact(&spec);
    let mut spec = Spec::small_main_heap().v226();
    spec.version = Some("2.39");
    check_exact(&spec);
}

#[test]
fn thread_arenas_and_older_heaps() {
    for spec in [
        Spec::small_main_heap().with_threads(),
        Spec::small_main_heap().with_threads().v226(),
        Spec::small_main_heap().with_threads().v242(),
    ] {
        check_exact(&spec);
        let (p, d) = decode_spec(&spec);
        assert_eq!(d.stats.arenas.len(), 3);
        assert_eq!(d.stats.arenas.iter().filter(|a| a.main).count(), 1);
        assert_eq!(d.stats.arenas.iter().map(|a| a.heaps).sum::<u32>(), 4);
        assert_eq!(p.thread_arenas.len(), 2);
        assert_eq!(p.region_starts.len(), 4);
    }
}

#[test]
fn both_kinds_of_second_fence_post_are_understood() {
    for sized in [false, true] {
        let spec = Spec {
            sized_second_fence: sized,
            ..Spec::small_main_heap().with_threads()
        };
        check_exact(&spec);
    }
}

#[test]
fn heaps_split_into_many_mappings_are_walked_as_one() {
    for spec in [
        Spec::small_main_heap().with_threads(),
        Spec::small_main_heap().with_threads().v242(),
    ] {
        let mut p = SyntheticProcess::build(&spec);
        p.split_heaps_into_pages();
        assert!(p.maps.len() > 30, "{} mappings", p.maps.len());
        let d = GlibcDecoder.decode(&p.target()).unwrap();
        assert_eq!(d.stats.live_bytes, p.expect.live_bytes);
        assert_eq!(d.stats.free_bytes, p.expect.free_bytes);
        assert_eq!(d.stats.cached_bytes, p.expect.cached_bytes);
        assert_eq!(d.stats.arenas.len(), 3);
        assert_eq!(d.confidence, Confidence::Exact, "{:?}", d.notes);
        assert!(
            d.claims.iter().all(|c| c.kind != BucketKind::Unknown),
            "undecoded bytes"
        );
    }
}

#[test]
fn mmapped_blocks_default_and_tuned_sizes() {
    let mut spec = Spec::small_main_heap();
    // Adjacent blocks merge into one mapping in a real kernel; sizes below
    // the default threshold appear when M_MMAP_THRESHOLD is lowered.
    spec.mmapped = vec![0x50_0000, 0x50_0000, 0x2000, 0x1000, 0x20_0000];
    let (p, d) = decode_spec(&spec);
    assert_eq!(d.stats.live_bytes, p.expect.live_bytes);
    assert_eq!(
        p.expect.mmapped_bytes,
        0x50_0000 * 2 + 0x2000 + 0x1000 + 0x20_0000
    );
    assert_eq!(d.confidence, Confidence::Exact);
}

#[test]
fn idle_arena_claims_nothing() {
    let mut spec = Spec::small_main_heap();
    spec.idle = true;
    let (_, d) = decode_spec(&spec);
    assert!(d.claims.is_empty());
    assert_eq!(d.stats.live_bytes, 0);
    assert!(
        d.notes
            .iter()
            .any(|n| n.contains("not been used") || n.contains("unused")),
        "{:?}",
        d.notes
    );
    assert_eq!(d.confidence, Confidence::Exact);
}

#[test]
fn no_libc_means_absent() {
    let mut p = SyntheticProcess::build(&Spec::small_main_heap());
    p.exe.libcs.clear();
    assert_eq!(GlibcDecoder.detect(&p.target()), Detection::Absent);
    assert!(GlibcDecoder.decode(&p.target()).is_err());
}

#[test]
fn detect_reports_version_and_evidence() {
    let p = SyntheticProcess::build(&Spec::small_main_heap());
    match GlibcDecoder.detect(&p.target()) {
        Detection::Present { version, evidence } => {
            assert_eq!(version.as_deref(), Some("2.35"));
            assert!(evidence.contains("libc.so.6"));
        }
        Detection::Absent => panic!("glibc should be present"),
    }
}

#[test]
fn claims_account_exactly_with_a_page_table() {
    let (p, d) = decode_spec(&Spec::small_main_heap().with_threads());
    let pm = p.all_resident();
    let acc = account(&AccountInput {
        mappings: &p.maps,
        pagemap: &pm,
        claim_sets: &[crate::account::normalize_claims(d.claims.clone()).0],
        exe_path: None,
        limits: &p.limits,
    })
    .unwrap();
    let sum: u64 = acc.buckets.iter().map(|b| b.bytes).sum();
    assert_eq!(sum, acc.rss_bytes);
    assert_eq!(acc.bucket(BucketKind::Live).bytes, d.stats.live_bytes);
    assert_eq!(
        acc.bucket(BucketKind::CachedFree).bytes,
        d.stats.cached_bytes
    );
    assert_eq!(acc.bucket(BucketKind::Fragmented).bytes, d.stats.free_bytes);
    assert_eq!(
        acc.bucket(BucketKind::UnusedTop).bytes,
        d.stats.unused_top_bytes
    );
}

#[test]
fn reclaimable_pages_inside_free_chunks_and_top() {
    let mut spec = Spec::small_main_heap();
    spec.main_items = vec![
        Item::Live(0x100),
        Item::Free(0x4000),
        Item::Live(0x100),
        Item::Free(0x3000),
        Item::Live(0x100),
    ];
    let (p, d) = decode_spec(&spec);
    let pm = p.all_resident();
    let acc = account(&AccountInput {
        mappings: &p.maps,
        pagemap: &pm,
        claim_sets: &[crate::account::normalize_claims(d.claims.clone()).0],
        exe_path: None,
        limits: &p.limits,
    })
    .unwrap();
    let got = acc.resident_in(&p.maps, &d.stats.reclaimable_ranges);
    // Free chunk 1 starts at HEAP + 0x290 (tcache) + 0x100; its first whole
    // page after the 48-byte header and its last whole page before the end
    // bound what can be released. The top chunk adds everything after its
    // first page boundary.
    let c1 = HEAP_START + 0x290 + 0x100;
    let r1_start = (c1 + 48 + 4095) & !4095;
    let r1_end = (c1 + 0x4000) & !4095;
    let c2 = c1 + 0x4000 + 0x100;
    let r2_start = (c2 + 48 + 4095) & !4095;
    let r2_end = (c2 + 0x3000) & !4095;
    let top = c2 + 0x3000 + 0x100;
    let r3_start = (top + 33 + 4095) & !4095;
    let r3_end = HEAP_START + spec.heap_len;
    let want = (r1_end - r1_start) + (r2_end - r2_start) + (r3_end - r3_start);
    assert_eq!(got, want);
}

#[test]
fn two_libc_copies_are_both_decoded_and_reported() {
    let a = SyntheticProcess::build(&Spec::small_main_heap());
    let mut p = SyntheticProcess::build(&Spec::small_main_heap());
    // A second libc image whose main arena is idle: same data at another place.
    let second_base = 0x7e00_0000_0000u64;
    let mut idle_spec = Spec::small_main_heap();
    idle_spec.idle = true;
    let idle = SyntheticProcess::build(&idle_spec);
    // Rebase the idle image by copying its data mapping contents.
    let mut data = vec![0u8; 0x4000];
    idle.mem
        .read_exact_at(super::testkit::LIBC_DATA, &mut data)
        .unwrap();
    // The idle arena's pointers refer to its own address; shift them.
    let delta = (second_base + 0x20_0000).wrapping_sub(super::testkit::LIBC_DATA);
    for chunk in data.chunks_exact_mut(8) {
        let v = u64::from_le_bytes(chunk.try_into().unwrap());
        if (super::testkit::LIBC_DATA..super::testkit::LIBC_DATA + 0x4000).contains(&v) {
            chunk.copy_from_slice(&v.wrapping_add(delta).to_le_bytes());
        }
    }
    p.mem.map(second_base + 0x20_0000, data);
    let mut extra = crate::proc::Mapping::new(
        second_base + 0x20_0000,
        second_base + 0x20_4000,
        crate::proc::Perms::parse("rw-p"),
        crate::proc::MapPath::File("/opt/other/libc.so.6".into()),
    );
    extra.inode = 99;
    p.maps.push(extra);
    p.maps.sort_by_key(|m| m.start);
    let mut libc2 = p.exe.libcs[0].clone();
    libc2.image.path = "/opt/other/libc.so.6".into();
    libc2.image.map_start = second_base;
    libc2.image.map_end = second_base + 0x20_4000;
    p.exe.libcs.push(libc2);
    let d = GlibcDecoder.decode(&p.target()).unwrap();
    assert!(
        d.notes.iter().any(|n| n.contains("2 copies")),
        "{:?}",
        d.notes
    );
    // The first copy still decodes exactly.
    let d1 = GlibcDecoder.decode(&a.target()).unwrap();
    assert_eq!(d.stats.live_bytes, d1.stats.live_bytes);
}

// --- hostile and broken memory -------------------------------------------

#[test]
fn a_corrupt_size_field_is_reported_not_trusted() {
    let spec = Spec::small_main_heap();
    let mut p = SyntheticProcess::build(&spec);
    // Smash the size field of the third chunk after the tcache structure.
    let victim = HEAP_START + 0x290 + 0x40 + 0x110 + 8;
    assert!(p.mem.write_u64(victim, 0xdead_beef_dead_beef));
    let d = GlibcDecoder.decode(&p.target()).unwrap();
    assert!(
        matches!(d.confidence, Confidence::Estimated(_)),
        "{:?}",
        d.confidence
    );
    assert!(d.claims.iter().any(|c| c.kind == BucketKind::Unknown));
    let total: u64 = d
        .claims
        .iter()
        .filter(|c| c.start >= HEAP_START && c.start < HEAP_START + spec.heap_len)
        .map(|c| c.len)
        .sum();
    assert!(total <= spec.heap_len);
}

#[test]
fn zero_size_chunks_do_not_loop_forever() {
    let spec = Spec::small_main_heap();
    let mut p = SyntheticProcess::build(&spec);
    let first_user_chunk = HEAP_START + 0x290;
    assert!(p.mem.write_u64(first_user_chunk + 8, 0));
    let d = GlibcDecoder.decode(&p.target()).unwrap();
    assert!(matches!(d.confidence, Confidence::Estimated(_)));
}

#[test]
fn a_cycle_in_a_fast_bin_ends() {
    let spec = Spec::small_main_heap();
    let mut p = SyntheticProcess::build(&spec);
    // The fast bin head chunk points to itself (scrambled the way the spec links).
    let arena = p.main_arena;
    let head_addr = arena + spec.arena.fast + 8; // bin of size 0x30
    let head = p.mem.read_u64(head_addr).unwrap();
    assert_ne!(head, 0);
    assert!(p.mem.write_u64(head + 16, ((head + 16) >> 12) ^ head));
    let d = GlibcDecoder.decode(&p.target()).unwrap();
    assert!(
        matches!(d.confidence, Confidence::Estimated(_)),
        "{:?}",
        d.confidence
    );
}

#[test]
fn a_tcache_chain_that_leaves_the_heap_is_cut() {
    let spec = Spec::small_main_heap();
    let mut p = SyntheticProcess::build(&spec);
    let first_tcache_entry = {
        let user = p.tcache_chunks[0] + 16;
        // Bin of chunk size 0x50 is index 3.
        p.mem.read_u64(user + spec.tcache.entries + 3 * 8).unwrap()
    };
    assert_ne!(first_tcache_entry, 0);
    assert!(p.mem.write_u64(first_tcache_entry, 0x4141_4141_4141_4140));
    let d = GlibcDecoder.decode(&p.target()).unwrap();
    assert!(d.stats.cached_blocks < p.expect.cached_blocks);
}

#[test]
fn truncated_heap_memory_degrades_without_panicking() {
    // Cut the heap short: the mapping says it is longer than the bytes there.
    let spec = Spec::small_main_heap();
    let mut p = SyntheticProcess::build(&spec);
    let mut shorter = FakeMemory::new();
    let mut data = vec![0u8; 0x4000];
    p.mem
        .read_exact_at(super::testkit::LIBC_DATA, &mut data)
        .unwrap();
    shorter.map(super::testkit::LIBC_DATA, data);
    let mut heap = vec![0u8; 0x1000];
    p.mem.read_exact_at(HEAP_START, &mut heap).unwrap();
    shorter.map(HEAP_START, heap);
    p.mem = shorter;
    let d = GlibcDecoder.decode(&p.target()).unwrap();
    assert!(matches!(d.confidence, Confidence::Estimated(_)));
}

/// Mutates memory while it is being read, like a busy program does.
struct Tearing<'a> {
    inner: &'a FakeMemory,
    reads: std::cell::Cell<u32>,
    top_addr: u64,
    first_top: u64,
    other_top: u64,
}

impl Memory for Tearing<'_> {
    fn read_exact_at(&self, addr: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        let n = self.reads.get();
        self.reads.set(n + 1);
        if addr == self.top_addr && buf.len() == 8 {
            // The first two reads of `top` (before and after the first walk)
            // disagree; later ones are stable.
            let v = if n < 3 {
                if n % 2 == 0 {
                    self.first_top
                } else {
                    self.other_top
                }
            } else {
                self.first_top
            };
            buf.copy_from_slice(&v.to_le_bytes());
            return Ok(());
        }
        self.inner.read_exact_at(addr, buf)
    }
}

#[test]
fn a_torn_read_is_retried_and_then_clean() {
    let spec = Spec::small_main_heap();
    let p = SyntheticProcess::build(&spec);
    let top_addr = p.main_arena + spec.arena.top;
    let real_top = p.mem.read_u64(top_addr).unwrap();
    let t = Tearing {
        inner: &p.mem,
        reads: std::cell::Cell::new(0),
        top_addr,
        first_top: real_top,
        other_top: real_top - 0x10,
    };
    let target = Target {
        pid: 1,
        maps: &p.maps,
        mem: &t,
        exe: &p.exe,
        limits: &p.limits,
    };
    let d = GlibcDecoder.decode(&target).unwrap();
    assert_eq!(d.confidence, Confidence::Exact, "{:?}", d.notes);
}

#[test]
fn a_permanently_torn_top_is_reported() {
    let spec = Spec::small_main_heap();
    let p = SyntheticProcess::build(&spec);
    let top_addr = p.main_arena + spec.arena.top;
    let real_top = p.mem.read_u64(top_addr).unwrap();
    let t = Tearing {
        inner: &p.mem,
        reads: std::cell::Cell::new(0),
        top_addr,
        first_top: real_top,
        other_top: real_top - 0x10,
    };
    // Make every read after the first disagree with the previous one.
    struct Flip<'a>(Tearing<'a>);
    impl Memory for Flip<'_> {
        fn read_exact_at(&self, addr: u64, buf: &mut [u8]) -> Result<(), ReadError> {
            if addr == self.0.top_addr && buf.len() == 8 {
                let n = self.0.reads.get();
                self.0.reads.set(n + 1);
                let v = if n % 2 == 0 {
                    self.0.first_top
                } else {
                    self.0.other_top
                };
                buf.copy_from_slice(&v.to_le_bytes());
                return Ok(());
            }
            self.0.inner.read_exact_at(addr, buf)
        }
    }
    let flip = Flip(t);
    let target = Target {
        pid: 1,
        maps: &p.maps,
        mem: &flip,
        exe: &p.exe,
        limits: &p.limits,
    };
    let d = GlibcDecoder.decode(&target).unwrap();
    assert!(
        matches!(d.confidence, Confidence::Estimated(_)),
        "{:?}",
        d.confidence
    );
}

mod fuzz {
    use super::*;
    use proptest::prelude::*;

    fn flip_bytes(p: &mut SyntheticProcess, edits: &[(u64, u8)]) {
        let ranges: Vec<(u64, u64)> = p
            .maps
            .iter()
            .filter(|m| m.perms.read && m.perms.write)
            .map(|m| (m.start, m.end))
            .collect();
        for (r, b) in edits {
            let (s, e) = ranges[(*r as usize) % ranges.len()];
            let addr = s + (r.wrapping_mul(0x9e37_79b9_7f4a_7c15) % (e - s));
            let _ = p.mem.write(addr, &[*b]);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(400))]

        #[test]
        fn random_byte_damage_never_panics_and_stays_bounded(
            edits in prop::collection::vec((any::<u64>(), any::<u8>()), 1..60),
            threads in any::<bool>(),
            old_layout in any::<bool>(),
        ) {
            let mut spec = Spec::small_main_heap();
            spec.mmapped = vec![0x20_0000, 0x1000];
            if threads { spec = spec.with_threads(); }
            if old_layout { spec = spec.v226(); }
            let mut p = SyntheticProcess::build(&spec);
            flip_bytes(&mut p, &edits);
            p.limits.max_claims = 10_000;
            let started = std::time::Instant::now();
            if let Ok(d) = GlibcDecoder.decode(&p.target()) {
                let total: u64 = d.claims.iter().map(|c| c.len).sum();
                // Claims never exceed the address space that is mapped.
                let mapped: u64 = p.maps.iter().map(|m| m.len()).sum();
                prop_assert!(total <= mapped.saturating_mul(2));
                prop_assert!(d.claims.len() <= 10_000 + 64);
            }
            prop_assert!(started.elapsed().as_secs() < 20);
        }

        #[test]
        fn pure_garbage_memory_is_harmless(garbage in prop::collection::vec(any::<u8>(), 0x4000..0x8000)) {
            let spec = Spec::small_main_heap();
            let mut p = SyntheticProcess::build(&spec);
            let mut mem = FakeMemory::new();
            mem.map(super::super::testkit::LIBC_DATA, garbage.clone());
            mem.map(HEAP_START, garbage);
            p.mem = mem;
            let _ = GlibcDecoder.decode(&p.target());
        }
    }
}
