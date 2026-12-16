//! Explains where a live Linux process's memory went.
//!
//! The crate reads `/proc/PID/{maps,pagemap,mem,...}` read-only, lets
//! decoders claim address ranges for the allocators they recognise, splits
//! every resident page between those claims, and returns a [`model::Report`]
//! whose buckets add up to the resident total exactly. It never prints.
//!
//! Start with [`inspect::inspect`].

pub mod account;
pub mod container;
pub mod decoder;
pub mod decoders;
pub mod error;
pub mod inspect;
pub mod limits;
pub mod model;
pub mod proc;
pub mod summary;

pub use decoder::{Claim, Decoded, Decoder, Detection, Layer, Registry, Target};
pub use error::{AccountError, DecodeError, InspectError, ProcError};
pub use inspect::{analyze, inspect, inspect_with, AnalysisInput, InspectOptions};
pub use limits::Limits;
pub use model::{BucketKind, Confidence, Report};
