//! Turns the command line argument into a process id.

use std::fs;
use std::path::Path;

use memwhy_core::proc::pagemap::system_page_size;
use memwhy_core::summary::format_bytes;

use crate::errors::{Code, Failure};

/// A process that matched a name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub pid: u32,
    pub comm: String,
    pub cmdline: String,
    pub rss_bytes: u64,
}

/// Accepts a PID or a name.
pub fn resolve(arg: &str) -> Result<u32, Failure> {
    if let Ok(pid) = arg.parse::<u32>() {
        if pid == 0 {
            return Err(Failure::no_process(
                "memwhy: PID 0 is not a process. Give a PID from `ps`, or a name such as `nginx`."
                    .to_string(),
            ));
        }
        return Ok(pid);
    }
    let me = std::process::id();
    let found = find_by_name(arg, me);
    match found.len() {
        0 => Err(Failure::no_process(format!(
            "memwhy: no running process matches \"{arg}\".\n  \
Check the spelling, or list processes with: ps -eo pid,rss,comm --sort=-rss | head\n  \
Names are matched against the command name, the program file name and the command line."
        ))),
        1 => Ok(found.first().map_or(0, |c| c.pid)),
        n => Err(ambiguous(arg, &found, n)),
    }
}

fn ambiguous(arg: &str, found: &[Candidate], n: usize) -> Failure {
    let mut sorted = found.to_vec();
    sorted.sort_by_key(|c| std::cmp::Reverse(c.rss_bytes));
    let mut msg = format!("memwhy: \"{arg}\" matches {n} processes. Pick one by PID:\n\n");
    msg.push_str(&format!("  {:>8}  {:>10}  COMMAND\n", "PID", "RSS"));
    for c in sorted.iter().take(20) {
        let cmd: String = c.cmdline.chars().take(52).collect();
        msg.push_str(&format!(
            "  {:>8}  {:>10}  {}\n",
            c.pid,
            format_bytes(c.rss_bytes),
            cmd
        ));
    }
    if n > 20 {
        msg.push_str(&format!("  ... and {} more\n", n - 20));
    }
    let first = sorted.first().map_or(0, |c| c.pid);
    msg.push_str(&format!("\nFor example, the largest: memwhy {first}"));
    Failure {
        code: Code::Ambiguous,
        message: msg,
    }
}

fn base_name(p: &str) -> &str {
    Path::new(p)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(p)
}

/// Lists processes whose name matches. Exact matches win over partial ones.
pub fn find_by_name(name: &str, skip_pid: u32) -> Vec<Candidate> {
    let Ok(dir) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let page = system_page_size();
    let needle = name.to_ascii_lowercase();
    let (mut exact, mut partial) = (Vec::new(), Vec::new());
    for entry in dir.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == skip_pid {
            continue;
        }
        let base = format!("/proc/{pid}");
        let Ok(cmd_raw) = fs::read(format!("{base}/cmdline")) else {
            continue;
        };
        if cmd_raw.is_empty() {
            // Kernel threads and zombies have no command line.
            continue;
        }
        let comm = fs::read_to_string(format!("{base}/comm"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let args: Vec<String> = cmd_raw
            .split(|b| *b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        let argv0 = args.first().map(String::as_str).unwrap_or("");
        let exe = fs::read_link(format!("{base}/exe"))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let joined = args.join(" ");
        let rss_pages: u64 = fs::read_to_string(format!("{base}/statm"))
            .ok()
            .and_then(|s| s.split_whitespace().nth(1).and_then(|v| v.parse().ok()))
            .unwrap_or(0);
        let cand = Candidate {
            pid,
            comm: comm.clone(),
            cmdline: joined.clone(),
            rss_bytes: rss_pages.saturating_mul(page),
        };
        if comm == name || base_name(argv0) == name || base_name(&exe) == name {
            exact.push(cand);
        } else if comm.to_ascii_lowercase().contains(&needle)
            || base_name(&exe).to_ascii_lowercase().contains(&needle)
            || joined.to_ascii_lowercase().contains(&needle)
        {
            partial.push(cand);
        }
    }
    if exact.is_empty() {
        partial
    } else {
        exact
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
    fn numbers_are_pids() {
        assert_eq!(resolve("4242").unwrap(), 4242);
        assert!(resolve("0").is_err());
    }

    #[test]
    fn finds_this_test_process_by_name_and_not_by_nonsense() {
        let me = std::process::id();
        // The test binary's own name is a prefix of its comm; skip_pid 0 keeps it in.
        let comm = fs::read_to_string("/proc/self/comm")
            .unwrap()
            .trim()
            .to_string();
        let found = find_by_name(&comm, 0);
        assert!(found.iter().any(|c| c.pid == me), "{found:?}");
        assert!(find_by_name("no-such-process-name-xyz", 0).is_empty());
    }

    #[test]
    fn several_matches_exit_with_a_list() {
        let c = |pid, rss| Candidate {
            pid,
            comm: "x".into(),
            cmdline: format!("x --worker {pid}"),
            rss_bytes: rss,
        };
        let f = ambiguous("x", &[c(1, 10), c(2, 5 << 20), c(3, 7)], 3);
        assert_eq!(f.code, Code::Ambiguous);
        assert!(f.message.contains("matches 3 processes"));
        assert!(f.message.contains("memwhy 2"), "{}", f.message);
        // Largest first.
        let p2 = f.message.find("x --worker 2").unwrap();
        let p1 = f.message.find("x --worker 1").unwrap();
        assert!(p2 < p1);
    }
}
