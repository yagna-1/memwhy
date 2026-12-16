//! Errors for reading a process. The command line turns these into advice;
//! this crate only describes what went wrong.

use std::io;

/// Why a process could not be inspected at all.
#[derive(Debug, thiserror::Error)]
pub enum ProcError {
    /// No process has this id.
    #[error("process {pid} does not exist (it may have exited)")]
    NoSuchProcess {
        /// Process id that was asked for.
        pid: u32,
    },
    /// The kernel refused access to a `/proc` file.
    #[error("not allowed to read {what} of process {pid}")]
    PermissionDenied {
        /// Process id that was asked for.
        pid: u32,
        /// The `/proc/PID/...` file name that was refused.
        what: &'static str,
    },
    /// Kernel threads have no user memory to explain.
    #[error("process {pid} is a kernel thread and has no user memory")]
    KernelThread {
        /// Process id that was asked for.
        pid: u32,
    },
    /// A zombie has already released its memory.
    #[error("process {pid} is a zombie: it has exited and holds no memory")]
    Zombie {
        /// Process id that was asked for.
        pid: u32,
    },
    /// The process exited part-way through reading it.
    #[error("process {pid} exited while it was being read")]
    Gone {
        /// Process id that was being read.
        pid: u32,
    },
    /// Some other I/O failure.
    #[error("cannot read {path}: {source}")]
    Io {
        /// File that failed.
        path: String,
        /// Underlying error.
        #[source]
        source: io::Error,
    },
    /// A `/proc` file did not look like the kernel documents it.
    #[error("cannot parse {what}: {detail}")]
    Parse {
        /// Which file or structure.
        what: &'static str,
        /// What was wrong, with the offending text when short.
        detail: String,
    },
}

impl ProcError {
    /// Maps an I/O error on `/proc/PID/<what>` to the most useful variant.
    pub fn from_io(pid: u32, what: &'static str, path: &str, err: io::Error) -> Self {
        match err.kind() {
            io::ErrorKind::NotFound => ProcError::NoSuchProcess { pid },
            io::ErrorKind::PermissionDenied => ProcError::PermissionDenied { pid, what },
            _ => match err.raw_os_error() {
                // ESRCH: the task disappeared between open and read.
                Some(3) => ProcError::Gone { pid },
                _ => ProcError::Io {
                    path: path.to_string(),
                    source: err,
                },
            },
        }
    }
}

/// Why a decoder could not finish. A failing decoder never aborts a report;
/// the failure is recorded as a warning.
#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    /// Memory the decoder needs could not be read.
    #[error("{0}")]
    Read(#[from] crate::proc::ReadError),
    /// The structures looked wrong in a way the decoder cannot work around.
    #[error("{0}")]
    Corrupt(String),
    /// A safety limit (steps, claims, time) was hit before the decoder finished.
    #[error("{0}")]
    LimitExceeded(String),
}

/// Why the accounting step failed.
#[derive(Debug, thiserror::Error)]
pub enum AccountError {
    /// The page table of the process could not be read.
    #[error("{0}")]
    Read(#[from] crate::proc::ReadError),
    /// The buckets did not add up to the resident total. This is a bug in
    /// memwhy, never a property of the target.
    #[error("internal error: buckets sum to {buckets} bytes but the process has {resident} resident bytes")]
    SumMismatch {
        /// Sum of all buckets.
        buckets: u64,
        /// Resident bytes counted from the page table.
        resident: u64,
    },
}

/// Why `inspect` failed.
#[derive(Debug, thiserror::Error)]
pub enum InspectError {
    /// The process could not be opened or read.
    #[error(transparent)]
    Proc(#[from] ProcError),
    /// Accounting failed.
    #[error(transparent)]
    Account(#[from] AccountError),
}
