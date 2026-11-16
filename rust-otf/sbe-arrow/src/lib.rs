//! Columnar decoding of SBE messages into Arrow record batches, with schemas loaded at run
//! time (no code generation), on top of [`sbe_otf`].
//!
//! - [`SbePlan::compile`]: a flat per-template extraction plan and its Arrow schema, from an
//!   [`SbeIr`] and an [`SbeMapping`] (uint64 representation, timestamp hints, envelope,
//!   caller-provided metadata columns).
//! - [`SbeColumnar`]: plan-driven decoding of input buffers into one table per template,
//!   with atomic rejection of malformed buffers and bounded output per buffer.
#![forbid(unsafe_code)]

pub mod columnar;
mod error;
pub mod plan;

#[cfg(test)]
mod plan_tests;

pub use columnar::{DecodeLimits, MetaValue, SbeColumnar, SbeCounters};
pub use error::{PushError, RAW_EXCERPT_BYTES, SbeInternalError, SbePlanError, SbeReject};
pub use plan::{MetaColumn, MetaType, NewerVersion, SbeMapping, SbePlan, TemplatePlan, Uint64As};
pub use sbe_otf;
pub use sbe_otf::{
    ByteOrder, Envelope, EnvelopeError, LengthCovers, PrimValue, Primitive, SbeDecodeError, SbeIr,
    SbeIrError, SbeIrErrorKind, SbeLimits,
};
#[cfg(feature = "encoder")]
pub use sbe_otf::{EncodeOptions, SbeEncodeError, SbeEncoder, SbeValue};
pub use sbe_otf::{envelope, ir, primitive};
