//! Container and cgroup facts: is the process in a container, and what limit
//! does its cgroup impose. Only cgroup v2 limits are read.

use std::fs;

use serde::{Deserialize, Serialize};

/// Where the process runs, when that is not the plain host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerInfo {
    /// Container runtime guessed from the cgroup path (`docker`,
    /// `kubernetes`, `containerd`, `podman`, `lxc`), if recognisable.
    pub runtime: Option<String>,
    /// The cgroup path as seen from this system.
    pub cgroup_path: String,
    /// `memory.max` of the cgroup, absent when unlimited or unknown.
    pub memory_limit_bytes: Option<u64>,
    /// `memory.current` of the cgroup, when readable.
    pub memory_current_bytes: Option<u64>,
    /// The process id inside the container's own pid namespace.
    pub pid_in_container: Option<u32>,
}

/// Picks the unified (v2) cgroup path out of `/proc/PID/cgroup`.
pub fn parse_cgroup_v2_path(text: &str) -> Option<String> {
    text.lines()
        .find_map(|l| l.strip_prefix("0::"))
        .map(|p| p.trim().to_string())
}

/// Guesses the runtime from a cgroup path.
pub fn runtime_from_cgroup_path(path: &str) -> Option<&'static str> {
    let p = path.to_ascii_lowercase();
    // Order matters: kubernetes paths also contain the runtime name.
    [
        ("kubepods", "kubernetes"),
        ("docker", "docker"),
        ("libpod", "podman"),
        ("crio", "cri-o"),
        ("containerd", "containerd"),
        ("lxc", "lxc"),
    ]
    .iter()
    .find(|(needle, _)| p.contains(needle))
    .map(|(_, name)| *name)
}

/// Parses a cgroup v2 limit file: a number of bytes, or `max`.
pub fn parse_limit(text: &str) -> Option<u64> {
    let t = text.trim();
    if t == "max" {
        None
    } else {
        t.parse().ok()
    }
}

/// Looks at `/proc/PID/cgroup` and the cgroup's memory files. Returns `None`
/// for a process on the plain host (root cgroup, not in a nested pid
/// namespace).
pub fn detect(pid: u32, ns_pid: &[u32]) -> Option<ContainerInfo> {
    let text = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let path = parse_cgroup_v2_path(&text).or_else(|| {
        text.lines()
            .find(|l| l.contains("memory"))
            .and_then(|l| l.splitn(3, ':').nth(2))
            .map(str::to_string)
    })?;
    let runtime = runtime_from_cgroup_path(&path).map(str::to_string);
    let nested_pid_ns = ns_pid.len() > 1;
    if runtime.is_none() && !nested_pid_ns {
        return None;
    }
    let dir = format!("/sys/fs/cgroup{}", if path == "/" { "" } else { &path });
    let read = |name: &str| fs::read_to_string(format!("{dir}/{name}")).ok();
    Some(ContainerInfo {
        runtime,
        cgroup_path: path,
        memory_limit_bytes: read("memory.max").and_then(|t| parse_limit(&t)),
        memory_current_bytes: read("memory.current").and_then(|t| t.trim().parse().ok()),
        pid_in_container: ns_pid.last().copied().filter(|_| nested_pid_ns),
    })
}

/// True when this very process runs inside a container. The command line
/// uses it to choose between "run with sudo" and "add a capability" advice.
pub fn self_in_container() -> bool {
    if fs::metadata("/.dockerenv").is_ok() || fs::metadata("/run/.containerenv").is_ok() {
        return true;
    }
    fs::read_to_string("/proc/self/cgroup")
        .ok()
        .and_then(|t| parse_cgroup_v2_path(&t).or(Some(t)))
        .is_some_and(|p| runtime_from_cgroup_path(&p).is_some())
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
    fn parses_v2_path() {
        let t = "0::/kubepods.slice/kubepods-burstable.slice/cri-containerd-abc.scope\n";
        let p = parse_cgroup_v2_path(t).unwrap();
        assert_eq!(runtime_from_cgroup_path(&p), Some("kubernetes"));
        assert_eq!(
            runtime_from_cgroup_path("/system.slice/docker-1.scope"),
            Some("docker")
        );
        assert_eq!(runtime_from_cgroup_path("/user.slice"), None);
        assert_eq!(parse_cgroup_v2_path("1:name=systemd:/x\n"), None);
    }

    #[test]
    fn limits() {
        assert_eq!(parse_limit("max\n"), None);
        assert_eq!(parse_limit("1048576\n"), Some(1_048_576));
        assert_eq!(parse_limit("junk"), None);
    }
}
