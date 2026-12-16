//! Turns failures into plain messages that say what to do next, and picks
//! the exit code.

use std::fs;

use memwhy_core::container::self_in_container;
use memwhy_core::{AccountError, InspectError, ProcError};

/// Exit codes. Documented in `--help` and docs/ARCHITECTURE.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Code {
    /// Unexpected failure.
    Internal = 1,
    /// Process missing or gone.
    NoProcess = 3,
    /// Permission refused.
    Permission = 4,
    /// A name matched several processes.
    Ambiguous = 5,
    /// Kernel thread or zombie.
    NoMemory = 6,
}

impl Code {
    pub fn as_u8(self) -> u8 {
        self as u8
    }
}

/// A failure ready to print.
#[derive(Debug)]
pub struct Failure {
    pub code: Code,
    pub message: String,
}

impl Failure {
    pub fn internal(message: String) -> Failure {
        Failure {
            code: Code::Internal,
            message: format!("memwhy: {message}\nThis is not expected. Please report it at https://github.com/yagna-1/memwhy/issues and include the output of `uname -a`."),
        }
    }

    pub fn no_process(message: String) -> Failure {
        Failure {
            code: Code::NoProcess,
            message,
        }
    }
}

/// The command to run again with more rights, built from this run's own arguments.
pub fn retry_command() -> String {
    let args: Vec<String> = std::env::args()
        .skip(1)
        .map(|a| {
            if a.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_./=:@".contains(c))
            {
                a
            } else {
                format!("'{}'", a.replace('\'', "'\\''"))
            }
        })
        .collect();
    format!("sudo memwhy {}", args.join(" "))
}

fn effective_uid() -> Option<u32> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|v| v.split_whitespace().nth(1))
        .and_then(|v| v.parse().ok())
}

/// Advice for a refused read: the exact command, or the container capability.
pub fn permission_advice(pid: u32) -> String {
    if self_in_container() {
        format!(
            "memwhy is running inside a container, which usually may not read other processes.\n  \
Start the container with the SYS_PTRACE capability:\n    \
docker run --cap-add SYS_PTRACE ...\n    \
Kubernetes: securityContext: {{ capabilities: {{ add: [\"SYS_PTRACE\"] }} }}\n  \
To look at a process of another container also share its PID namespace (docker run --pid=container:NAME, or --pid=host).\n  \
Then run: memwhy {pid}"
        )
    } else if effective_uid() == Some(0) {
        let yama = fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        format!(
            "Even root was refused (kernel.yama.ptrace_scope={}). Check `cat /proc/{pid}/status` and the security module (SELinux, AppArmor) that governs access to /proc.",
            if yama.is_empty() { "unknown" } else { &yama }
        )
    } else {
        format!(
            "Run it with more rights:\n    {}\n  Or give the binary the capability once:\n    sudo setcap cap_sys_ptrace,cap_dac_read_search+ep $(command -v memwhy)",
            retry_command()
        )
    }
}

/// Converts a core error to a failure with advice.
pub fn from_inspect(e: &InspectError, pid: u32) -> Failure {
    match e {
        InspectError::Proc(p) => from_proc(p, pid),
        InspectError::Account(AccountError::SumMismatch { .. }) => Failure::internal(e.to_string()),
        InspectError::Account(a) => Failure::internal(a.to_string()),
    }
}

fn from_proc(e: &ProcError, pid: u32) -> Failure {
    match e {
        ProcError::NoSuchProcess { .. } | ProcError::Gone { .. } => Failure::no_process(format!(
            "memwhy: there is no process with PID {pid}, or it exited while being read.\n  \
List processes with: ps -eo pid,rss,comm --sort=-rss | head\n  \
Inside a container only the container's own processes are visible unless it shares the host PID namespace."
        )),
        ProcError::PermissionDenied { what, .. } => Failure {
            code: Code::Permission,
            message: format!(
                "memwhy: not allowed to read {what} of process {pid}.\n  {}",
                permission_advice(pid)
            ),
        },
        ProcError::KernelThread { .. } => Failure {
            code: Code::NoMemory,
            message: format!(
                "memwhy: process {pid} is a kernel thread. It has no user memory to explain.\n  \
Pick a user process, for example the largest ones: ps -eo pid,rss,comm --sort=-rss | head"
            ),
        },
        ProcError::Zombie { .. } => Failure {
            code: Code::NoMemory,
            message: format!(
                "memwhy: process {pid} is a zombie: it has exited and holds no memory.\n  \
It disappears when its parent process collects its exit status."
            ),
        },
        ProcError::Io { .. } | ProcError::Parse { .. } => Failure::internal(e.to_string()),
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
    fn codes_are_stable() {
        assert_eq!(Code::Internal.as_u8(), 1);
        assert_eq!(Code::NoProcess.as_u8(), 3);
        assert_eq!(Code::Permission.as_u8(), 4);
        assert_eq!(Code::Ambiguous.as_u8(), 5);
        assert_eq!(Code::NoMemory.as_u8(), 6);
    }

    #[test]
    fn every_process_error_says_what_to_do() {
        let cases = [
            ProcError::NoSuchProcess { pid: 7 },
            ProcError::PermissionDenied {
                pid: 7,
                what: "maps",
            },
            ProcError::KernelThread { pid: 7 },
            ProcError::Zombie { pid: 7 },
            ProcError::Gone { pid: 7 },
        ];
        for c in cases {
            let f = from_proc(&c, 7);
            assert!(f.message.contains("7"), "{}", f.message);
            assert!(f.message.contains("\n  "), "no next step in: {}", f.message);
        }
        assert_eq!(
            from_proc(&ProcError::Zombie { pid: 1 }, 1).code,
            Code::NoMemory
        );
        assert_eq!(
            from_proc(&ProcError::Gone { pid: 1 }, 1).code,
            Code::NoProcess
        );
    }
}
