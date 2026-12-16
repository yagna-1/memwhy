//! Built-in decoders.
//!
//! To add one, write a type that implements [`crate::decoder::Decoder`] in
//! its own module and add one line to [`builtin`].

pub mod glibc;

use crate::decoder::Decoder;

/// The decoders that ship with memwhy, in registration order.
pub fn builtin() -> Vec<Box<dyn Decoder>> {
    vec![Box::new(glibc::GlibcDecoder)]
}
