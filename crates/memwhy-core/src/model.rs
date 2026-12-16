//! The report model. This is the JSON contract: every type is `serde`
//! round-trippable and every size is a plain integer number of bytes.

use serde::{Deserialize, Serialize};

use crate::container::ContainerInfo;

/// Version of the JSON layout. Increases when a field changes meaning or goes away.
pub const SCHEMA_VERSION: u32 = 1;

/// What a resident byte is being used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BucketKind {
    /// In use by the program.
    Live,
    /// Freed, held in per-thread or per-CPU caches for reuse.
    CachedFree,
    /// Freed, but kept resident by the allocator between live blocks.
    Fragmented,
    /// Never used, or trimmed-off, end of a heap.
    UnusedTop,
    /// Headers and metadata of the allocator.
    AllocatorOverhead,
    /// In use inside a language runtime (Python, Go).
    RuntimeLive,
    /// Free inside a language runtime's own pools.
    RuntimeFree,
    /// Program files and libraries.
    Code,
    /// Other mapped files.
    FileMapped,
    /// Shared memory and tmpfs.
    Shared,
    /// Thread and main stacks.
    Stack,
    /// Mapped directly, owner not known.
    Anonymous,
    /// vdso and similar kernel-provided pages.
    Kernel,
    /// Could not be explained.
    Unknown,
}

impl BucketKind {
    /// Every kind, in the order reports list them.
    pub const ALL: [BucketKind; 14] = [
        BucketKind::Live,
        BucketKind::CachedFree,
        BucketKind::Fragmented,
        BucketKind::UnusedTop,
        BucketKind::AllocatorOverhead,
        BucketKind::RuntimeLive,
        BucketKind::RuntimeFree,
        BucketKind::Code,
        BucketKind::FileMapped,
        BucketKind::Shared,
        BucketKind::Stack,
        BucketKind::Anonymous,
        BucketKind::Kernel,
        BucketKind::Unknown,
    ];

    /// Position in [`BucketKind::ALL`].
    pub fn index(self) -> usize {
        BucketKind::ALL
            .iter()
            .position(|k| *k == self)
            .unwrap_or(BucketKind::ALL.len().saturating_sub(1))
    }

    /// The snake_case name used in JSON.
    pub fn as_str(self) -> &'static str {
        match self {
            BucketKind::Live => "live",
            BucketKind::CachedFree => "cached_free",
            BucketKind::Fragmented => "fragmented",
            BucketKind::UnusedTop => "unused_top",
            BucketKind::AllocatorOverhead => "allocator_overhead",
            BucketKind::RuntimeLive => "runtime_live",
            BucketKind::RuntimeFree => "runtime_free",
            BucketKind::Code => "code",
            BucketKind::FileMapped => "file_mapped",
            BucketKind::Shared => "shared",
            BucketKind::Stack => "stack",
            BucketKind::Anonymous => "anonymous",
            BucketKind::Kernel => "kernel",
            BucketKind::Unknown => "unknown",
        }
    }

    /// A short plain-English label for people.
    pub fn label(self) -> &'static str {
        match self {
            BucketKind::Live => "In use by the program",
            BucketKind::CachedFree => "Freed, kept in caches",
            BucketKind::Fragmented => "Freed, stuck between live blocks",
            BucketKind::UnusedTop => "Unused end of heaps",
            BucketKind::AllocatorOverhead => "Allocator bookkeeping",
            BucketKind::RuntimeLive => "Runtime objects in use",
            BucketKind::RuntimeFree => "Runtime memory, free",
            BucketKind::Code => "Program files and libraries",
            BucketKind::FileMapped => "Other mapped files",
            BucketKind::Shared => "Shared memory",
            BucketKind::Stack => "Stacks",
            BucketKind::Anonymous => "Mapped directly, owner unknown",
            BucketKind::Kernel => "Kernel-provided pages",
            BucketKind::Unknown => "Could not be explained",
        }
    }
}

/// How sure a finding is. `Exact` means counted from the page table or the
/// allocator's own structures with nothing guessed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "level", content = "reason", rename_all = "snake_case")]
pub enum Confidence {
    /// Counted, not guessed.
    Exact,
    /// Derived with a heuristic or from memory that changed while it was read.
    Estimated(String),
    /// Not known.
    Unknown,
}

impl Confidence {
    /// The weaker of two confidences; `Unknown` beats `Estimated` beats `Exact`.
    pub fn weakest(self, other: Confidence) -> Confidence {
        match (&self, &other) {
            (Confidence::Unknown, _) => self,
            (_, Confidence::Unknown) => other,
            (Confidence::Estimated(_), _) => self,
            (_, Confidence::Estimated(_)) => other,
            _ => self,
        }
    }

    /// `exact`, `estimated` or `unknown`.
    pub fn level(&self) -> &'static str {
        match self {
            Confidence::Exact => "exact",
            Confidence::Estimated(_) => "estimated",
            Confidence::Unknown => "unknown",
        }
    }
}

/// A resident total for one kind of memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bucket {
    /// Which kind.
    pub kind: BucketKind,
    /// Resident bytes.
    pub bytes: u64,
    /// Bytes of this kind that are on swap, reported separately from `bytes`.
    pub swap_bytes: u64,
    /// How sure the number is.
    pub confidence: Confidence,
    /// The biggest owners inside the bucket, largest first.
    pub owners: Vec<OwnerShare>,
}

/// Who owns part of a bucket: a decoder name, a library path or a mapping name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerShare {
    /// Decoder name, file path or mapping name.
    pub owner: String,
    /// Resident bytes.
    pub bytes: u64,
}

/// A half-open range of addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteRange {
    /// First address.
    pub start: u64,
    /// Length in bytes.
    pub len: u64,
}

/// One allocator size class.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SizeClass {
    /// Largest block size in the class, in bytes (chunk size for glibc).
    pub size: u64,
    /// Blocks in use.
    pub live_blocks: u64,
    /// Bytes in use.
    pub live_bytes: u64,
    /// Blocks held in caches.
    pub cached_blocks: u64,
    /// Bytes held in caches.
    pub cached_bytes: u64,
    /// Free blocks between live blocks.
    pub free_blocks: u64,
    /// Bytes of those free blocks.
    pub free_bytes: u64,
}

/// One arena of an allocator.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ArenaStats {
    /// Address of the arena structure.
    pub address: u64,
    /// True for the arena that uses `brk`.
    pub main: bool,
    /// Number of heaps (memory regions) the arena owns.
    pub heaps: u32,
    /// Bytes the arena has obtained from the system (virtual, includes
    /// pages that are not resident).
    pub system_bytes: u64,
    /// Bytes in use.
    pub live_bytes: u64,
    /// Bytes held in caches.
    pub cached_bytes: u64,
    /// Free bytes between live blocks.
    pub free_bytes: u64,
    /// Bytes in the unused end of the arena.
    pub top_bytes: u64,
}

/// Numbers a decoder reports. All sizes are virtual: they count every byte
/// the allocator manages, whether or not the page is resident right now.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DecoderStats {
    /// Bytes in blocks the program holds.
    pub live_bytes: u64,
    /// Number of such blocks.
    pub live_blocks: u64,
    /// Bytes in freed blocks held in caches.
    pub cached_bytes: u64,
    /// Number of such blocks.
    pub cached_blocks: u64,
    /// Bytes in freed blocks kept between live blocks.
    pub free_bytes: u64,
    /// Number of such blocks.
    pub free_blocks: u64,
    /// Bytes in unused heap ends.
    pub unused_top_bytes: u64,
    /// Bytes of allocator metadata.
    pub overhead_bytes: u64,
    /// Arenas, largest first.
    pub arenas: Vec<ArenaStats>,
    /// Size classes, largest total first. Empty when the decoder has none.
    pub size_classes: Vec<SizeClass>,
    /// Address ranges that returning unused memory would release. The core
    /// intersects them with resident pages to get a byte count. Not part of
    /// the JSON because addresses of the target are not useful to readers.
    #[serde(skip)]
    pub reclaimable_ranges: Vec<ByteRange>,
}

/// The process being explained.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessInfo {
    /// Process id.
    pub pid: u32,
    /// Command name.
    pub name: String,
    /// Command line arguments, shortened.
    pub cmdline: Vec<String>,
    /// Executable path.
    pub exe: Option<String>,
    /// Build id of the executable.
    pub build_id: Option<String>,
    /// `x86_64`, `aarch64` or `other`.
    pub arch: String,
    /// Scheduler state letter.
    pub state: String,
    /// Number of threads.
    pub threads: u32,
    /// Effective user id.
    pub uid: u32,
    /// The C libraries found, usually one.
    pub libc: Vec<LibcReport>,
}

/// A C library found in the process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibcReport {
    /// `glibc` or `musl`.
    pub kind: String,
    /// Version, when known.
    pub version: Option<String>,
    /// File path.
    pub path: String,
    /// Linked into the executable.
    pub static_in_exe: bool,
}

/// How a decoder fared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecoderOutcome {
    /// Found the allocator or runtime and decoded it.
    Decoded,
    /// Not present in this process.
    Absent,
    /// Present, but decoding failed; see the warnings.
    Failed,
    /// Not tried because process memory could not be read.
    Skipped,
}

/// One line per decoder in the coverage section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecoderRun {
    /// Decoder name.
    pub name: String,
    /// What happened.
    pub outcome: DecoderOutcome,
    /// Version seen, if any.
    pub version: Option<String>,
    /// Why it was or was not used.
    pub detail: String,
}

/// How much of the resident memory the report could explain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Coverage {
    /// Resident bytes counted from the page table.
    pub rss_bytes: u64,
    /// Bytes in every bucket except `anonymous` and `unknown`.
    pub explained_bytes: u64,
    /// Bytes in the `anonymous` bucket.
    pub anonymous_bytes: u64,
    /// Bytes in the `unknown` bucket.
    pub unknown_bytes: u64,
    /// `explained_bytes / rss_bytes`, 1.0 when the process has no resident memory.
    pub explained_ratio: f64,
    /// `Rss` that the kernel reports in `smaps_rollup`, for comparison.
    pub kernel_rss_bytes: Option<u64>,
    /// Process memory could be opened, so allocators could be decoded.
    pub memory_readable: bool,
    /// Which decoders ran.
    pub decoders: Vec<DecoderRun>,
    /// Bytes read from process memory.
    pub bytes_read: u64,
    /// Number of read calls on process memory.
    pub read_calls: u64,
    /// Mappings whose page table could not be read; counted as not resident.
    pub unreadable_mappings: u32,
}

/// One mapping, for the "largest mappings" list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MappingUsage {
    /// First address.
    pub start: u64,
    /// One past the last address.
    pub end: u64,
    /// `rwxp` style permissions.
    pub perms: String,
    /// Path, `[heap]`, `[anonymous]` and so on.
    pub path: String,
    /// Resident bytes.
    pub resident_bytes: u64,
    /// Bytes on swap.
    pub swap_bytes: u64,
    /// The bucket most of the mapping's bytes belong to.
    pub dominant: BucketKind,
}

/// What an allocator or runtime decoder found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllocatorReport {
    /// Decoder name such as `glibc`.
    pub name: String,
    /// Version, when known.
    pub version: Option<String>,
    /// How it was recognised.
    pub evidence: String,
    /// False when the allocator is linked in but has handed out nothing.
    pub active: bool,
    /// How sure the numbers are.
    pub confidence: Confidence,
    /// Resident bytes inside the ranges this decoder claimed.
    pub resident_bytes: u64,
    /// Resident bytes that returning unused memory would release.
    pub reclaimable_bytes: u64,
    /// The decoder's own numbers.
    pub stats: DecoderStats,
    /// Things worth knowing about this decode, in plain words.
    pub notes: Vec<String>,
}

/// A name and a number that back up a finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    /// What the number is.
    pub name: String,
    /// The number, usually bytes.
    pub value: u64,
}

/// Something worth telling the reader.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    /// Stable rule id.
    pub id: String,
    /// One plain sentence.
    pub sentence: String,
    /// Numbers behind the sentence.
    pub evidence: Vec<Evidence>,
    /// How sure the finding is.
    pub confidence: Confidence,
}

/// An action a finding suggests. Never claims a leak from one snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Advice {
    /// Id of the finding this belongs to.
    pub finding_id: String,
    /// What to do, in one sentence.
    pub action: String,
    /// Bytes expected to be released, only when it can be computed.
    pub predicted_saving_bytes: Option<u64>,
    /// How sure the prediction is.
    pub confidence: Confidence,
}

/// Everything memwhy learned about one process at one moment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// See [`SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Version of memwhy that wrote the report.
    pub tool_version: String,
    /// UTC time of the snapshot, RFC 3339.
    pub taken_at: String,
    /// The process.
    pub process: ProcessInfo,
    /// Resident bytes counted from the page table. The buckets add up to this exactly.
    pub rss_bytes: u64,
    /// Bytes of the process that are on swap. Not part of `rss_bytes`.
    pub swap_bytes: u64,
    /// Where the resident bytes went, largest first.
    pub buckets: Vec<Bucket>,
    /// Allocators and runtimes that were decoded.
    pub allocators: Vec<AllocatorReport>,
    /// The largest mappings by resident bytes.
    pub mappings_top: Vec<MappingUsage>,
    /// Container details, when the process runs in one.
    pub container: Option<ContainerInfo>,
    /// Findings from the advice rules.
    pub findings: Vec<Finding>,
    /// Actions, at most three.
    pub advice: Vec<Advice>,
    /// How much was explained and what ran.
    pub coverage: Coverage,
    /// Anything that went wrong or was skipped, in plain words.
    pub warnings: Vec<String>,
    /// Time taken to produce the report.
    pub elapsed_ms: u64,
}

impl Report {
    /// The bucket of this kind, if any bytes landed in it.
    pub fn bucket(&self, kind: BucketKind) -> Option<&Bucket> {
        self.buckets.iter().find(|b| b.kind == kind)
    }

    /// Resident bytes in one kind, 0 when absent.
    pub fn bytes_of(&self, kind: BucketKind) -> u64 {
        self.bucket(kind).map_or(0, |b| b.bytes)
    }

    /// The report of a decoder by name.
    pub fn allocator(&self, name: &str) -> Option<&AllocatorReport> {
        self.allocators.iter().find(|a| a.name == name)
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
    fn bucket_names_match_serde() {
        for k in BucketKind::ALL {
            let json = serde_json::to_string(&k).unwrap();
            assert_eq!(json, format!("\"{}\"", k.as_str()));
            assert_eq!(BucketKind::ALL[k.index()], k);
            let back: BucketKind = serde_json::from_str(&json).unwrap();
            assert_eq!(back, k);
        }
    }

    #[test]
    fn confidence_json_shape() {
        assert_eq!(
            serde_json::to_string(&Confidence::Exact).unwrap(),
            r#"{"level":"exact"}"#
        );
        let e = Confidence::Estimated("torn read".into());
        assert_eq!(
            serde_json::to_string(&e).unwrap(),
            r#"{"level":"estimated","reason":"torn read"}"#
        );
        let back: Confidence = serde_json::from_str(&serde_json::to_string(&e).unwrap()).unwrap();
        assert_eq!(back, e);
    }

    #[test]
    fn weakest_picks_the_less_sure_one() {
        let est = Confidence::Estimated("x".into());
        assert_eq!(Confidence::Exact.weakest(est.clone()), est);
        assert_eq!(
            est.clone().weakest(Confidence::Unknown),
            Confidence::Unknown
        );
        assert_eq!(
            Confidence::Exact.weakest(Confidence::Exact),
            Confidence::Exact
        );
    }
}
