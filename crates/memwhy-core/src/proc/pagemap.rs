//! `/proc/PID/pagemap`: one 64-bit word per page that says whether the page
//! is in RAM or on swap. Reading it needs no special rights for the flag
//! bits; only the frame numbers are hidden from unprivileged users.

use std::collections::HashMap;
use std::fs::File;
use std::os::unix::fs::FileExt;

use super::mem::ReadError;

/// Bit 63: the page is present in RAM.
pub const PRESENT_BIT: u64 = 1 << 63;
/// Bit 62: the page is in swap.
pub const SWAPPED_BIT: u64 = 1 << 62;

/// A source of per-page residency, real or fake.
pub trait PageMap {
    /// Size of one page in bytes.
    fn page_size(&self) -> u64;

    /// Fills `out` with the entries for pages `first_page`, `first_page + 1`, ...
    /// where a page number is `address / page_size`.
    fn read_entries(&self, first_page: u64, out: &mut [u64]) -> Result<(), ReadError>;
}

/// The real pagemap of a process.
#[derive(Debug)]
pub struct ProcPagemap {
    file: File,
    page_size: u64,
}

impl ProcPagemap {
    /// Opens `/proc/PID/pagemap`.
    pub fn open(pid: u32) -> std::io::Result<ProcPagemap> {
        let file = File::open(format!("/proc/{pid}/pagemap"))?;
        Ok(ProcPagemap {
            file,
            page_size: system_page_size(),
        })
    }
}

impl PageMap for ProcPagemap {
    fn page_size(&self) -> u64 {
        self.page_size
    }

    fn read_entries(&self, first_page: u64, out: &mut [u64]) -> Result<(), ReadError> {
        if out.is_empty() {
            return Ok(());
        }
        let n = out.len();
        let mut raw = vec![0u8; n.saturating_mul(8)];
        let offset = first_page
            .checked_mul(8)
            .filter(|o| *o <= i64::MAX as u64)
            .ok_or(ReadError::Unmapped {
                addr: first_page.saturating_mul(self.page_size),
            })?;
        let mut done = 0usize;
        while done < raw.len() {
            let at = offset.saturating_add(u64::try_from(done).unwrap_or(u64::MAX));
            let Some(rest) = raw.get_mut(done..) else {
                break;
            };
            match self.file.read_at(rest, at) {
                Ok(0) => {
                    return Err(ReadError::Unmapped {
                        addr: first_page
                            .saturating_add(u64::try_from(done / 8).unwrap_or(0))
                            .saturating_mul(self.page_size),
                    })
                }
                Ok(k) => done = done.saturating_add(k),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    return Err(ReadError::from_io(
                        first_page.saturating_mul(self.page_size),
                        &e,
                    ))
                }
            }
        }
        for (dst, chunk) in out.iter_mut().zip(raw.chunks_exact(8)) {
            let mut w = [0u8; 8];
            w.copy_from_slice(chunk);
            *dst = u64::from_le_bytes(w);
        }
        Ok(())
    }
}

/// The page size of this machine, from the auxiliary vector (`AT_PAGESZ`).
/// Falls back to 4096.
pub fn system_page_size() -> u64 {
    const AT_PAGESZ: u64 = 6;
    let Ok(auxv) = std::fs::read("/proc/self/auxv") else {
        return 4096;
    };
    for pair in auxv.chunks_exact(16) {
        let (k, v) = pair.split_at(8);
        let mut kb = [0u8; 8];
        let mut vb = [0u8; 8];
        kb.copy_from_slice(k);
        vb.copy_from_slice(v);
        if u64::from_le_bytes(kb) == AT_PAGESZ {
            let v = u64::from_le_bytes(vb);
            if v.is_power_of_two() && v >= 4096 {
                return v;
            }
        }
    }
    4096
}

/// A fake page map for tests: pages not listed are absent.
#[derive(Debug, Clone)]
pub struct FakePageMap {
    page_size: u64,
    entries: HashMap<u64, u64>,
}

impl FakePageMap {
    /// An empty page map with 4096-byte pages.
    pub fn new() -> FakePageMap {
        FakePageMap {
            page_size: 4096,
            entries: HashMap::new(),
        }
    }

    /// Marks pages covering `[start, end)` as present.
    pub fn set_present(&mut self, start: u64, end: u64) -> &mut FakePageMap {
        let first = start / self.page_size;
        let last = end.div_ceil(self.page_size);
        for p in first..last {
            self.entries.insert(p, PRESENT_BIT);
        }
        self
    }

    /// Marks pages covering `[start, end)` as swapped out.
    pub fn set_swapped(&mut self, start: u64, end: u64) -> &mut FakePageMap {
        let first = start / self.page_size;
        let last = end.div_ceil(self.page_size);
        for p in first..last {
            self.entries.insert(p, SWAPPED_BIT);
        }
        self
    }

    /// Marks the page with this index as absent again.
    pub fn clear_page(&mut self, page: u64) -> &mut FakePageMap {
        self.entries.remove(&page);
        self
    }
}

impl Default for FakePageMap {
    fn default() -> Self {
        FakePageMap::new()
    }
}

impl PageMap for FakePageMap {
    fn page_size(&self) -> u64 {
        self.page_size
    }

    fn read_entries(&self, first_page: u64, out: &mut [u64]) -> Result<(), ReadError> {
        for (i, dst) in out.iter_mut().enumerate() {
            let p = first_page.saturating_add(u64::try_from(i).unwrap_or(0));
            *dst = self.entries.get(&p).copied().unwrap_or(0);
        }
        Ok(())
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
    fn fake_reports_what_was_set() {
        let mut p = FakePageMap::new();
        p.set_present(0x1000, 0x3000).set_swapped(0x5000, 0x6000);
        let mut out = [0u64; 7];
        p.read_entries(0, &mut out).unwrap();
        assert_eq!(out[0], 0);
        assert_eq!(out[1], PRESENT_BIT);
        assert_eq!(out[2], PRESENT_BIT);
        assert_eq!(out[3], 0);
        assert_eq!(out[5], SWAPPED_BIT);
    }

    #[test]
    fn page_size_is_sane() {
        let s = system_page_size();
        assert!(s.is_power_of_two() && s >= 4096);
    }

    #[test]
    fn real_pagemap_of_self_shows_a_resident_page() {
        let pm = ProcPagemap::open(std::process::id()).unwrap();
        let local = [1u8; 4096];
        let addr = local.as_ptr() as u64;
        let mut e = [0u64; 1];
        pm.read_entries(addr / pm.page_size(), &mut e).unwrap();
        assert_ne!(e[0] & PRESENT_BIT, 0);
        assert_eq!(local[0], 1);
    }
}
