//! Builds synthetic glibc processes for tests: an address space with a libc
//! data segment holding `main_arena`, a `[heap]`, optional thread arenas and
//! mmapped blocks, laid out exactly as glibc lays them out. Because the
//! builder knows what it put there, the expected totals are exact.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use crate::decoder::Target;
use crate::limits::Limits;
use crate::proc::{
    ExeInfo, FakeMemory, FakePageMap, ImageInfo, LibcInfo, LibcKind, LinkKind, MapPath, Mapping,
    Perms,
};

use super::layout::{
    align_up, ArenaLayout, TcacheLayout, ARENA_V226, ARENA_V227, HEAP_MAX_SIZE, IS_MMAPPED,
    NFASTBINS, PREV_INUSE, TCACHE_V226, TCACHE_V230, TCACHE_V242,
};

pub(super) const LIBC_BASE: u64 = 0x7f00_0000_0000;
pub(super) const LIBC_TEXT: u64 = 0x10_0000;
pub(super) const LIBC_DATA: u64 = LIBC_BASE + 0x20_0000;
pub(super) const LIBC_DATA_LEN: u64 = 0x4000;
pub(super) const MAIN_ARENA_OFF: u64 = 0x240;
pub(super) const HEAP_START: u64 = 0x5555_5555_9000;
pub(super) const THREAD_HEAP: u64 = 0x7f00_4000_0000;
pub(super) const MMAP_AREA: u64 = 0x7f10_0000_0000;
pub(super) const TCACHE_COUNT: u16 = 7;

/// One chunk to place in a heap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Item {
    /// In use by the program.
    Live(u64),
    /// Free, in a normal bin.
    Free(u64),
    /// Free, in a fast bin.
    Fast(u64),
    /// Free, in the tcache of the arena's first thread.
    Tcache(u64),
}

/// A thread arena to build.
#[derive(Debug, Clone)]
pub(super) struct ThreadSpec {
    pub items: Vec<Item>,
    /// Committed bytes of the heap, a multiple of 4096.
    pub committed: u64,
    /// Chunks of an older heap of the same arena, ending in fence posts.
    pub older_items: Vec<Item>,
}

/// What to build.
#[derive(Debug, Clone)]
pub(super) struct Spec {
    pub arena: ArenaLayout,
    pub tcache: TcacheLayout,
    /// Extra bytes in the tcache structure's chunk: 0, or 16 when it was cut
    /// from a free block that left less than a minimum chunk behind.
    pub tcache_slack: u64,
    /// The second fence post of an outgrown heap has size 16 instead of the 0
    /// that glibc writes in thread heaps.
    pub sized_second_fence: bool,
    pub safe_linking: bool,
    /// `sizeof(heap_info)`: 0x20 before glibc 2.35, 0x30 since.
    pub heap_info: u64,
    pub main_items: Vec<Item>,
    /// Size of the main heap mapping, a multiple of 4096.
    pub heap_len: u64,
    pub threads: Vec<ThreadSpec>,
    /// Sizes of mmapped blocks; adjacent ones are placed back to back.
    pub mmapped: Vec<u64>,
    /// Version string put in the libc image.
    pub version: Option<&'static str>,
    /// Leave the arena untouched, as in a process that uses another allocator.
    pub idle: bool,
}

impl Spec {
    pub(super) fn small_main_heap() -> Spec {
        Spec {
            arena: ARENA_V227,
            tcache: TCACHE_V230,
            tcache_slack: 0,
            sized_second_fence: false,
            safe_linking: true,
            heap_info: 0x30,
            main_items: vec![
                Item::Live(0x40),
                Item::Live(0x110),
                Item::Free(0x200),
                Item::Live(0x30),
                Item::Fast(0x30),
                Item::Fast(0x30),
                Item::Tcache(0x50),
                Item::Tcache(0x50),
                Item::Live(0x1000),
                Item::Free(0x2000),
                Item::Live(0x20),
                Item::Fast(0x40),
            ],
            heap_len: 0x21000,
            threads: Vec::new(),
            mmapped: Vec::new(),
            version: Some("2.35"),
            idle: false,
        }
    }

    pub(super) fn with_threads(mut self) -> Spec {
        self.threads = vec![
            ThreadSpec {
                items: vec![
                    Item::Live(0x80),
                    Item::Free(0x100),
                    Item::Live(0x90),
                    Item::Tcache(0x70),
                    Item::Fast(0x20),
                ],
                committed: 0x10000,
                older_items: vec![
                    Item::Live(0x200),
                    Item::Free(0x400),
                    Item::Live(0x60),
                    Item::Free(0x1000),
                ],
            },
            ThreadSpec {
                items: vec![
                    Item::Live(0x300),
                    Item::Live(0x300),
                    Item::Free(0x500),
                    Item::Live(0x40),
                ],
                committed: 0x8000,
                older_items: Vec::new(),
            },
        ];
        self
    }

    /// The glibc 2.26 layout: no `have_fastchunks`, plain pointers.
    pub(super) fn v226(mut self) -> Spec {
        self.arena = ARENA_V226;
        self.tcache = TCACHE_V226;
        self.safe_linking = false;
        self.heap_info = 0x20;
        self.version = Some("2.26");
        self
    }

    /// glibc 2.27 to 2.29: the arena of today, one-byte tcache counts, plain pointers.
    pub(super) fn v228(mut self) -> Spec {
        self.tcache = TCACHE_V226;
        self.safe_linking = false;
        self.heap_info = 0x20;
        self.version = Some("2.28");
        self
    }

    /// The glibc 2.42 layout: 76 tcache bins that count free slots.
    pub(super) fn v242(mut self) -> Spec {
        self.tcache = TCACHE_V242;
        self.version = Some("2.42");
        self
    }
}

/// What the builder put in the address space.
#[derive(Debug, Default, Clone)]
pub(super) struct Expect {
    pub live_bytes: u64,
    pub live_blocks: u64,
    pub cached_bytes: u64,
    pub cached_blocks: u64,
    pub free_bytes: u64,
    pub free_blocks: u64,
    pub top_bytes: u64,
    pub tcache_structs: u64,
    pub mmapped_bytes: u64,
}

/// A synthetic process.
pub(super) struct SyntheticProcess {
    pub mem: FakeMemory,
    pub maps: Vec<Mapping>,
    pub exe: ExeInfo,
    pub limits: Limits,
    pub main_arena: u64,
    pub expect: Expect,
    /// Address and size of every tcache structure chunk.
    pub tcache_chunks: Vec<u64>,
    /// Address of the first chunk of each heap region, main first.
    pub region_starts: Vec<u64>,
    pub thread_arenas: Vec<u64>,
}

struct Heap {
    /// Address of the first chunk.
    start: u64,
    /// End of committed memory.
    end: u64,
}

fn put(mem: &mut FakeMemory, addr: u64, v: u64) {
    let ok = mem.write_u64(addr, v);
    debug_assert!(ok, "write outside of the synthetic memory at {addr:#x}");
}

impl SyntheticProcess {
    /// Splits every mapping that is private read-write memory without a file
    /// into one mapping per page, as repeated madvise calls on parts of a
    /// heap would, so that most chunks straddle a boundary.
    pub(super) fn split_heaps_into_pages(&mut self) {
        let mut out = Vec::new();
        for m in self.maps.drain(..) {
            let splittable = m.perms.read
                && m.perms.write
                && !m.perms.shared
                && matches!(m.path, MapPath::Heap | MapPath::Anonymous)
                && m.end - m.start <= 0x40_0000;
            if !splittable {
                out.push(m);
                continue;
            }
            let mut a = m.start;
            while a < m.end {
                let mut piece = m.clone();
                piece.start = a;
                piece.end = (a + 0x1000).min(m.end);
                out.push(piece);
                a += 0x1000;
            }
        }
        self.maps = out;
    }

    pub(super) fn target(&self) -> Target<'_> {
        Target {
            pid: 4242,
            maps: &self.maps,
            mem: &self.mem,
            exe: &self.exe,
            limits: &self.limits,
        }
    }

    /// A page map where every page of every mapping is resident.
    pub(super) fn all_resident(&self) -> FakePageMap {
        let mut pm = FakePageMap::new();
        for m in &self.maps {
            if m.perms.read {
                pm.set_present(m.start, m.end);
            }
        }
        pm
    }

    pub(super) fn build(spec: &Spec) -> SyntheticProcess {
        let mut mem = FakeMemory::new();
        let mut maps: Vec<Mapping> = Vec::new();
        let mut expect = Expect::default();
        let main_arena = LIBC_DATA + MAIN_ARENA_OFF;

        // libc image: text and data.
        let mut text = Mapping::new(
            LIBC_BASE,
            LIBC_BASE + LIBC_TEXT,
            Perms::parse("r-xp"),
            MapPath::File("/lib/x86_64-linux-gnu/libc.so.6".into()),
        );
        text.inode = 77;
        let mut data = Mapping::new(
            LIBC_DATA,
            LIBC_DATA + LIBC_DATA_LEN,
            Perms::parse("rw-p"),
            MapPath::File("/lib/x86_64-linux-gnu/libc.so.6".into()),
        );
        data.inode = 77;
        data.offset = 0x1f_0000;
        maps.push(text);
        maps.push(data);
        mem.map_zeroed(LIBC_DATA, LIBC_DATA_LEN as usize);

        let mut tcache_chunks = Vec::new();
        let mut region_starts = Vec::new();
        let mut thread_arenas = Vec::new();

        // Main heap.
        let mut main_state = ArenaState::new(spec, main_arena);
        let mut top_main = main_arena + spec.arena.bins - 16;
        if !spec.idle {
            mem.map_zeroed(HEAP_START, spec.heap_len as usize);
            maps.push(Mapping::new(
                HEAP_START,
                HEAP_START + spec.heap_len,
                Perms::parse("rw-p"),
                MapPath::Heap,
            ));
            let heap = Heap {
                start: HEAP_START,
                end: HEAP_START + spec.heap_len,
            };
            region_starts.push(heap.start);
            top_main = fill_heap(
                &mut mem,
                spec,
                &heap,
                &spec.main_items,
                &mut main_state,
                true,
                &mut expect,
                &mut tcache_chunks,
            );
        }

        // Thread arenas.
        let mut states: Vec<(u64, ArenaState, u64)> = Vec::new();
        for (i, th) in spec.threads.iter().enumerate() {
            let base = THREAD_HEAP + (i as u64) * 4 * HEAP_MAX_SIZE;
            let arena = base + spec.heap_info;
            let mut st = ArenaState::new(spec, arena);
            let mut older_base = None;
            if !th.older_items.is_empty() {
                // An older heap sits 64 MiB below the current one.
                let ob = base - HEAP_MAX_SIZE;
                older_base = Some(ob);
                let old_len = 0x8000u64;
                mem.map_zeroed(ob, old_len as usize);
                maps.push(Mapping::new(
                    ob,
                    ob + old_len,
                    Perms::parse("rw-p"),
                    MapPath::Anonymous,
                ));
                put(&mut mem, ob, arena);
                put(&mut mem, ob + 8, 0);
                put(&mut mem, ob + 16, old_len);
                put(&mut mem, ob + 24, old_len);
                let start = align_up(ob + spec.heap_info, 16);
                let heap = Heap {
                    start,
                    end: ob + old_len,
                };
                region_starts.push(start);
                fill_old_heap(&mut mem, spec, &heap, &th.older_items, &mut st, &mut expect);
            }
            mem.map_zeroed(base, th.committed as usize);
            maps.push(Mapping::new(
                base,
                base + th.committed,
                Perms::parse("rw-p"),
                MapPath::Anonymous,
            ));
            maps.push(Mapping::new(
                base + th.committed,
                base + HEAP_MAX_SIZE,
                Perms::parse("---p"),
                MapPath::Anonymous,
            ));
            put(&mut mem, base, arena);
            put(&mut mem, base + 8, older_base.unwrap_or(0));
            put(&mut mem, base + 16, th.committed);
            put(&mut mem, base + 24, th.committed);
            let start = align_up(arena + spec.arena.size, 16);
            let heap = Heap {
                start,
                end: base + th.committed,
            };
            region_starts.push(start);
            let top = fill_heap(
                &mut mem,
                spec,
                &heap,
                &th.items,
                &mut st,
                false,
                &mut expect,
                &mut tcache_chunks,
            );
            thread_arenas.push(arena);
            states.push((arena, st, top));
        }

        // Arena structures: main first, threads linked through `next`.
        let next_of_main = thread_arenas.first().copied().unwrap_or(main_arena);
        write_arena(
            &mut mem,
            spec,
            main_arena,
            &main_state,
            top_main,
            next_of_main,
            spec.heap_len,
        );
        for (i, (arena, st, top)) in states.iter().enumerate() {
            let next = thread_arenas.get(i + 1).copied().unwrap_or(main_arena);
            let committed = spec.threads.get(i).map_or(0, |t| t.committed);
            write_arena(&mut mem, spec, *arena, st, *top, next, committed);
        }

        // Mmapped blocks, back to back, preceded by an unrelated neighbour mapping.
        if !spec.mmapped.is_empty() {
            let total: u64 = spec.mmapped.iter().sum();
            mem.map_zeroed(MMAP_AREA, total as usize);
            maps.push(Mapping::new(
                MMAP_AREA,
                MMAP_AREA + total,
                Perms::parse("rw-p"),
                MapPath::Anonymous,
            ));
            let mut pos = MMAP_AREA;
            for size in &spec.mmapped {
                put(&mut mem, pos, 0);
                put(&mut mem, pos + 8, size | IS_MMAPPED);
                expect.live_bytes += size;
                expect.live_blocks += 1;
                expect.mmapped_bytes += size;
                pos += size;
            }
        }

        maps.sort_by_key(|m| m.start);
        let mut exe = ExeInfo::unknown();
        exe.link = LinkKind::Dynamic;
        exe.libcs.push(LibcInfo {
            kind: LibcKind::Glibc,
            version: spec.version.map(str::to_string),
            image: ImageInfo {
                path: "/lib/x86_64-linux-gnu/libc.so.6".into(),
                build_id: None,
                bias: LIBC_BASE,
                map_start: LIBC_BASE,
                map_end: LIBC_DATA + LIBC_DATA_LEN,
                symbols: Vec::new(),
            },
            static_in_exe: false,
        });
        SyntheticProcess {
            mem,
            maps,
            exe,
            limits: Limits::default(),
            main_arena,
            expect,
            tcache_chunks,
            region_starts,
            thread_arenas,
        }
    }
}

/// Fast bin heads and tcache chains collected while a heap is laid out.
struct ArenaState {
    fastbins: [u64; NFASTBINS],
    /// Chunk address of the first free chunk, for the unsorted bin.
    first_free: u64,
    tcache_struct: Option<u64>,
    /// `(bin, user pointer)` of tcache entries, newest last.
    tcache_entries: Vec<(usize, u64)>,
    layout: ArenaLayout,
    safe: bool,
}

impl ArenaState {
    fn new(spec: &Spec, _arena: u64) -> ArenaState {
        ArenaState {
            fastbins: [0; NFASTBINS],
            first_free: 0,
            tcache_struct: None,
            tcache_entries: Vec::new(),
            layout: spec.arena,
            safe: spec.safe_linking,
        }
    }

    fn link(&self, pos: u64, next: u64) -> u64 {
        if self.safe {
            (pos >> 12) ^ next
        } else {
            next
        }
    }
}

fn write_chunk_header(mem: &mut FakeMemory, addr: u64, size: u64, prev_inuse: bool) {
    put(
        mem,
        addr + 8,
        size | if prev_inuse { PREV_INUSE } else { 0 },
    );
}

/// Lays out items after the thread's tcache structure. Returns the top chunk.
#[allow(clippy::too_many_arguments)]
fn fill_heap(
    mem: &mut FakeMemory,
    spec: &Spec,
    heap: &Heap,
    items: &[Item],
    st: &mut ArenaState,
    main: bool,
    expect: &mut Expect,
    tcache_chunks: &mut Vec<u64>,
) -> u64 {
    let _ = main;
    let mut a = heap.start;
    // First chunk: the tcache structure of the thread that created the heap.
    let struct_chunk = spec.tcache.chunk + spec.tcache_slack;
    write_chunk_header(mem, a, struct_chunk, true);
    st.tcache_struct = Some(a + 16);
    tcache_chunks.push(a);
    expect.tcache_structs += 1;
    a += struct_chunk;
    let mut prev_inuse = true;
    for item in items {
        match *item {
            Item::Live(size) => {
                write_chunk_header(mem, a, size, prev_inuse);
                expect.live_bytes += size;
                expect.live_blocks += 1;
                prev_inuse = true;
                a += size;
            }
            Item::Free(size) => {
                write_chunk_header(mem, a, size, prev_inuse);
                if st.first_free == 0 {
                    st.first_free = a;
                }
                // The next chunk's prev_size holds the size of this free chunk.
                put(mem, a + size, size);
                expect.free_bytes += size;
                expect.free_blocks += 1;
                prev_inuse = false;
                a += size;
            }
            Item::Fast(size) => {
                write_chunk_header(mem, a, size, prev_inuse);
                let bin = usize::try_from((size - 32) / 16).unwrap_or(0);
                let head = st.fastbins.get(bin).copied().unwrap_or(0);
                put(mem, a + 16, st.link(a + 16, head));
                if let Some(h) = st.fastbins.get_mut(bin) {
                    *h = a;
                }
                expect.cached_bytes += size;
                expect.cached_blocks += 1;
                prev_inuse = true;
                a += size;
            }
            Item::Tcache(size) => {
                write_chunk_header(mem, a, size, prev_inuse);
                let bin = usize::try_from((size - 32) / 16).unwrap_or(0);
                let user = a + 16;
                let head = st
                    .tcache_entries
                    .iter()
                    .rev()
                    .find(|(b, _)| *b == bin)
                    .map_or(0, |(_, u)| *u);
                put(mem, user, st.link(user, head));
                st.tcache_entries.push((bin, user));
                expect.cached_bytes += size;
                expect.cached_blocks += 1;
                prev_inuse = true;
                a += size;
            }
        }
    }
    // The top chunk takes the rest of the heap.
    write_chunk_header(mem, a, heap.end - a, prev_inuse || true);
    expect.top_bytes += heap.end - a;
    write_tcache_struct(mem, spec, st);
    a
}

/// An older heap of a thread arena: items, then a free chunk, then two fence posts.
fn fill_old_heap(
    mem: &mut FakeMemory,
    spec: &Spec,
    heap: &Heap,
    items: &[Item],
    st: &mut ArenaState,
    expect: &mut Expect,
) {
    let mut a = heap.start;
    let mut prev_inuse = true;
    for item in items {
        let (size, free) = match *item {
            Item::Live(s) => (s, false),
            Item::Free(s) => (s, true),
            Item::Fast(s) | Item::Tcache(s) => (s, false),
        };
        write_chunk_header(mem, a, size, prev_inuse);
        if free {
            put(mem, a + size, size);
            expect.free_bytes += size;
            expect.free_blocks += 1;
        } else {
            expect.live_bytes += size;
            expect.live_blocks += 1;
        }
        prev_inuse = !free;
        a += size;
    }
    // Everything up to the last 32 bytes is one free chunk, then two fence posts.
    let free_len = (heap.end - a - 32) & !15;
    if free_len >= 32 {
        write_chunk_header(mem, a, free_len, prev_inuse);
        put(mem, a + free_len, free_len);
        expect.free_bytes += free_len;
        expect.free_blocks += 1;
        a += free_len;
    }
    write_chunk_header(mem, a, 16, false);
    let second = if spec.sized_second_fence { 16 } else { 0 };
    write_chunk_header(mem, a + 16, second, true);
    let _ = st;
}

fn write_tcache_struct(mem: &mut FakeMemory, spec: &Spec, st: &ArenaState) {
    let Some(user) = st.tcache_struct else {
        return;
    };
    let l = &spec.tcache;
    // Newest entry is the head of its bin.
    for bin in 0..l.bins {
        let entries: Vec<u64> = st
            .tcache_entries
            .iter()
            .filter(|(b, _)| *b == bin)
            .map(|(_, u)| *u)
            .collect();
        let head = entries.last().copied().unwrap_or(0);
        put(mem, user + l.entries + bin as u64 * 8, head);
        let n = entries.len() as u16;
        let value = match l.meaning {
            super::layout::SlotMeaning::Count | super::layout::SlotMeaning::Count8 => n,
            super::layout::SlotMeaning::SlotsLeft => TCACHE_COUNT.saturating_sub(n),
        };
        match l.meaning {
            super::layout::SlotMeaning::Count8 => {
                let _ = mem.write(user + bin as u64, &[value as u8]);
            }
            _ => {
                let _ = mem.write(user + bin as u64 * 2, &value.to_le_bytes());
            }
        }
    }
}

fn write_arena(
    mem: &mut FakeMemory,
    spec: &Spec,
    addr: u64,
    st: &ArenaState,
    top: u64,
    next: u64,
    system_mem: u64,
) {
    let l = &spec.arena;
    let bins_base = addr + l.bins;
    for k in 0..127u64 {
        let own = bins_base + k * 16 - 16;
        put(mem, bins_base + k * 16, own);
        put(mem, bins_base + k * 16 + 8, own);
    }
    if st.first_free != 0 {
        put(mem, bins_base, st.first_free);
        put(mem, bins_base + 8, st.first_free);
    }
    for (i, h) in st.fastbins.iter().enumerate() {
        put(mem, addr + l.fast + i as u64 * 8, *h);
    }
    put(mem, addr + l.top, top);
    put(mem, addr + l.next, next);
    put(mem, addr + l.system_mem, system_mem);
    let _ = st.layout;
}
