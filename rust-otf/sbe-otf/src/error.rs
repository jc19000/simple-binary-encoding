use std::fmt;

use crate::envelope::EnvelopeError;

/// Why a schema was refused while building the IR.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SbeIrErrorKind {
    /// Not well-formed XML, or a DTD (refused: no entity expansion).
    Xml(String),
    /// Root element is not `messageSchema`.
    NotAMessageSchema(String),
    /// Element not allowed here (`xi:include` included: inline the types).
    UnsupportedElement(String),
    MissingAttribute(&'static str),
    InvalidAttribute {
        attr: &'static str,
        value: String,
        reason: String,
    },
    /// Not a symbolic name (`[A-Za-z_][A-Za-z0-9_]*`, at most 64 characters).
    InvalidName(String),
    DuplicateTypeName(String),
    /// Duplicate member name in a block, composite, enum or set.
    DuplicateName(String),
    /// Duplicate field/group/data id in a block, or duplicate enum value / set bit.
    DuplicateId(String),
    DuplicateTemplateId(u16),
    DuplicateMessageName(String),
    NoMessage,
    UnknownType(String),
    CircularRef(String),
    /// Explicit `offset` below the end of the previous element.
    Overlap {
        name: String,
        offset: u32,
        min: u32,
    },
    /// Declared `blockLength` smaller than the fields it must hold.
    BlockLengthTooSmall {
        declared: u32,
        computed: u32,
    },
    /// Block members out of the `field*`, `group*`, `data*` order.
    BadOrder(String),
    BadHeader(String),
    BadDimension(String),
    BadDataEncoding(String),
    BadEnum(String),
    BadSet(String),
    BadConstant(String),
    /// Type not usable as a fixed field (zero-length array, constant composite...).
    BadFieldType(String),
    SinceVersionAboveSchema {
        since: u16,
        schema: u16,
    },
    /// Arithmetic overflow while laying out offsets.
    TooLarge,
    /// A [`crate::SbeLimits`] bound was hit.
    LimitExceeded {
        what: &'static str,
        limit: u64,
    },
}

/// IR build error: what, where (element path) and the XML position (line, column).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SbeIrError {
    pub kind: SbeIrErrorKind,
    pub path: String,
    pub pos: Option<(u32, u32)>,
}

impl fmt::Display for SbeIrErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use SbeIrErrorKind::*;
        match self {
            Xml(e) => write!(f, "XML error: {e}"),
            NotAMessageSchema(n) => write!(f, "root element is {n:?}, expected messageSchema"),
            UnsupportedElement(n) => write!(f, "unsupported element {n:?}"),
            MissingAttribute(a) => write!(f, "missing attribute {a:?}"),
            InvalidAttribute {
                attr,
                value,
                reason,
            } => write!(f, "invalid {attr}={value:?}: {reason}"),
            InvalidName(n) => write!(f, "invalid symbolic name {n:?}"),
            DuplicateTypeName(n) => write!(f, "duplicate type name {n:?}"),
            DuplicateName(n) => write!(f, "duplicate name {n:?}"),
            DuplicateId(n) => write!(f, "duplicate id or value {n}"),
            DuplicateTemplateId(id) => write!(f, "duplicate template id {id}"),
            DuplicateMessageName(n) => write!(f, "duplicate message name {n:?}"),
            NoMessage => write!(f, "schema declares no message"),
            UnknownType(n) => write!(f, "unknown type {n:?}"),
            CircularRef(n) => write!(f, "circular type reference through {n:?}"),
            Overlap { name, offset, min } => {
                write!(
                    f,
                    "{name:?} at offset {offset} overlaps the previous element (ends at {min})"
                )
            }
            BlockLengthTooSmall { declared, computed } => {
                write!(
                    f,
                    "blockLength {declared} smaller than the fields ({computed})"
                )
            }
            BadOrder(m) => write!(f, "{m}: members must be field*, group*, data*"),
            BadHeader(m) => write!(f, "invalid header type: {m}"),
            BadDimension(m) => write!(f, "invalid group dimension type: {m}"),
            BadDataEncoding(m) => write!(f, "invalid variable-length data encoding: {m}"),
            BadEnum(m) => write!(f, "invalid enum: {m}"),
            BadSet(m) => write!(f, "invalid set: {m}"),
            BadConstant(m) => write!(f, "invalid constant: {m}"),
            BadFieldType(m) => write!(f, "invalid field type: {m}"),
            SinceVersionAboveSchema { since, schema } => {
                write!(f, "sinceVersion {since} above the schema version {schema}")
            }
            TooLarge => write!(f, "layout overflows"),
            LimitExceeded { what, limit } => write!(f, "limit exceeded: {what} > {limit}"),
        }
    }
}

impl fmt::Display for SbeIrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.kind)?;
        if !self.path.is_empty() {
            write!(f, " at {}", self.path)?;
        }
        if let Some((line, col)) = self.pos {
            write!(f, " (line {line}, column {col})")?;
        }
        Ok(())
    }
}

impl std::error::Error for SbeIrError {}

/// Why one SBE message (or the envelope around it) was rejected. Positions are byte
/// offsets from the start of the SBE message, except in `Envelope`, whose positions are
/// offsets in the enveloped buffer.
///
/// Shared by every decoder of the workspace. The on-the-fly decoder ([`crate::OtfDecoder`])
/// produces the wire-level kinds; `TemplateUnavailable`, `TimestampOverflow`, `RowBudget`
/// and `TooLarge` come from output-producing decoders such as the Arrow one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SbeDecodeError {
    /// Truncated or inconsistent multi-message envelope.
    Envelope(EnvelopeError),
    /// The message ends inside the structure starting at `at`.
    Truncated {
        at: usize,
    },
    /// A group dimension at `at` announces more bytes than the message holds.
    BadLength {
        at: usize,
    },
    SchemaMismatch {
        got: u64,
    },
    UnknownTemplate(u64),
    /// The template exists but the decoder refused to compile it.
    TemplateUnavailable(u16),
    /// Header `version` beyond `u16`, or above the schema version under
    /// [`crate::NewerVersion::Reject`].
    BadVersion {
        got: u64,
    },
    /// `actingVersion` below the template's `sinceVersion`: its required fields cannot
    /// have been written.
    VersionBelowTemplate {
        version: u16,
        since: u16,
    },
    /// The block at `at` (wire `blockLength`) ends before a field present at the acting
    /// version.
    ShortBlock {
        at: usize,
        block_length: usize,
        needed: u32,
    },
    /// Invalid UTF-8, or a byte ≥ 0x80 in an ASCII field, at `at`.
    BadUtf8 {
        at: usize,
    },
    /// A timestamp-hinted integer at `at` overflows microseconds.
    TimestampOverflow {
        at: usize,
    },
    /// Bytes left after the last known element while `actingVersion` is not newer than
    /// the schema.
    TrailingBytes {
        at: usize,
    },
    /// Group entries (all groups and levels) above the decoder's entry limit.
    TooManyEntries {
        at: usize,
        count: u64,
    },
    /// Output bytes above the decoder's byte budget.
    RowBudget {
        at: usize,
    },
    /// The input does not fit an empty batch: every table it touches was empty before it,
    /// and a column would still exceed its capacity.
    TooLarge {
        template: u16,
    },
}

impl SbeDecodeError {
    /// Stable reason code, suitable for metrics and dead-letter records.
    pub fn kind(&self) -> &'static str {
        use SbeDecodeError::*;
        match self {
            Envelope(_) => "bad_envelope",
            Truncated { .. } => "truncated",
            BadLength { .. } => "bad_length",
            SchemaMismatch { .. } => "schema_mismatch",
            UnknownTemplate(_) => "unknown_template",
            TemplateUnavailable(_) => "plan_error",
            BadVersion { .. } => "bad_version",
            VersionBelowTemplate { .. } => "version_below_template",
            ShortBlock { .. } => "short_block",
            BadUtf8 { .. } => "bad_utf8",
            TimestampOverflow { .. } => "timestamp_overflow",
            TrailingBytes { .. } => "trailing_bytes",
            TooManyEntries { .. } => "too_many_entries",
            RowBudget { .. } => "row_budget",
            TooLarge { .. } => "too_large",
        }
    }

    /// Position of the error in the SBE message, if any.
    pub fn at(&self) -> Option<usize> {
        use SbeDecodeError::*;
        match self {
            Truncated { at }
            | BadLength { at }
            | ShortBlock { at, .. }
            | BadUtf8 { at }
            | TimestampOverflow { at }
            | TrailingBytes { at }
            | TooManyEntries { at, .. }
            | RowBudget { at } => Some(*at),
            SchemaMismatch { .. } | UnknownTemplate(_) | BadVersion { .. } => Some(0),
            _ => None,
        }
    }
}

impl fmt::Display for SbeDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use SbeDecodeError::*;
        match self {
            Envelope(e) => write!(f, "envelope: {e}"),
            Truncated { at } => write!(f, "message truncated in the element at {at}"),
            BadLength { at } => write!(f, "group at {at} announces more than the message"),
            SchemaMismatch { got } => write!(f, "schema id {got} differs from the schema"),
            UnknownTemplate(t) => write!(f, "unknown template id {t}"),
            TemplateUnavailable(t) => write!(f, "template {t} refused by the decoder"),
            BadVersion { got } => write!(f, "header version {got} not accepted"),
            VersionBelowTemplate { version, since } => {
                write!(
                    f,
                    "acting version {version} below template sinceVersion {since}"
                )
            }
            ShortBlock {
                at,
                block_length,
                needed,
            } => write!(
                f,
                "block at {at} of {block_length} bytes ends before a present field ({needed})"
            ),
            BadUtf8 { at } => write!(f, "invalid characters at {at}"),
            TimestampOverflow { at } => write!(f, "timestamp at {at} overflows microseconds"),
            TrailingBytes { at } => write!(f, "unexpected bytes from {at}"),
            TooManyEntries { at, count } => {
                write!(f, "group at {at}: {count} entries above the limit")
            }
            RowBudget { at } => write!(f, "at {at}: value output above the byte budget"),
            TooLarge { template } => {
                write!(
                    f,
                    "value too large for an empty batch of template {template}"
                )
            }
        }
    }
}

impl std::error::Error for SbeDecodeError {}
