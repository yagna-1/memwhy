//! Reading the memory of another process.
//!
//! [`Memory`] is the only way decoders touch a target. The real
//! implementation is [`ProcMem`] (`/proc/PID/mem`, read only); tests use
//! [`FakeMemory`].

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::os::unix::fs::FileExt;

use super::pagemap::{PageMap, ProcPagemap, PRESENT_BIT, SWAPPED_BIT};

/// Why a read failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReadError {
    /// The address is not mapped, or not readable.
    #[error("address {addr:#x} is not mapped or not readable")]
    Unmapped {
        /// First address that could not be read.
        addr: u64,
    },
    /// The page is on swap. Reading it would bring it back into memory and
    /// disturb the target, so it is left alone.
    #[error("page at {addr:#x} is swapped out and was not read")]
    SwappedOut {
        /// First address inside the swapped page.
        addr: u64,
    },
    /// The page is not in memory. Reading it would make the kernel create it
    /// in the target, so it is left alone.
    #[error("page at {addr:#x} is not resident and was not read")]
    NotResident {
        /// First address inside the absent page.
        addr: u64,
    },
    /// The process exited.
    #[error("the process exited")]
    ProcessGone,
    /// The kernel refused access.
    #[error("permission denied reading process memory")]
    Permission,
    /// The total read budget for this inspection is used up.
    #[error("read budget exhausted")]
    BudgetExceeded,
    /// Any other I/O failure.
    #[error("i/o error: {0}")]
    Io(String),
}

impl ReadError {
    /// The first address that could not be read, when the error knows it.
    pub fn failing_addr(&self) -> Option<u64> {
        match self {
            ReadError::Unmapped { addr }
            | ReadError::SwappedOut { addr }
            | ReadError::NotResident { addr } => Some(*addr),
            _ => None,
        }
    }

    /// Converts an I/O error from a `/proc` read.
    pub fn from_io(addr: u64, err: &std::io::Error) -> ReadError {
        match err.kind() {
            std::io::ErrorKind::PermissionDenied => ReadError::Permission,
            _ => match err.raw_os_error() {
                // ESRCH
                Some(3) => ReadError::ProcessGone,
                // EIO and EFAULT: nothing mapped there
                Some(5) | Some(14) => ReadError::Unmapped { addr },
                _ => ReadError::Io(err.to_string()),
            },
        }
    }
}

/// Where bytes come from. Live process, or a fake in tests.
pub trait Memory {
    /// Reads exactly `buf.len()` bytes at `addr`, or fails. Never partial:
    /// on failure the contents of `buf` are unspecified.
    fn read_exact_at(&self, addr: u64, buf: &mut [u8]) -> Result<(), ReadError>;
}

impl<T: Memory + ?Sized> Memory for &T {
    fn read_exact_at(&self, addr: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        (**self).read_exact_at(addr, buf)
    }
}

/// Convenience readers for little-endian integers and best-effort reads.
pub trait MemoryExt: Memory {
    /// Reads a little-endian `u64`.
    fn read_u64(&self, addr: u64) -> Result<u64, ReadError> {
        let mut b = [0u8; 8];
        self.read_exact_at(addr, &mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    /// Reads a little-endian `u32`.
    fn read_u32(&self, addr: u64) -> Result<u32, ReadError> {
        let mut b = [0u8; 4];
        self.read_exact_at(addr, &mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    /// Reads a little-endian `u16`.
    fn read_u16(&self, addr: u64) -> Result<u16, ReadError> {
        let mut b = [0u8; 2];
        self.read_exact_at(addr, &mut b)?;
        Ok(u16::from_le_bytes(b))
    }

    /// Reads as much of `buf` as is readable from the start and returns how
    /// many leading bytes are valid. It stops at the first unmapped or
    /// swapped-out page, so a long window never fails because of one bad page.
    fn read_prefix(&self, addr: u64, buf: &mut [u8]) -> usize {
        match self.read_exact_at(addr, buf) {
            Ok(()) => buf.len(),
            Err(e) => {
                let Some(bad) = e.failing_addr() else {
                    return 0;
                };
                let good = bad.saturating_sub(addr);
                let Ok(good) = usize::try_from(good) else {
                    return 0;
                };
                if good == 0 || good >= buf.len() {
                    return 0;
                }
                match buf.get_mut(..good) {
                    Some(head) => match self.read_exact_at(addr, head) {
                        Ok(()) => good,
                        Err(_) => 0,
                    },
                    None => 0,
                }
            }
        }
    }
}

impl<T: Memory + ?Sized> MemoryExt for T {}

/// Number of pagemap entries cached per block by the swap guard.
const GUARD_BLOCK_PAGES: u64 = 4096;

/// Live memory of a process through `/proc/PID/mem`, opened read-only.
///
/// Before every read the page table is consulted so that swapped-out and
/// never-touched pages are skipped instead of being faulted in. Reading an
/// untouched page would map a zero page into the target and change what its
/// page table says.
#[derive(Debug)]
pub struct ProcMem {
    file: File,
    guard: Option<SwapGuard>,
}

#[derive(Debug)]
struct SwapGuard {
    pagemap: ProcPagemap,
    // Block index -> which pages of the block were swapped or absent when the
    // block was first looked at. One block is 4096 pages, so a 1 GiB heap needs
    // 64 small entries.
    blocks: RefCell<HashMap<u64, PageBlock>>,
}

#[derive(Debug)]
struct PageBlock {
    swapped: Vec<u64>,
    absent: Vec<u64>,
}

fn bit_set(bits: &[u64], idx: usize) -> bool {
    bits.get(idx / 64)
        .is_some_and(|w| w & (1u64 << (idx % 64)) != 0)
}

impl ProcMem {
    /// Opens `/proc/PID/mem` for reading. Returns the I/O error unchanged so
    /// callers can tell a missing process from a refused one.
    pub fn open(pid: u32) -> std::io::Result<ProcMem> {
        let file = File::open(format!("/proc/{pid}/mem"))?;
        let guard = ProcPagemap::open(pid).ok().map(|pagemap| SwapGuard {
            pagemap,
            blocks: RefCell::new(HashMap::new()),
        });
        Ok(ProcMem { file, guard })
    }

    fn load_block(guard: &SwapGuard, block: u64) -> Option<PageBlock> {
        let pages = usize::try_from(GUARD_BLOCK_PAGES).ok()?;
        let mut raw = vec![0u64; pages];
        // A failed pagemap read (hole, vvar) marks nothing, so the read itself
        // reports what is wrong.
        if guard
            .pagemap
            .read_entries(block.saturating_mul(GUARD_BLOCK_PAGES), &mut raw)
            .is_err()
        {
            return Some(PageBlock {
                swapped: vec![0u64; pages / 64],
                absent: vec![0u64; pages / 64],
            });
        }
        let mut swapped = vec![0u64; pages / 64];
        let mut absent = vec![0u64; pages / 64];
        for (i, e) in raw.iter().enumerate() {
            let target = if e & SWAPPED_BIT != 0 {
                &mut swapped
            } else if e & PRESENT_BIT == 0 {
                &mut absent
            } else {
                continue;
            };
            if let Some(w) = target.get_mut(i / 64) {
                *w |= 1u64 << (i % 64);
            }
        }
        Some(PageBlock { swapped, absent })
    }

    /// The first page in `[addr, addr + len)` that must not be read, with the
    /// reason. Swapped pages stay swapped for the whole run. A page that was
    /// absent when the block was cached may have been touched since, so its
    /// entry is read again before it is refused.
    fn first_unreadable_page(&self, addr: u64, len: usize) -> Option<ReadError> {
        let guard = self.guard.as_ref()?;
        let page_size = guard.pagemap.page_size();
        let end = addr.checked_add(u64::try_from(len).ok()?)?;
        let first_page = addr / page_size;
        let last_page = end.saturating_sub(1) / page_size;
        let mut blocks = guard.blocks.borrow_mut();
        let mut page = first_page;
        while page <= last_page {
            let block = page / GUARD_BLOCK_PAGES;
            if !blocks.contains_key(&block) {
                if blocks.len() >= 65_536 {
                    blocks.clear();
                }
                blocks.insert(block, Self::load_block(guard, block)?);
            }
            let cached = blocks.get(&block)?;
            let block_last = block
                .saturating_mul(GUARD_BLOCK_PAGES)
                .saturating_add(GUARD_BLOCK_PAGES)
                .saturating_sub(1)
                .min(last_page);
            let mut p = page;
            while p <= block_last {
                let idx = usize::try_from(p % GUARD_BLOCK_PAGES).ok()?;
                let at = p.saturating_mul(page_size).max(addr);
                if bit_set(&cached.swapped, idx) {
                    return Some(ReadError::SwappedOut { addr: at });
                }
                if bit_set(&cached.absent, idx) {
                    let mut now = [0u64; 1];
                    let still_absent = guard.pagemap.read_entries(p, &mut now).is_ok()
                        && now
                            .first()
                            .is_some_and(|e| e & (PRESENT_BIT | SWAPPED_BIT) == 0);
                    if still_absent {
                        return Some(ReadError::NotResident { addr: at });
                    }
                }
                p = p.saturating_add(1);
            }
            page = block_last.saturating_add(1);
        }
        None
    }
}

impl Memory for ProcMem {
    fn read_exact_at(&self, addr: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        if buf.is_empty() {
            return Ok(());
        }
        let len = u64::try_from(buf.len()).map_err(|_| ReadError::Unmapped { addr })?;
        let end = addr.checked_add(len).ok_or(ReadError::Unmapped { addr })?;
        // pread offsets are signed; user space never reaches that high.
        if end > i64::MAX as u64 {
            return Err(ReadError::Unmapped { addr });
        }
        if let Some(refusal) = self.first_unreadable_page(addr, buf.len()) {
            return Err(refusal);
        }
        let mut done = 0usize;
        while done < buf.len() {
            let at = addr.saturating_add(u64::try_from(done).unwrap_or(u64::MAX));
            let Some(rest) = buf.get_mut(done..) else {
                return Err(ReadError::Unmapped { addr: at });
            };
            match self.file.read_at(rest, at) {
                Ok(0) => return Err(ReadError::Unmapped { addr: at }),
                Ok(n) => done = done.saturating_add(n),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(ReadError::from_io(at, &e)),
            }
        }
        Ok(())
    }
}

/// A fake address space for tests: a set of byte regions.
#[derive(Debug, Default, Clone)]
pub struct FakeMemory {
    regions: BTreeMap<u64, Vec<u8>>,
    reads: Cell<u64>,
}

impl FakeMemory {
    /// An empty address space.
    pub fn new() -> FakeMemory {
        FakeMemory::default()
    }

    /// Maps `len` zero bytes at `addr`, replacing any region that starts there.
    pub fn map_zeroed(&mut self, addr: u64, len: usize) -> &mut FakeMemory {
        self.regions.insert(addr, vec![0u8; len]);
        self
    }

    /// Maps the given bytes at `addr`.
    pub fn map(&mut self, addr: u64, bytes: Vec<u8>) -> &mut FakeMemory {
        self.regions.insert(addr, bytes);
        self
    }

    /// Writes bytes into an already mapped region. Returns false when the
    /// range is not fully inside one region.
    pub fn write(&mut self, addr: u64, bytes: &[u8]) -> bool {
        match self.region_for(addr, bytes.len()) {
            Some((base, off)) => match self
                .regions
                .get_mut(&base)
                .and_then(|r| r.get_mut(off..off.saturating_add(bytes.len())))
            {
                Some(dst) => {
                    dst.copy_from_slice(bytes);
                    true
                }
                None => false,
            },
            None => false,
        }
    }

    /// Writes a little-endian `u64`.
    pub fn write_u64(&mut self, addr: u64, v: u64) -> bool {
        self.write(addr, &v.to_le_bytes())
    }

    /// Number of `read_exact_at` calls so far.
    pub fn read_count(&self) -> u64 {
        self.reads.get()
    }

    fn region_for(&self, addr: u64, len: usize) -> Option<(u64, usize)> {
        let (base, data) = self.regions.range(..=addr).next_back()?;
        let off = usize::try_from(addr.checked_sub(*base)?).ok()?;
        if off.checked_add(len)? <= data.len() {
            Some((*base, off))
        } else {
            None
        }
    }
}

impl Memory for FakeMemory {
    fn read_exact_at(&self, addr: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        self.reads.set(self.reads.get().saturating_add(1));
        match self.region_for(addr, buf.len()) {
            Some((base, off)) => {
                let src = self
                    .regions
                    .get(&base)
                    .and_then(|r| r.get(off..off.saturating_add(buf.len())))
                    .ok_or(ReadError::Unmapped { addr })?;
                buf.copy_from_slice(src);
                Ok(())
            }
            None => {
                // Report the first byte that is really missing so
                // `read_prefix` can use the partial data.
                let mut first_bad = addr;
                if let Some((base, data)) = self.regions.range(..=addr).next_back() {
                    let end = base.saturating_add(u64::try_from(data.len()).unwrap_or(u64::MAX));
                    if end > addr {
                        first_bad = end;
                    }
                }
                Err(ReadError::Unmapped { addr: first_bad })
            }
        }
    }
}

const CACHE_PAGE: u64 = 4096;

type CachePage = Box<[u8; CACHE_PAGE as usize]>;

/// A small read-through cache for the many tiny reads that list walking
/// makes. It caches 4 KiB pages in a direct-mapped table and sends large reads
/// straight through. The cache is only valid for one decoding attempt; make a
/// new one when the target must be re-read.
pub struct CachedMemory<'a> {
    inner: &'a dyn Memory,
    slots: RefCell<Vec<Option<(u64, CachePage)>>>,
    mask: u64,
    hits: Cell<u64>,
    misses: Cell<u64>,
}

impl<'a> CachedMemory<'a> {
    /// Creates a cache with `slots` pages. `slots` is rounded up to a power of two.
    pub fn new(inner: &'a dyn Memory, slots: usize) -> CachedMemory<'a> {
        let n = slots.max(1).next_power_of_two();
        CachedMemory {
            inner,
            slots: RefCell::new(vec![None; n]),
            mask: u64::try_from(n.saturating_sub(1)).unwrap_or(0),
            hits: Cell::new(0),
            misses: Cell::new(0),
        }
    }

    /// Cache hits and misses so far.
    pub fn stats(&self) -> (u64, u64) {
        (self.hits.get(), self.misses.get())
    }

    fn copy_from_page(&self, page: u64, off: usize, out: &mut [u8]) -> bool {
        let mut slots = self.slots.borrow_mut();
        let Ok(idx) = usize::try_from(page & self.mask) else {
            return false;
        };
        let Some(slot) = slots.get_mut(idx) else {
            return false;
        };
        if let Some((p, data)) = slot {
            if *p == page {
                if let Some(src) = data.get(off..off.saturating_add(out.len())) {
                    out.copy_from_slice(src);
                    self.hits.set(self.hits.get().saturating_add(1));
                    return true;
                }
                return false;
            }
        }
        self.misses.set(self.misses.get().saturating_add(1));
        let mut data = Box::new([0u8; CACHE_PAGE as usize]);
        if self
            .inner
            .read_exact_at(page.saturating_mul(CACHE_PAGE), data.as_mut_slice())
            .is_err()
        {
            return false;
        }
        let ok = match data.get(off..off.saturating_add(out.len())) {
            Some(src) => {
                out.copy_from_slice(src);
                true
            }
            None => false,
        };
        *slot = Some((page, data));
        ok
    }
}

impl Memory for CachedMemory<'_> {
    fn read_exact_at(&self, addr: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        let len = u64::try_from(buf.len()).unwrap_or(u64::MAX);
        let page = addr / CACHE_PAGE;
        let off = usize::try_from(addr % CACHE_PAGE).unwrap_or(0);
        let fits_one_page =
            len <= CACHE_PAGE && off.saturating_add(buf.len()) <= CACHE_PAGE as usize;
        if fits_one_page && !buf.is_empty() && self.copy_from_page(page, off, buf) {
            return Ok(());
        }
        self.inner.read_exact_at(addr, buf)
    }
}

/// Counts bytes read and enforces a total budget.
pub struct BudgetedMemory<'a> {
    inner: &'a dyn Memory,
    remaining: Cell<u64>,
    used: Cell<u64>,
    calls: Cell<u64>,
}

impl<'a> BudgetedMemory<'a> {
    /// Wraps `inner`, allowing at most `budget` bytes in total.
    pub fn new(inner: &'a dyn Memory, budget: u64) -> BudgetedMemory<'a> {
        BudgetedMemory {
            inner,
            remaining: Cell::new(budget),
            used: Cell::new(0),
            calls: Cell::new(0),
        }
    }

    /// Bytes requested so far.
    pub fn bytes_read(&self) -> u64 {
        self.used.get()
    }

    /// Number of read calls so far.
    pub fn calls(&self) -> u64 {
        self.calls.get()
    }
}

impl Memory for BudgetedMemory<'_> {
    fn read_exact_at(&self, addr: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        let len = u64::try_from(buf.len()).unwrap_or(u64::MAX);
        if len > self.remaining.get() {
            return Err(ReadError::BudgetExceeded);
        }
        self.remaining.set(self.remaining.get().saturating_sub(len));
        self.used.set(self.used.get().saturating_add(len));
        self.calls.set(self.calls.get().saturating_add(1));
        self.inner.read_exact_at(addr, buf)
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
    fn fake_reads_inside_a_region() {
        let mut m = FakeMemory::new();
        m.map(0x1000, (0u8..=255).collect());
        let mut b = [0u8; 4];
        m.read_exact_at(0x1010, &mut b).unwrap();
        assert_eq!(b, [16, 17, 18, 19]);
        assert_eq!(m.read_u16(0x1001).unwrap(), 0x0201);
    }

    #[test]
    fn fake_never_returns_partial_data() {
        let mut m = FakeMemory::new();
        m.map(0x1000, vec![7u8; 16]);
        let mut b = [0u8; 8];
        assert_eq!(
            m.read_exact_at(0x100c, &mut b),
            Err(ReadError::Unmapped { addr: 0x1010 })
        );
        assert_eq!(
            m.read_exact_at(0x500, &mut b),
            Err(ReadError::Unmapped { addr: 0x500 })
        );
    }

    #[test]
    fn read_prefix_returns_the_good_head() {
        let mut m = FakeMemory::new();
        m.map(0x1000, vec![9u8; 100]);
        let mut b = [0u8; 200];
        assert_eq!(m.read_prefix(0x1000, &mut b), 100);
        assert!(b[..100].iter().all(|x| *x == 9));
        assert_eq!(m.read_prefix(0x2000, &mut b), 0);
    }

    #[test]
    fn cache_serves_repeat_reads_without_asking_again() {
        let mut m = FakeMemory::new();
        m.map(0x1000, vec![5u8; 8192]);
        let c = CachedMemory::new(&m, 16);
        for off in 0..64u64 {
            assert_eq!(c.read_u64(0x1000 + off * 8).unwrap(), 0x0505_0505_0505_0505);
        }
        assert_eq!(m.read_count(), 1);
        assert_eq!(c.stats().0, 63);
        // Reads that cross a page edge still work.
        assert_eq!(c.read_u64(0x1ffc).unwrap(), 0x0505_0505_0505_0505);
    }

    #[test]
    fn cache_passes_errors_through() {
        let m = FakeMemory::new();
        let c = CachedMemory::new(&m, 4);
        assert!(c.read_u64(0x5000).is_err());
    }

    #[test]
    fn budget_is_enforced() {
        let mut m = FakeMemory::new();
        m.map(0, vec![0u8; 64]);
        let b = BudgetedMemory::new(&m, 16);
        assert!(b.read_u64(0).is_ok());
        assert!(b.read_u64(8).is_ok());
        assert_eq!(b.read_u64(16), Err(ReadError::BudgetExceeded));
        assert_eq!(b.bytes_read(), 16);
    }

    #[test]
    fn untouched_pages_of_a_live_process_are_refused_until_touched() {
        // Above glibc's largest dynamic mmap threshold, so the block is a
        // fresh mapping that nothing has touched.
        let mut region = std::hint::black_box(vec![0u8; 64 << 20]);
        let mem = ProcMem::open(std::process::id()).unwrap();
        let middle = region.as_ptr() as u64 + (32 << 20) + 0x2000;
        let refused = mem.read_u64(middle).unwrap_err();
        assert!(
            matches!(refused, ReadError::NotResident { .. }),
            "{refused:?}"
        );
        let off = (32 << 20) + 0x2000;
        region[off] = 7;
        std::hint::black_box(&region);
        assert_eq!(mem.read_u64(middle).unwrap() & 0xff, 7);
    }
}
