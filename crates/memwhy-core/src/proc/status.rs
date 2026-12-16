//! `/proc/PID/status`, `/proc/PID/smaps_rollup` and `/proc/PID/cmdline`.

use std::collections::HashMap;

use crate::error::ProcError;

/// Scheduler state letter from `/proc/PID/status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcState {
    /// Running or runnable (`R`).
    Running,
    /// Sleeping (`S`, `I`).
    Sleeping,
    /// Uninterruptible sleep (`D`).
    DiskSleep,
    /// Stopped (`T`, `t`).
    Stopped,
    /// Exited but not yet reaped (`Z`).
    Zombie,
    /// Dead (`X`).
    Dead,
    /// Anything else.
    Other,
}

/// The fields of `/proc/PID/status` that memwhy uses. Sizes are in bytes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Status {
    /// Command name, at most 15 characters.
    pub name: String,
    /// State letter, `?` when missing.
    pub state_letter: char,
    /// Thread group id.
    pub tgid: u32,
    /// Parent process id.
    pub ppid: u32,
    /// Real, effective, saved and filesystem user ids.
    pub uid: [u32; 4],
    /// Number of threads.
    pub threads: u32,
    /// `VmSize`, absent for kernel threads and zombies.
    pub vm_size: Option<u64>,
    /// `VmRSS`.
    pub vm_rss: Option<u64>,
    /// `VmSwap`.
    pub vm_swap: Option<u64>,
    /// `RssAnon`.
    pub rss_anon: Option<u64>,
    /// `RssFile`.
    pub rss_file: Option<u64>,
    /// `RssShmem`.
    pub rss_shmem: Option<u64>,
    /// Process ids in each nested pid namespace, outermost first.
    pub ns_pid: Vec<u32>,
}

impl Status {
    /// The state as an enum.
    pub fn state(&self) -> ProcState {
        match self.state_letter {
            'R' => ProcState::Running,
            'S' | 'I' => ProcState::Sleeping,
            'D' => ProcState::DiskSleep,
            'T' | 't' => ProcState::Stopped,
            'Z' => ProcState::Zombie,
            'X' | 'x' => ProcState::Dead,
            _ => ProcState::Other,
        }
    }

    /// True for kernel threads: alive but without an address space.
    pub fn is_kernel_thread(&self) -> bool {
        self.vm_size.is_none() && !matches!(self.state(), ProcState::Zombie | ProcState::Dead)
    }
}

fn kb(v: &str) -> Option<u64> {
    let n: u64 = v.split_whitespace().next()?.parse().ok()?;
    n.checked_mul(1024)
}

/// Parses the text of `/proc/PID/status`.
pub fn parse_status(text: &str) -> Result<Status, ProcError> {
    let mut s = Status {
        state_letter: '?',
        ..Status::default()
    };
    let mut seen_name = false;
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key {
            "Name" => {
                s.name = value.to_string();
                seen_name = true;
            }
            "State" => s.state_letter = value.chars().next().unwrap_or('?'),
            "Tgid" => s.tgid = value.parse().unwrap_or(0),
            "PPid" => s.ppid = value.parse().unwrap_or(0),
            "Uid" => {
                for (slot, part) in s.uid.iter_mut().zip(value.split_whitespace()) {
                    *slot = part.parse().unwrap_or(0);
                }
            }
            "Threads" => s.threads = value.parse().unwrap_or(0),
            "VmSize" => s.vm_size = kb(value),
            "VmRSS" => s.vm_rss = kb(value),
            "VmSwap" => s.vm_swap = kb(value),
            "RssAnon" => s.rss_anon = kb(value),
            "RssFile" => s.rss_file = kb(value),
            "RssShmem" => s.rss_shmem = kb(value),
            "NSpid" => {
                s.ns_pid = value
                    .split_whitespace()
                    .filter_map(|p| p.parse().ok())
                    .collect();
            }
            _ => {}
        }
    }
    if !seen_name {
        return Err(ProcError::Parse {
            what: "/proc/PID/status",
            detail: "no Name line".to_string(),
        });
    }
    Ok(s)
}

/// Totals from `/proc/PID/smaps_rollup`, in bytes. The kernel computes these
/// itself, so they are the independent check on memwhy's own page counting.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Rollup {
    /// `Rss`.
    pub rss: u64,
    /// `Pss`.
    pub pss: u64,
    /// `Swap`.
    pub swap: u64,
    /// `Anonymous`.
    pub anonymous: u64,
    /// `Private_Dirty`.
    pub private_dirty: u64,
    /// `Shared_Clean`.
    pub shared_clean: u64,
}

/// Parses `/proc/PID/smaps_rollup`.
pub fn parse_rollup(text: &str) -> Rollup {
    let fields: HashMap<&str, u64> = text
        .lines()
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            Some((k, kb(v)?))
        })
        .collect();
    let get = |k: &str| fields.get(k).copied().unwrap_or(0);
    Rollup {
        rss: get("Rss"),
        pss: get("Pss"),
        swap: get("Swap"),
        anonymous: get("Anonymous"),
        private_dirty: get("Private_Dirty"),
        shared_clean: get("Shared_Clean"),
    }
}

/// Splits `/proc/PID/cmdline` into arguments. At most 64 arguments of 256
/// characters each are kept; the rest is cut, since this is only for display.
pub fn parse_cmdline(raw: &[u8]) -> Vec<String> {
    raw.split(|b| *b == 0)
        .filter(|a| !a.is_empty())
        .take(64)
        .map(|a| String::from_utf8_lossy(a).chars().take(256).collect())
        .collect()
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

    const STATUS: &str = "Name:\tpython3\nUmask:\t0022\nState:\tS (sleeping)\nTgid:\t4242\nNgid:\t0\nPid:\t4242\nPPid:\t1\nUid:\t1000\t1000\t1000\t1000\nThreads:\t3\nNSpid:\t4242\t7\nVmPeak:\t  200000 kB\nVmSize:\t  190000 kB\nVmRSS:\t   12345 kB\nRssAnon:\t    8000 kB\nRssFile:\t    4000 kB\nRssShmem:\t     345 kB\nVmSwap:\t       0 kB\n";

    #[test]
    fn parses_status() {
        let s = parse_status(STATUS).unwrap();
        assert_eq!(s.name, "python3");
        assert_eq!(s.state(), ProcState::Sleeping);
        assert_eq!(s.ppid, 1);
        assert_eq!(s.uid[1], 1000);
        assert_eq!(s.vm_rss, Some(12345 * 1024));
        assert_eq!(s.ns_pid, vec![4242, 7]);
        assert!(!s.is_kernel_thread());
    }

    #[test]
    fn kernel_thread_and_zombie_are_told_apart() {
        let kt = parse_status("Name:\tkworker/0:1\nState:\tI (idle)\nThreads:\t1\n").unwrap();
        assert!(kt.is_kernel_thread());
        let z = parse_status("Name:\tdefunct\nState:\tZ (zombie)\nThreads:\t1\n").unwrap();
        assert_eq!(z.state(), ProcState::Zombie);
        assert!(!z.is_kernel_thread());
    }

    #[test]
    fn rejects_empty_status() {
        assert!(parse_status("").is_err());
        assert!(parse_status("garbage without colon").is_err());
    }

    #[test]
    fn parses_rollup_and_cmdline() {
        let r = parse_rollup("Rss:   100 kB\nPss:    50 kB\nSwap:   4 kB\nbad line\n");
        assert_eq!((r.rss, r.pss, r.swap), (102400, 51200, 4096));
        assert_eq!(parse_cmdline(b"a\0b c\0\0d"), vec!["a", "b c", "d"]);
        assert!(parse_cmdline(b"").is_empty());
    }
}
