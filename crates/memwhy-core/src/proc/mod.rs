//! Process access: everything that reads `/proc` lives here.

pub mod exe;
pub mod maps;
pub mod mem;
pub mod pagemap;
pub mod status;

use std::fs;

pub use exe::{Arch, ExeInfo, ImageInfo, LibcInfo, LibcKind, LinkKind};
pub use maps::{parse_maps, MapPath, Mapping, Perms};
pub use mem::{BudgetedMemory, CachedMemory, FakeMemory, Memory, MemoryExt, ProcMem, ReadError};
pub use pagemap::{FakePageMap, PageMap, ProcPagemap, PRESENT_BIT, SWAPPED_BIT};
pub use status::{parse_cmdline, parse_rollup, parse_status, ProcState, Rollup, Status};

use crate::error::ProcError;
use crate::limits::Limits;

/// Everything read from a live process before analysis starts.
#[derive(Debug)]
pub struct LiveProcess {
    /// Process id.
    pub pid: u32,
    /// `/proc/PID/status`.
    pub status: Status,
    /// Arguments from `/proc/PID/cmdline`.
    pub cmdline: Vec<String>,
    /// `/proc/PID/maps`.
    pub maps: Vec<Mapping>,
    /// Executable and libc facts.
    pub exe: ExeInfo,
    /// `/proc/PID/smaps_rollup`, when the kernel has it.
    pub rollup: Option<Rollup>,
    /// The page table.
    pub pagemap: ProcPagemap,
    /// Process memory, or why it could not be opened. Without it memwhy
    /// still accounts for pages but cannot decode allocators.
    pub mem: Result<ProcMem, ReadError>,
}

impl LiveProcess {
    /// Opens `/proc/PID` read-only and reads the small files.
    ///
    /// Fails clearly for a process that is gone, forbidden, a kernel thread
    /// or a zombie. Failing to open `/proc/PID/mem` is not fatal.
    pub fn open(pid: u32, limits: &Limits) -> Result<LiveProcess, ProcError> {
        let status_path = format!("/proc/{pid}/status");
        let status_text = fs::read_to_string(&status_path)
            .map_err(|e| ProcError::from_io(pid, "status", &status_path, e))?;
        let status = parse_status(&status_text)?;
        match status.state() {
            ProcState::Zombie | ProcState::Dead => return Err(ProcError::Zombie { pid }),
            _ if status.is_kernel_thread() => return Err(ProcError::KernelThread { pid }),
            _ => {}
        }
        let maps = read_maps_with_retry(pid, limits)?;
        let pagemap_path = format!("/proc/{pid}/pagemap");
        let pagemap = ProcPagemap::open(pid)
            .map_err(|e| ProcError::from_io(pid, "pagemap", &pagemap_path, e))?;
        let mem = ProcMem::open(pid).map_err(|e| ReadError::from_io(0, &e));
        let exe = ExeInfo::probe(pid, &maps);
        let rollup = fs::read_to_string(format!("/proc/{pid}/smaps_rollup"))
            .ok()
            .map(|t| parse_rollup(&t));
        let cmdline = fs::read(format!("/proc/{pid}/cmdline"))
            .map(|raw| parse_cmdline(&raw))
            .unwrap_or_default();
        Ok(LiveProcess {
            pid,
            status,
            cmdline,
            maps,
            exe,
            rollup,
            pagemap,
            mem,
        })
    }
}

fn read_maps_with_retry(pid: u32, limits: &Limits) -> Result<Vec<Mapping>, ProcError> {
    let path = format!("/proc/{pid}/maps");
    let mut last: Option<ProcError> = None;
    // The kernel can hand out a torn snapshot while the process maps and
    // unmaps memory; parsing then fails on overlap. Reading again fixes it.
    for _ in 0..4 {
        let raw = fs::read(&path).map_err(|e| ProcError::from_io(pid, "maps", &path, e))?;
        match parse_maps(&raw, limits.max_mappings) {
            Ok(m) => return Ok(m),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or(ProcError::Parse {
        what: "/proc/PID/maps",
        detail: "unreadable".to_string(),
    }))
}
