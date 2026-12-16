//! Safety limits. Target memory is untrusted, so every loop, allocation and
//! read in the crate is bounded by one of these.

use std::time::{Duration, Instant};

/// Bounds applied to one inspection.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Most mappings parsed from `/proc/PID/maps`.
    pub max_mappings: usize,
    /// Largest single read from target memory, in bytes.
    pub read_chunk: usize,
    /// Most heap chunks one decoder visits.
    pub max_walk_steps: u64,
    /// Most entries followed in one free list (tcache bin, fast bin).
    pub max_list_steps: u64,
    /// Most arenas followed from the main arena.
    pub max_arenas: usize,
    /// Most heaps followed in one arena.
    pub max_heaps_per_arena: usize,
    /// Most claims one decoder may return.
    pub max_claims: usize,
    /// Most pages probed when looking for blocks that have no registry.
    pub max_probe_pages: u64,
    /// Most bytes read from the target in total.
    pub max_read_bytes: u64,
    /// How often a walk is repeated when the target changed under it.
    pub torn_retries: u32,
    /// Wall-clock budget for one inspection.
    pub time_budget: Duration,
    /// Set by `inspect` from `time_budget`; decoders only call `expired`.
    pub deadline: Option<Instant>,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_mappings: 2_000_000,
            read_chunk: 1 << 20,
            max_walk_steps: 400_000_000,
            max_list_steps: 8_000_000,
            max_arenas: 4096,
            max_heaps_per_arena: 4096,
            max_claims: 2_000_000,
            max_probe_pages: 262_144,
            max_read_bytes: 64 << 30,
            torn_retries: 12,
            time_budget: Duration::from_secs(30),
            deadline: None,
        }
    }
}

impl Limits {
    /// True once the time budget has run out. Decoders poll this inside long
    /// loops and stop with partial results when it is true.
    pub fn expired(&self) -> bool {
        self.deadline.is_some_and(|d| Instant::now() >= d)
    }

    /// Returns a copy whose deadline is `time_budget` from now.
    pub fn started_now(&self) -> Limits {
        let mut l = self.clone();
        l.deadline = Instant::now().checked_add(self.time_budget);
        l
    }
}
