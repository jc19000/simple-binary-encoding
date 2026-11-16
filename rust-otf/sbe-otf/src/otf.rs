//! On-the-fly decoding driven by the IR, in the spirit of sbe-tool's Java
//! `OtfMessageDecoder` and `TokenListener`: no generated code, a schema loaded at run time,
//! and a visitor ([`OtfVisitor`]) called for every element of the message in wire order.
//!
//! Differences with the Java decoder:
//! - versioning is applied by the decoder: an element whose `sinceVersion` is above the
//!   acting version is reported as absent ([`Value::Absent`], `None` counts and data) instead
//!   of being read, with the composite member rule of sbe-tool's `IrGenerator` (a `<type>`
//!   member takes the version of its enclosing composite, other members their own);
//! - optional values equal to their `nullValue` are reported as [`Value::Null`] (enums: as
//!   [`EnumValue::Null`], whatever their presence, as sbe-tool's `NULL_VAL`);
//! - malformed input is an [`SbeDecodeError`], never a panic: every read is bounded, a block
//!   shorter than the fields present at its version is refused, and the number of group
//!   entries of a message is capped ([`OtfLimits`]).
//!
//! Events already delivered when an error is found are not withdrawn: a visitor that builds
//! output should discard it on error. Recursion follows composite and group nesting, both
//! bounded by `SbeLimits::max_depth` when the schema was loaded.

use std::sync::Arc;

use crate::envelope::{Envelope, EnvelopeError};
use crate::error::SbeDecodeError;
use crate::ir::*;
use crate::primitive::{ByteOrder, PrimValue, Primitive};

/// What to do with a message whose acting version is above the schema version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum NewerVersion {
    /// SBE extension rule: decode the known elements, skip the rest of each block and the
    /// bytes after the last known element.
    #[default]
    Tolerate,
    /// Reject the message (`bad_version`).
    Reject,
}

/// Work bounds of one decoded message, whatever its bytes announce.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtfLimits {
    /// Group entries of one message, all groups and levels, empty entries included. Entries
    /// of a zero-length block take no wire bytes, so only this bounds the work they cause.
    pub max_group_entries: u64,
}

impl Default for OtfLimits {
    fn default() -> Self {
        OtfLimits {
            max_group_entries: 65_536,
        }
    }
}

/// The four fields of a message header, as read on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MessageHeader {
    pub block_length: u64,
    pub template_id: u64,
    pub schema_id: u64,
    pub version: u64,
}

impl MessageHeader {
    /// Reads the header at the start of `msg` with the schema's header layout.
    pub fn read(
        layout: &HeaderLayout,
        order: ByteOrder,
        msg: &[u8],
    ) -> Result<Self, SbeDecodeError> {
        let hdr = msg
            .get(..layout.size as usize)
            .ok_or(SbeDecodeError::Truncated { at: 0 })?;
        let field = |f: SizeField| {
            order
                .read_uint(hdr, f.offset as usize, f.primitive.size())
                .ok_or(SbeDecodeError::Truncated { at: 0 })
        };
        Ok(MessageHeader {
            block_length: field(layout.block_length)?,
            template_id: field(layout.template_id)?,
            schema_id: field(layout.schema_id)?,
            version: field(layout.version)?,
        })
    }
}

/// Value of a `<type>` (field or composite member).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Value<'a> {
    /// Not on the wire at the acting version.
    Absent,
    /// Optional value equal to its `nullValue` (or NaN for a float without one).
    Null,
    /// `presence="constant"`: the schema value, never on the wire.
    Constant(&'a ConstValue),
    Scalar(PrimValue),
    /// `char` array: the raw bytes, NUL padding included (see [`trim_nul`]). Characters are
    /// not validated against the declared `characterEncoding`.
    Chars(&'a [u8]),
    /// Fixed array of a non-`char` primitive.
    Array(PrimArray<'a>),
}

/// `bytes` up to its first NUL: the usual reading of a fixed-length `char` array.
pub fn trim_nul(bytes: &[u8]) -> &[u8] {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    &bytes[..end]
}

/// A fixed array of primitives, read lazily from the message.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PrimArray<'a> {
    bytes: &'a [u8],
    primitive: Primitive,
    order: ByteOrder,
    /// Null detection of an optional array: an item equal to the null value is null.
    null: Option<NullCheck>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NullCheck {
    Bits(u64),
    NaN,
}

impl NullCheck {
    fn of(p: Primitive, null: PrimValue) -> Self {
        match null {
            PrimValue::Float(f) if f.is_nan() => NullCheck::NaN,
            v => NullCheck::Bits(p.raw_bits(v)),
        }
    }

    fn matches(self, p: Primitive, raw: u64) -> bool {
        match self {
            NullCheck::Bits(n) => raw == n,
            NullCheck::NaN => match p {
                Primitive::Float => f32::from_bits(raw as u32).is_nan(),
                Primitive::Double => f64::from_bits(raw).is_nan(),
                _ => false,
            },
        }
    }
}

impl<'a> PrimArray<'a> {
    pub fn primitive(&self) -> Primitive {
        self.primitive
    }

    pub fn len(&self) -> usize {
        self.bytes.len() / self.primitive.size() as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Item `i`; `None` out of range.
    pub fn get(&self, i: usize) -> Option<PrimValue> {
        self.raw(i).map(|r| self.primitive.from_raw(r))
    }

    /// Whether item `i` of an optional array equals the null value.
    pub fn is_null_at(&self, i: usize) -> bool {
        match (self.null, self.raw(i)) {
            (Some(n), Some(r)) => n.matches(self.primitive, r),
            _ => false,
        }
    }

    /// Raw bits of item `i`.
    pub fn raw(&self, i: usize) -> Option<u64> {
        let size = self.primitive.size();
        let at = i.checked_mul(size as usize)?;
        self.order.read_uint(self.bytes, at, size)
    }

    /// Items in order, `None` for a null item of an optional array.
    pub fn iter(&self) -> impl Iterator<Item = Option<PrimValue>> + '_ {
        (0..self.len()).map(|i| {
            if self.is_null_at(i) {
                None
            } else {
                self.get(i)
            }
        })
    }
}

/// Value of an enum field or member.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum EnumValue<'a> {
    Absent,
    /// The raw value equals the enum `nullValue`.
    Null,
    /// Constant enum field (`valueRef`).
    Constant {
        name: &'a str,
        raw: PrimValue,
    },
    /// `name` is `None` for a value the schema does not declare.
    Value {
        raw: u64,
        name: Option<&'a str>,
    },
}

/// Value of a set (bitset) field or member. Bits without a choice are kept in
/// [`BitSet::raw`]; a choice newer than the acting version reads `false`, as sbe-tool's
/// generated decoders.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SetValue<'a> {
    Absent,
    Bits(BitSet<'a>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BitSet<'a> {
    ty: &'a SetType,
    raw: u64,
    acting: u16,
}

impl<'a> BitSet<'a> {
    pub fn raw(&self) -> u64 {
        self.raw
    }

    /// Whether `choice` is set; `None` if the set has no such choice.
    pub fn get(&self, choice: &str) -> Option<bool> {
        self.ty
            .choices
            .iter()
            .find(|c| c.name == choice)
            .map(|c| self.is_set(c))
    }

    /// Every choice of the schema, in schema order.
    pub fn choices(&self) -> impl Iterator<Item = (&'a Choice, bool)> + '_ {
        self.ty.choices.iter().map(|c| (c, self.is_set(c)))
    }

    /// Whether the raw value carries bits without a choice in the schema.
    pub fn has_unknown_bits(&self) -> bool {
        let known = self.ty.choices.iter().fold(0u64, |k, c| {
            k | 1u64.checked_shl(u32::from(c.bit)).unwrap_or(0)
        });
        self.raw & !known != 0
    }

    fn is_set(&self, c: &Choice) -> bool {
        c.since_version <= self.acting && (self.raw >> c.bit) & 1 == 1
    }
}

/// Callbacks of [`OtfDecoder`], in wire order. Every method has an empty default.
///
/// Sequence of one message: `begin_message`, then for the root block and every group entry:
/// fields (`begin_field`, the value callbacks of its type, `end_field`), then groups
/// (`begin_group`, per entry `begin_group_entry` … `end_group_entry`, `end_group`), then
/// data (`var_data`); finally `end_message`. Inside a field, a composite is
/// `begin_composite`, its members' callbacks, `end_composite`.
pub trait OtfVisitor<'a> {
    fn begin_message(&mut self, _msg: &'a MessageIr, _header: &MessageHeader) {}
    fn end_message(&mut self, _msg: &'a MessageIr, _header: &MessageHeader) {}
    fn begin_field(&mut self, _field: &'a FieldIr) {}
    fn end_field(&mut self, _field: &'a FieldIr) {}
    /// A `<type>`: the field itself or a composite member (`ty.meta.name`).
    fn encoding(&mut self, _ty: &'a EncodedType, _value: Value<'a>) {}
    fn enum_value(&mut self, _ty: &'a EnumType, _value: EnumValue<'a>) {}
    fn bit_set(&mut self, _ty: &'a SetType, _value: SetValue<'a>) {}
    /// `present` is false when the composite is above the acting version: its members are
    /// then all reported absent.
    fn begin_composite(&mut self, _ty: &'a CompositeType, _present: bool) {}
    fn end_composite(&mut self, _ty: &'a CompositeType) {}
    /// `count` is `None` when the group is above the acting version.
    fn begin_group(&mut self, _group: &'a GroupIr, _count: Option<u64>) {}
    fn begin_group_entry(&mut self, _group: &'a GroupIr, _index: u64) {}
    fn end_group_entry(&mut self, _group: &'a GroupIr, _index: u64) {}
    fn end_group(&mut self, _group: &'a GroupIr) {}
    /// `None` when the data element is above the acting version. Characters are not
    /// validated against the declared `characterEncoding`.
    fn var_data(&mut self, _data: &'a DataIr, _value: Option<&'a [u8]>) {}
}

/// Failure of [`OtfDecoder::decode_envelope`]: the message (or frame) and the error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FramedError {
    /// Index of the offending message in the envelope.
    pub envelope_index: u32,
    /// Offset of the offending message (or frame) in the buffer.
    pub message_offset: usize,
    pub error: SbeDecodeError,
}

impl std::fmt::Display for FramedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "message {} at {}: {}",
            self.envelope_index, self.message_offset, self.error
        )
    }
}

impl std::error::Error for FramedError {}

/// Decoder of the messages of one schema. Holds no per-message state: one decoder can serve
/// any number of threads.
#[derive(Clone, Debug)]
pub struct OtfDecoder {
    ir: Arc<SbeIr>,
    newer_version: NewerVersion,
    limits: OtfLimits,
}

impl OtfDecoder {
    pub fn new(ir: Arc<SbeIr>) -> Self {
        OtfDecoder {
            ir,
            newer_version: NewerVersion::default(),
            limits: OtfLimits::default(),
        }
    }

    pub fn with_newer_version(mut self, policy: NewerVersion) -> Self {
        self.newer_version = policy;
        self
    }

    pub fn with_limits(mut self, limits: OtfLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn ir(&self) -> &Arc<SbeIr> {
        &self.ir
    }

    /// Reads and checks the header of `msg`: schema id, template, version.
    pub fn header(&self, msg: &[u8]) -> Result<(MessageHeader, &MessageIr), SbeDecodeError> {
        let ir = &*self.ir;
        let h = MessageHeader::read(&ir.header_layout, ir.byte_order, msg)?;
        if h.schema_id != u64::from(ir.id) {
            return Err(SbeDecodeError::SchemaMismatch { got: h.schema_id });
        }
        let m = u16::try_from(h.template_id)
            .ok()
            .and_then(|t| ir.messages.get(&t))
            .ok_or(SbeDecodeError::UnknownTemplate(h.template_id))?;
        let acting =
            u16::try_from(h.version).map_err(|_| SbeDecodeError::BadVersion { got: h.version })?;
        if acting > ir.version && self.newer_version == NewerVersion::Reject {
            return Err(SbeDecodeError::BadVersion { got: h.version });
        }
        if acting < m.since_version {
            return Err(SbeDecodeError::VersionBelowTemplate {
                version: acting,
                since: m.since_version,
            });
        }
        Ok((h, m))
    }

    /// Decodes one SBE message, which must span `msg` exactly (bytes after the last known
    /// element are accepted only from a newer producer), and reports it to `visitor`.
    pub fn decode<'a, V: OtfVisitor<'a> + ?Sized>(
        &'a self,
        msg: &'a [u8],
        visitor: &mut V,
    ) -> Result<MessageHeader, SbeDecodeError> {
        let (h, m) = self.header(msg)?;
        // Both checked by `header`.
        let acting = h.version as u16;
        let newer = acting > self.ir.version;
        let bl = usize::try_from(h.block_length).map_err(|_| SbeDecodeError::Truncated {
            at: self.ir.header_layout.size as usize,
        })?;
        let mut w = Walk {
            msg,
            order: self.ir.byte_order,
            acting,
            entries: 0,
            max_entries: self.limits.max_group_entries,
            pos: self.ir.header_layout.size as usize,
        };
        visitor.begin_message(m, &h);
        w.block(&m.block, m.since_version, bl, visitor)?;
        if w.pos < msg.len() && !newer {
            return Err(SbeDecodeError::TrailingBytes { at: w.pos });
        }
        visitor.end_message(m, &h);
        Ok(h)
    }

    /// Splits `value` with `envelope` and decodes every message in order. Returns the number
    /// of messages; stops at the first error.
    pub fn decode_envelope<'a, V: OtfVisitor<'a> + ?Sized>(
        &'a self,
        envelope: Envelope,
        value: &'a [u8],
        visitor: &mut V,
    ) -> Result<u32, FramedError> {
        let header_size = self.ir.header_layout.size;
        let multi = envelope.is_multi();
        let mut next_frame = 0usize;
        let mut n = 0u32;
        for item in envelope.split(value, header_size) {
            let (index, msg) = item.map_err(|e| FramedError {
                envelope_index: n,
                message_offset: envelope_position(&e),
                error: SbeDecodeError::Envelope(e),
            })?;
            let base = if multi { next_frame + 2 } else { 0 };
            next_frame = base + msg.len();
            self.decode(msg, visitor).map_err(|error| FramedError {
                envelope_index: index,
                message_offset: base,
                error,
            })?;
            n += 1;
        }
        Ok(n)
    }
}

/// Offset in the buffer of an envelope error.
pub fn envelope_position(e: &EnvelopeError) -> usize {
    match *e {
        EnvelopeError::TruncatedPrefix { at }
        | EnvelopeError::TruncatedMessage { at, .. }
        | EnvelopeError::LengthBelowHeader { at, .. } => at,
        EnvelopeError::Empty | EnvelopeError::TooLong { .. } => 0,
    }
}

struct Walk<'a> {
    msg: &'a [u8],
    order: ByteOrder,
    acting: u16,
    entries: u64,
    max_entries: u64,
    pos: usize,
}

type DResult<T> = Result<T, SbeDecodeError>;

impl<'a> Walk<'a> {
    fn read(&self, buf: &[u8], at: usize, f: SizeField, err_at: usize) -> DResult<u64> {
        self.order
            .read_uint(
                buf,
                at.saturating_add(f.offset as usize),
                f.primitive.size(),
            )
            .ok_or(SbeDecodeError::Truncated { at: err_at })
    }

    /// One block at `self.pos` whose fixed part is `bl` bytes on the wire, then its groups
    /// and data.
    fn block<V: OtfVisitor<'a> + ?Sized>(
        &mut self,
        b: &'a BlockIr,
        parent_since: u16,
        bl: usize,
        v: &mut V,
    ) -> DResult<()> {
        let start = self.pos;
        let end = start
            .checked_add(bl)
            .ok_or(SbeDecodeError::Truncated { at: start })?;
        let blk: &'a [u8] = self
            .msg
            .get(start..end)
            .ok_or(SbeDecodeError::Truncated { at: start })?;
        for f in &b.fields {
            let since = f.since_version.max(parent_since);
            let present = since <= self.acting;
            let gate_end = f.offset.saturating_add(f.encoded_length) as usize;
            if present && f.constant.is_none() && gate_end > blk.len() {
                return Err(SbeDecodeError::ShortBlock {
                    at: start,
                    block_length: blk.len(),
                    needed: gate_end as u32,
                });
            }
            v.begin_field(f);
            match &f.constant {
                Some(k) => self.constant(&f.ty, k, present, v),
                None => self.typed(
                    &f.ty,
                    blk,
                    start,
                    f.offset as usize,
                    f.presence,
                    since,
                    present,
                    v,
                )?,
            }
            v.end_field(f);
        }
        self.pos = end;
        for g in &b.groups {
            let since = g.since_version.max(parent_since);
            if since > self.acting {
                v.begin_group(g, None);
                v.end_group(g);
                continue;
            }
            let at = self.pos;
            let dim_end = at
                .checked_add(g.dimension.encoded_length as usize)
                .ok_or(SbeDecodeError::Truncated { at })?;
            let dim = self
                .msg
                .get(at..dim_end)
                .ok_or(SbeDecodeError::Truncated { at })?;
            let entry_bl = self.read(dim, 0, g.dimension.block_length, at)?;
            let count = self.read(dim, 0, g.dimension.num_in_group, at)?;
            self.pos = dim_end;
            let remaining = (self.msg.len() - dim_end) as u64;
            if count.saturating_mul(entry_bl) > remaining {
                return Err(SbeDecodeError::BadLength { at });
            }
            self.entries = self.entries.saturating_add(count);
            if self.entries > self.max_entries {
                return Err(SbeDecodeError::TooManyEntries { at, count });
            }
            // Bounded by `remaining` above.
            let entry_bl = entry_bl as usize;
            v.begin_group(g, Some(count));
            for i in 0..count {
                v.begin_group_entry(g, i);
                self.block(&g.block, since, entry_bl, v)?;
                v.end_group_entry(g, i);
            }
            v.end_group(g);
        }
        for d in &b.data {
            let since = d.since_version.max(parent_since);
            if since > self.acting {
                v.var_data(d, None);
                continue;
            }
            let at = self.pos;
            let len = self.read(self.msg, at, d.length, at)?;
            let from = at
                .checked_add(d.data_offset as usize)
                .ok_or(SbeDecodeError::Truncated { at })?;
            let bytes: &'a [u8] = usize::try_from(len)
                .ok()
                .and_then(|l| from.checked_add(l))
                .and_then(|to| self.msg.get(from..to))
                .ok_or(SbeDecodeError::Truncated { at })?;
            self.pos = from + bytes.len();
            v.var_data(d, Some(bytes));
        }
        Ok(())
    }

    fn constant<V: OtfVisitor<'a> + ?Sized>(
        &self,
        ty: &'a TypeIr,
        k: &'a ConstValue,
        present: bool,
        v: &mut V,
    ) {
        match (ty, k) {
            (TypeIr::Enum(e), _) if !present => v.enum_value(e, EnumValue::Absent),
            (TypeIr::Enum(e), ConstValue::Enum { value_name, raw }) => v.enum_value(
                e,
                EnumValue::Constant {
                    name: value_name,
                    raw: *raw,
                },
            ),
            (TypeIr::Encoded(t), _) => v.encoding(
                t,
                if present {
                    Value::Constant(k)
                } else {
                    Value::Absent
                },
            ),
            // A constant enum field whose constant is not an enum value, or a constant on
            // another type: the loader never builds one. Reported through the type alone.
            (TypeIr::Enum(e), _) => v.enum_value(e, EnumValue::Absent),
            (TypeIr::Set(s), _) => v.bit_set(s, SetValue::Absent),
            (TypeIr::Composite(c), _) => {
                v.begin_composite(c, false);
                v.end_composite(c);
            }
        }
    }

    /// Value of a non-constant field or composite member at `offset` in `blk`.
    /// `field_since`: version of the enclosing top-level field.
    #[allow(clippy::too_many_arguments)]
    fn typed<V: OtfVisitor<'a> + ?Sized>(
        &self,
        ty: &'a TypeIr,
        blk: &'a [u8],
        base: usize,
        offset: usize,
        presence: Presence,
        field_since: u16,
        present: bool,
        v: &mut V,
    ) -> DResult<()> {
        let truncated = || SbeDecodeError::Truncated { at: base + offset };
        match ty {
            TypeIr::Encoded(t) => {
                if let Some(k) = &t.constant {
                    v.encoding(t, Value::Constant(k));
                    return Ok(());
                }
                if !present {
                    v.encoding(t, Value::Absent);
                    return Ok(());
                }
                let size = t.primitive.size() as usize;
                let len = size.saturating_mul(t.length as usize);
                let bytes: &'a [u8] = offset
                    .checked_add(len)
                    .and_then(|end| blk.get(offset..end))
                    .ok_or_else(truncated)?;
                let null = (presence == Presence::Optional)
                    .then(|| NullCheck::of(t.primitive, t.effective_null()));
                let value = if t.primitive == Primitive::Char {
                    Value::Chars(bytes)
                } else if t.length == 1 {
                    let raw = self
                        .order
                        .read_uint(bytes, 0, t.primitive.size())
                        .ok_or_else(truncated)?;
                    if null.is_some_and(|n| n.matches(t.primitive, raw)) {
                        Value::Null
                    } else {
                        Value::Scalar(t.primitive.from_raw(raw))
                    }
                } else {
                    Value::Array(PrimArray {
                        bytes,
                        primitive: t.primitive,
                        order: self.order,
                        null,
                    })
                };
                v.encoding(t, value);
            }
            TypeIr::Enum(e) => {
                if !present {
                    v.enum_value(e, EnumValue::Absent);
                    return Ok(());
                }
                let raw = self
                    .order
                    .read_uint(blk, offset, e.encoding.size())
                    .ok_or_else(truncated)?;
                let value = if NullCheck::of(e.encoding, e.null_value).matches(e.encoding, raw) {
                    EnumValue::Null
                } else {
                    // A duplicate raw value keeps its last name, as sbe-tool's value map.
                    let name = e
                        .values
                        .iter()
                        .rev()
                        .find(|x| e.encoding.raw_bits(x.value) == raw)
                        .map(|x| x.name.as_str());
                    EnumValue::Value { raw, name }
                };
                v.enum_value(e, value);
            }
            TypeIr::Set(s) => {
                if !present {
                    v.bit_set(s, SetValue::Absent);
                    return Ok(());
                }
                let raw = self
                    .order
                    .read_uint(blk, offset, s.encoding.size())
                    .ok_or_else(truncated)?;
                v.bit_set(
                    s,
                    SetValue::Bits(BitSet {
                        ty: s,
                        raw,
                        acting: self.acting,
                    }),
                );
            }
            TypeIr::Composite(c) => {
                v.begin_composite(c, present);
                for m in &c.members {
                    let own = match &m.ty {
                        TypeIr::Encoded(_) => c.meta.since_version,
                        other => other.meta().since_version,
                    };
                    let member_present = present && field_since.max(own) <= self.acting;
                    self.typed(
                        &m.ty,
                        blk,
                        base,
                        offset.saturating_add(m.offset as usize),
                        m.ty.meta().presence,
                        field_since,
                        member_present,
                        v,
                    )?;
                }
                v.end_composite(c);
            }
        }
        Ok(())
    }
}
