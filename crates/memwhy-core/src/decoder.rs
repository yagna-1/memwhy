//! The decoder contract. A decoder recognises one allocator or runtime in a
//! target process and says which address ranges it owns.

use crate::error::DecodeError;
use crate::limits::Limits;
use crate::model::{BucketKind, Confidence, DecoderStats};
use crate::proc::{ExeInfo, Mapping, Memory};

/// Everything a decoder may look at. Built once per attempt.
pub struct Target<'a> {
    /// Process id.
    pub pid: u32,
    /// All mappings, sorted by address.
    pub maps: &'a [Mapping],
    /// Process memory. Swapped-out pages fail to read instead of being faulted in.
    pub mem: &'a dyn Memory,
    /// Executable and libc facts, with symbols when files are not stripped.
    pub exe: &'a ExeInfo,
    /// Bounds every loop and read must respect.
    pub limits: &'a Limits,
}

impl Target<'_> {
    /// The mapping containing `addr`.
    pub fn mapping_at(&self, addr: u64) -> Option<&Mapping> {
        let idx = self.maps.partition_point(|m| m.end <= addr);
        self.maps.get(idx).filter(|m| m.start <= addr)
    }
}

/// Result of looking for an allocator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Detection {
    /// Not in this process.
    Absent,
    /// In this process.
    Present {
        /// Version when known.
        version: Option<String>,
        /// How it was recognised, in one phrase.
        evidence: String,
    },
}

/// Where a decoder sits when two decoders claim the same bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Layer {
    /// Wins over allocators: a language runtime (Python, Go) that lives on
    /// top of an allocator's live blocks.
    Runtime,
    /// A general-purpose allocator (glibc, jemalloc, ...). The default.
    Allocator,
}

/// A claim on a range of the target's address space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Claim {
    /// First address.
    pub start: u64,
    /// Length in bytes.
    pub len: u64,
    /// What the bytes are.
    pub kind: BucketKind,
    /// Decoder name; shown as the owner in reports.
    pub owner: &'static str,
}

impl Claim {
    /// One past the last address, saturating.
    pub fn end(&self) -> u64 {
        self.start.saturating_add(self.len)
    }
}

/// What a decoder found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decoded {
    /// Non-overlapping within one decoder. Overlaps are repaired by the core
    /// (earlier start wins) and reported as a warning.
    pub claims: Vec<Claim>,
    /// Numbers for the report.
    pub stats: DecoderStats,
    /// Whether the numbers were counted or estimated.
    pub confidence: Confidence,
    /// Plain-words remarks shown with the allocator.
    pub notes: Vec<String>,
}

/// Recognises one allocator or runtime and claims address ranges.
///
/// Rules for implementers: never panic on target bytes, never loop without a
/// cap from `Limits`, never allocate based on a length read from the target
/// without checking it against a mapping. Reading goes through `Target::mem`.
pub trait Decoder {
    /// Short stable name: `glibc`, `cpython`, `jemalloc`, `go`.
    fn name(&self) -> &'static str;

    /// Runtimes return [`Layer::Runtime`]; everything else keeps the default.
    fn layer(&self) -> Layer {
        Layer::Allocator
    }

    /// Cheap check whether this allocator is in the process.
    fn detect(&self, t: &Target) -> Detection;

    /// Walks the allocator's structures. Only called after `detect` said
    /// `Present`.
    fn decode(&self, t: &Target) -> Result<Decoded, DecodeError>;
}

/// The decoders to try, in registration order.
///
/// Overlaps are resolved by [`Layer`] first (runtimes win), then by
/// registration order (earlier wins).
pub struct Registry {
    decoders: Vec<Box<dyn Decoder>>,
}

impl Registry {
    /// A registry with no decoders.
    pub fn empty() -> Registry {
        Registry {
            decoders: Vec::new(),
        }
    }

    /// The decoders that ship with memwhy; see `decoders::builtin`.
    pub fn builtin() -> Registry {
        Registry {
            decoders: crate::decoders::builtin(),
        }
    }

    /// Adds a decoder after the existing ones.
    pub fn register(&mut self, d: Box<dyn Decoder>) -> &mut Registry {
        self.decoders.push(d);
        self
    }

    /// Decoders in priority order: runtimes first, then allocators, each
    /// group in registration order.
    pub fn in_priority_order(&self) -> Vec<&dyn Decoder> {
        let mut v: Vec<&dyn Decoder> = self.decoders.iter().map(|b| b.as_ref()).collect();
        v.sort_by_key(|d| d.layer());
        v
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

    struct Fake(&'static str, Layer);
    impl Decoder for Fake {
        fn name(&self) -> &'static str {
            self.0
        }
        fn layer(&self) -> Layer {
            self.1
        }
        fn detect(&self, _t: &Target) -> Detection {
            Detection::Absent
        }
        fn decode(&self, _t: &Target) -> Result<Decoded, DecodeError> {
            Err(DecodeError::Corrupt("never called".into()))
        }
    }

    #[test]
    fn runtimes_come_first_and_order_is_stable() {
        let mut r = Registry::empty();
        r.register(Box::new(Fake("glibc", Layer::Allocator)))
            .register(Box::new(Fake("cpython", Layer::Runtime)))
            .register(Box::new(Fake("jemalloc", Layer::Allocator)))
            .register(Box::new(Fake("go", Layer::Runtime)));
        let names: Vec<_> = r.in_priority_order().iter().map(|d| d.name()).collect();
        assert_eq!(names, ["cpython", "go", "glibc", "jemalloc"]);
    }
}
