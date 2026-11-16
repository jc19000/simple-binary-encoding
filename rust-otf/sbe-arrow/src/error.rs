use std::fmt;

use sbe_otf::SbeDecodeError;

/// Plan compilation error (the IR is valid SBE but cannot be mapped to Arrow as configured).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SbePlanError {
    /// An SBE name collides with a metadata column or uses the reserved `_sbe_` prefix
    /// (`template` is `metadata` for a metadata column using it).
    ReservedColumn { template: String, column: String },
    /// `characterEncoding` other than ASCII or UTF-8 variants.
    UnsupportedCharacterEncoding { path: String, encoding: String },
    /// A message or column name that is not an identifier `[A-Za-z_][A-Za-z0-9_]*`.
    BadName { path: String, name: String },
    /// Two names of one struct differ only by case (case-insensitive query engines).
    CaseCollision { path: String, a: String, b: String },
    /// A timestamp hint on a non 64-bit integer field.
    BadTimestampHint { path: String },
}

impl fmt::Display for SbePlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SbePlanError::ReservedColumn { template, column } => {
                write!(f, "template {template}: column {column:?} is reserved")
            }
            SbePlanError::UnsupportedCharacterEncoding { path, encoding } => {
                write!(f, "{path}: unsupported characterEncoding {encoding:?}")
            }
            SbePlanError::BadName { path, name } => {
                write!(
                    f,
                    "{path}: {name:?} is not an identifier [A-Za-z_][A-Za-z0-9_]*"
                )
            }
            SbePlanError::CaseCollision { path, a, b } => {
                write!(f, "{path}: {a:?} and {b:?} differ only by case")
            }
            SbePlanError::BadTimestampHint { path } => {
                write!(
                    f,
                    "{path}: timestamp semanticType on a non int64/uint64 field"
                )
            }
        }
    }
}

impl std::error::Error for SbePlanError {}

/// A rejected input buffer: nothing of it was kept, whatever the number of messages it holds
/// (a buffer is either fully decoded or fully rejected).
///
/// The whole buffer is not copied here: it is the `value` the caller passed to `push` and
/// still holds, so a reject costs no copy of a possibly large buffer, and nothing in the
/// decoder outlives the `push` call. All positions below are offsets in that buffer; `raw`
/// is a bounded diagnostic excerpt only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SbeReject {
    pub error: SbeDecodeError,
    /// Index in the envelope of the offending message (0 for `Single`).
    pub envelope_index: u32,
    /// Offset in the buffer of the offending message (or envelope frame).
    pub message_offset: usize,
    /// Offset in the buffer where decoding stopped.
    pub position: usize,
    /// Diagnostic excerpt: at most the first [`RAW_EXCERPT_BYTES`] of the offending message,
    /// or of the buffer from the bad frame on.
    pub raw: Vec<u8>,
}

/// Bound of [`SbeReject::raw`]: a reject storm must not copy whole buffers.
pub const RAW_EXCERPT_BYTES: usize = 4096;

/// The first [`RAW_EXCERPT_BYTES`] of `bytes`.
pub(crate) fn excerpt(bytes: &[u8]) -> Vec<u8> {
    bytes[..bytes.len().min(RAW_EXCERPT_BYTES)].to_vec()
}

impl SbeReject {
    pub fn kind(&self) -> &'static str {
        self.error.kind()
    }

    /// One-line diagnostic: where, then what.
    pub fn detail(&self) -> String {
        format!(
            "envelope_index={} message_offset={} position={}: {}",
            self.envelope_index, self.message_offset, self.position, self.error
        )
    }
}

/// An inconsistency of the decoder or its plan, never a property of the input: not a
/// reject, and retrying cannot help.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SbeInternalError {
    pub what: &'static str,
}

impl fmt::Display for SbeInternalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "internal decoder inconsistency: {}", self.what)
    }
}

impl std::error::Error for SbeInternalError {}

/// Outcome of a failed [`crate::SbeColumnar::push`]; in every case nothing of the buffer is
/// kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PushError {
    /// Final: the buffer cannot be decoded.
    Reject(SbeReject),
    /// Pending batches are full: not a reject, not counted. Call `finish_all`, then push the
    /// same buffer again: on an empty decoder it cannot return `Full` again.
    /// `template`: the table found full, for diagnostics only. Decoding stops at the first
    /// overflow, so it is the only table known full; the caller must not `finish` just it.
    Full { template: u16 },
    /// The metadata value at `column` (or the count of values, when `column` is the number
    /// of values given) does not match the plan's metadata columns: a caller bug, nothing
    /// was decoded.
    Metadata { column: usize },
    /// Decoder bug: stop, do not retry.
    Internal(SbeInternalError),
}

impl PushError {
    /// The reject, if this is one.
    pub fn reject(&self) -> Option<&SbeReject> {
        match self {
            PushError::Reject(r) => Some(r),
            _ => None,
        }
    }
}

impl fmt::Display for PushError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PushError::Reject(r) => write!(f, "rejected: {r}"),
            PushError::Full { template } => {
                write!(f, "pending batches full (template {template} overflowed)")
            }
            PushError::Metadata { column } => {
                write!(f, "metadata value {column} does not match its column")
            }
            PushError::Internal(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for PushError {}

impl fmt::Display for SbeReject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} (message {} at {}, position {})",
            self.error, self.envelope_index, self.message_offset, self.position
        )
    }
}

impl std::error::Error for SbeReject {}
