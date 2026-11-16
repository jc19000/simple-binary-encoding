//! Runtime-loaded SBE (Simple Binary Encoding) schemas, without code generation.
//!
//! - [`SbeIr::from_xml`]: `sbe:messageSchema` XML to a validated, fully laid-out IR. Every
//!   offset is resolved (explicit `offset` attributes included) and every input bound is
//!   checked against [`SbeLimits`], so untrusted schemas can be loaded.
//! - [`OtfDecoder`]: on-the-fly decoding of messages into [`OtfVisitor`] callbacks, in the
//!   spirit of sbe-tool's Java `OtfMessageDecoder`.
//! - [`envelope`]: one message per buffer, or a sequence of `u16` length-prefixed messages.
//! - `encoder` feature: an IR-driven encoder ([`SbeEncoder`]) for tests, fixtures and load
//!   generation.
#![forbid(unsafe_code)]

#[cfg(feature = "encoder")]
pub mod encoder;
pub mod envelope;
mod error;
pub mod ir;
mod limits;
pub mod otf;
pub mod primitive;
mod xml;

#[cfg(all(test, feature = "encoder"))]
mod encoder_tests;
#[cfg(all(test, feature = "encoder"))]
mod otf_tests;
#[cfg(test)]
mod xml_tests;

#[cfg(feature = "encoder")]
pub use encoder::{EncodeOptions, SbeEncodeError, SbeEncoder, SbeValue};
pub use envelope::{Envelope, EnvelopeError, LengthCovers};
pub use error::{SbeDecodeError, SbeIrError, SbeIrErrorKind};
pub use ir::SbeIr;
pub use limits::SbeLimits;
pub use otf::{
    BitSet, EnumValue, FramedError, MessageHeader, NewerVersion, OtfDecoder, OtfLimits, OtfVisitor,
    PrimArray, SetValue, Value,
};
pub use primitive::{ByteOrder, PrimValue, Primitive};

impl SbeIr {
    /// Loads and validates a schema with the default [`SbeLimits`]. No network, no external
    /// entity, no DTD.
    pub fn from_xml(xml: &str) -> Result<Self, SbeIrError> {
        xml::parse(xml, &SbeLimits::default())
    }

    /// Loads and validates an untrusted schema within `limits`.
    pub fn from_xml_with_limits(xml: &str, limits: &SbeLimits) -> Result<Self, SbeIrError> {
        xml::parse(xml, limits)
    }
}
