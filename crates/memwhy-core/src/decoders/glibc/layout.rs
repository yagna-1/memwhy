//! Structure layouts of glibc malloc across versions 2.26 to 2.42 on 64-bit
//! Linux, and the small helpers for chunk headers.
//!
//! Nothing here trusts the version string. Each layout is a candidate that
//! the discovery code accepts only when the bytes in the target fit it.

/// Size of one heap reservation for non-main arenas (`HEAP_MAX_SIZE`).
pub(super) const HEAP_MAX_SIZE: u64 = 64 << 20;
/// Number of fast bins in `malloc_state`.
pub(super) const NFASTBINS: usize = 10;
/// Pointers in the `bins` array of `malloc_state` (127 bins, fd and bk each).
pub(super) const BIN_POINTERS: usize = 254;
/// Smallest chunk glibc ever hands out.
pub(super) const MIN_CHUNK: u64 = 32;
/// Chunk alignment.
pub(super) const CHUNK_ALIGN: u64 = 16;
/// `PREV_INUSE`: the chunk before this one is in use.
pub(super) const PREV_INUSE: u64 = 1;
/// `IS_MMAPPED`: the chunk is a whole mapping of its own.
pub(super) const IS_MMAPPED: u64 = 2;
/// Mask of the three flag bits in a size field.
pub(super) const SIZE_BITS: u64 = 7;
/// Size of a fence post chunk at the end of an old heap.
pub(super) const FENCEPOST: u64 = 16;
/// Page size assumed for mmapped chunks. Their size is a multiple of it on
/// every supported kernel page size.
pub(super) const MMAP_UNIT: u64 = 4096;

/// Where the fields of `malloc_state` sit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ArenaLayout {
    /// Offset of `fastbinsY`.
    pub fast: u64,
    /// Offset of `top`.
    pub top: u64,
    /// Offset of `bins`.
    pub bins: u64,
    /// Offset of `next`.
    pub next: u64,
    /// Offset of `system_mem`.
    pub system_mem: u64,
    /// Total size of the structure.
    pub size: u64,
}

impl ArenaLayout {
    const fn with_bins_at(bins: u64) -> ArenaLayout {
        let next = bins + (BIN_POINTERS as u64) * 8 + 16;
        ArenaLayout {
            fast: bins - 96,
            top: bins - 16,
            bins,
            next,
            // next, next_free, attached_threads, system_mem, max_system_mem
            system_mem: next + 24,
            size: next + 40,
        }
    }
}

/// glibc 2.27 and later: `have_fastchunks` sits between `flags` and the
/// fast bins, so `bins` starts at offset 112.
pub(super) const ARENA_V227: ArenaLayout = ArenaLayout::with_bins_at(112);
/// glibc 2.26: no `have_fastchunks`, `bins` starts at offset 104.
pub(super) const ARENA_V226: ArenaLayout = ArenaLayout::with_bins_at(104);
/// Candidates in the order they are tried.
pub(super) const ARENA_LAYOUTS: [ArenaLayout; 2] = [ARENA_V227, ARENA_V226];

/// How the per-bin number in a tcache structure is to be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SlotMeaning {
    /// Number of entries stored, in 16 bits (glibc 2.30 to 2.41).
    Count,
    /// Number of entries stored, in 8 bits (glibc 2.26 to 2.29).
    Count8,
    /// Number of free slots left (glibc 2.42 and later).
    SlotsLeft,
}

/// Where the fields of `tcache_perthread_struct` sit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TcacheLayout {
    /// Number of bins.
    pub bins: usize,
    /// Offset of the `entries` array (after the per-bin numbers).
    pub entries: u64,
    /// Size of the structure in bytes.
    pub bytes: usize,
    /// Size of the malloc chunk that holds it.
    pub chunk: u64,
    /// What the per-bin numbers mean and how wide they are.
    pub meaning: SlotMeaning,
}

/// 64 bins and one-byte counts: glibc 2.26 to 2.29.
pub(super) const TCACHE_V226: TcacheLayout = TcacheLayout {
    bins: 64,
    entries: 64,
    bytes: 576,
    chunk: 0x250,
    meaning: SlotMeaning::Count8,
};
/// 64 bins and counts: glibc 2.30 to 2.41.
pub(super) const TCACHE_V230: TcacheLayout = TcacheLayout {
    bins: 64,
    entries: 128,
    bytes: 640,
    chunk: 0x290,
    meaning: SlotMeaning::Count,
};
/// 76 bins (64 small, 12 large) and slots left: glibc 2.42.
pub(super) const TCACHE_V242: TcacheLayout = TcacheLayout {
    bins: 76,
    entries: 152,
    bytes: 760,
    chunk: 0x300,
    meaning: SlotMeaning::SlotsLeft,
};
/// Candidates in the order they are tried.
pub(super) const TCACHE_LAYOUTS: [TcacheLayout; 3] = [TCACHE_V226, TCACHE_V230, TCACHE_V242];

/// Rounds up to a multiple of a power of two.
pub(super) fn align_up(x: u64, align: u64) -> u64 {
    x.saturating_add(align.saturating_sub(1)) & !align.saturating_sub(1)
}

/// Rounds down to a multiple of a power of two.
pub(super) fn align_down(x: u64, align: u64) -> u64 {
    x & !align.saturating_sub(1)
}

/// Size of a chunk from its size field.
pub(super) fn chunk_size(size_field: u64) -> u64 {
    size_field & !SIZE_BITS
}

/// Number of entries in the statistics table: 64 exact classes up to 1040
/// bytes, then one class per power of two.
pub(super) const SIZE_CLASSES: usize = 118;

/// Index of a size class for the statistics table.
pub(super) fn size_class_index(size: u64) -> usize {
    if size <= 1040 {
        usize::try_from(size.saturating_sub(MIN_CHUNK) / CHUNK_ALIGN).unwrap_or(0)
    } else {
        let bits = 64u32.saturating_sub(size.saturating_sub(1).leading_zeros());
        usize::try_from(bits)
            .unwrap_or(64)
            .saturating_add(53)
            .min(SIZE_CLASSES.saturating_sub(1))
    }
}

/// Upper size bound of the class at `index`.
pub(super) fn size_class_bound(index: usize) -> u64 {
    if index < 64 {
        MIN_CHUNK.saturating_add((index as u64).saturating_mul(CHUNK_ALIGN))
    } else {
        let bits = u32::try_from(index.saturating_sub(53)).unwrap_or(64);
        1u64.checked_shl(bits).unwrap_or(u64::MAX)
    }
}

/// Reads a little-endian `u64` from a buffer, 0 when out of range.
pub(super) fn word(buf: &[u8], off: u64) -> u64 {
    let Ok(o) = usize::try_from(off) else {
        return 0;
    };
    match buf.get(o..o.saturating_add(8)) {
        Some(b) => {
            let mut a = [0u8; 8];
            a.copy_from_slice(b);
            u64::from_le_bytes(a)
        }
        None => 0,
    }
}

/// Reads a little-endian `u16` from a buffer, 0 when out of range.
pub(super) fn half(buf: &[u8], off: u64) -> u16 {
    let Ok(o) = usize::try_from(off) else {
        return 0;
    };
    match buf.get(o..o.saturating_add(2)) {
        Some(b) => {
            let mut a = [0u8; 2];
            a.copy_from_slice(b);
            u16::from_le_bytes(a)
        }
        None => 0,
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

    #[test]
    fn layouts_match_the_headers() {
        assert_eq!(ARENA_V227.bins, 112);
        assert_eq!(ARENA_V227.fast, 16);
        assert_eq!(ARENA_V227.top, 96);
        assert_eq!(ARENA_V227.next, 2160);
        assert_eq!(ARENA_V227.size, 2200);
        assert_eq!(ARENA_V226.fast, 8);
        assert_eq!(ARENA_V226.next, 2152);
        assert_eq!(ARENA_V226.size, 2192);
    }

    #[test]
    fn tcache_chunk_sizes_follow_request2size() {
        for l in TCACHE_LAYOUTS {
            let want = (l.bytes as u64 + 8 + 15) & !15;
            assert_eq!(l.chunk, want, "{l:?}");
            let width = if l.meaning == SlotMeaning::Count8 {
                1
            } else {
                2
            };
            assert_eq!(l.entries as usize, (l.bins * width).next_multiple_of(8));
        }
    }

    #[test]
    fn size_classes_are_monotonic_and_bounded() {
        let mut last = 0usize;
        for size in (32u64..5_000_000).step_by(16) {
            let i = size_class_index(size);
            assert!(i >= last, "size {size}");
            assert!(i < SIZE_CLASSES);
            assert!(size_class_bound(i) >= size, "size {size}");
            last = i;
        }
        assert_eq!(size_class_index(32), 0);
        assert_eq!(size_class_index(1040), 63);
        assert_eq!(size_class_index(u64::MAX), SIZE_CLASSES - 1);
    }

    #[test]
    fn alignment_helpers() {
        assert_eq!(align_up(1, 16), 16);
        assert_eq!(align_up(16, 16), 16);
        assert_eq!(align_down(31, 16), 16);
        assert_eq!(align_up(u64::MAX, 16), 0xffff_ffff_ffff_fff0);
    }
}
