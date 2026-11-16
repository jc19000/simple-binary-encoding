//! IR-driven SBE encoder (feature `encoder`): tests, load generation, fixtures.
//!
//! Deliberately built on the IR alone, so that it stays an independent oracle of the
//! decoders. Not on any hot path: it allocates freely.
//!
//! Versioning: with `acting_version = v`, fields, groups and data whose `sinceVersion > v` are
//! not written and every block length is the one of version `v` (end of the last field
//! present in `v`), as an older producer would do. `extra_*_bytes` appends padding to the
//! blocks, as a newer producer whose additions the schema does not know.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use crate::envelope::{Envelope, EnvelopeError};
use crate::ir::*;
use crate::primitive::{ByteOrder, PrimValue, Primitive};

/// A value to encode. Message, composite and group entries are name → value maps; a
/// missing name means `Null` (absent group or data: empty).
#[derive(Clone, Debug, PartialEq)]
pub enum SbeValue {
    Null,
    Int(i64),
    UInt(u64),
    Float(f64),
    /// `char` field, enum symbolic name, or string `data`.
    Str(String),
    /// Raw bytes of a `char` field or of `data` (no character check: lets tests produce
    /// invalid text).
    Bytes(Vec<u8>),
    /// Raw enum value, known or not.
    EnumRaw(u64),
    /// Set choices by name.
    Set(Vec<String>),
    /// Raw set bits, known or not.
    SetRaw(u64),
    /// Fixed array of a non-`char` primitive (exactly `length` items).
    Array(Vec<SbeValue>),
    Composite(BTreeMap<String, SbeValue>),
    Group(Vec<BTreeMap<String, SbeValue>>),
}

impl SbeValue {
    /// Convenience constructor of a message, composite or group entry.
    pub fn map<const N: usize>(entries: [(&str, SbeValue); N]) -> BTreeMap<String, SbeValue> {
        entries
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct EncodeOptions {
    /// Header `version`; schema version if `None`.
    pub acting_version: Option<u16>,
    /// Zero bytes appended to the root block (unknown newer fields).
    pub extra_root_bytes: u16,
    /// Zero bytes appended to every group entry block.
    pub extra_group_bytes: u16,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SbeEncodeError {
    UnknownTemplate(u16),
    /// The message value is not a `Composite` map.
    NotAMessage,
    UnknownMember(String),
    TypeMismatch {
        path: String,
        expected: &'static str,
    },
    OutOfRange {
        path: String,
    },
    NullOnRequired(String),
    UnknownEnumName {
        path: String,
        name: String,
    },
    UnknownChoice {
        path: String,
        name: String,
    },
    TooLong {
        path: String,
        len: usize,
    },
    TooManyEntries {
        path: String,
        count: usize,
    },
    /// A header or dimension value does not fit its field.
    HeaderOverflow(&'static str),
    Envelope(EnvelopeError),
}

impl fmt::Display for SbeEncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for SbeEncodeError {}

type Result<T> = std::result::Result<T, SbeEncodeError>;

pub struct SbeEncoder {
    ir: Arc<SbeIr>,
}

impl SbeEncoder {
    pub fn new(ir: Arc<SbeIr>) -> Self {
        SbeEncoder { ir }
    }

    pub fn ir(&self) -> &SbeIr {
        &self.ir
    }

    /// Encodes one message (header included) at the schema version.
    pub fn encode(&self, template: u16, v: &SbeValue, out: &mut Vec<u8>) -> Result<()> {
        self.encode_with(template, v, &EncodeOptions::default(), out)
    }

    pub fn encode_with(
        &self,
        template: u16,
        v: &SbeValue,
        opts: &EncodeOptions,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let msg = self
            .ir
            .messages
            .get(&template)
            .ok_or(SbeEncodeError::UnknownTemplate(template))?;
        let SbeValue::Composite(values) = v else {
            return Err(SbeEncodeError::NotAMessage);
        };
        let acting = opts.acting_version.unwrap_or(self.ir.version);
        let w = Writer {
            order: self.ir.byte_order,
            acting,
            full: acting >= self.ir.version,
            opts,
        };
        let block_len = w
            .block_length(&msg.block)
            .saturating_add(u32::from(opts.extra_root_bytes));
        let h = &self.ir.header_layout;
        let mut header = vec![0u8; h.size as usize];
        put_size(
            &mut header,
            h.block_length,
            u64::from(block_len),
            w.order,
            "blockLength",
        )?;
        put_size(
            &mut header,
            h.template_id,
            u64::from(template),
            w.order,
            "templateId",
        )?;
        put_size(
            &mut header,
            h.schema_id,
            u64::from(self.ir.id),
            w.order,
            "schemaId",
        )?;
        put_size(
            &mut header,
            h.version,
            u64::from(acting),
            w.order,
            "version",
        )?;
        out.extend_from_slice(&header);
        w.block(&msg.block, block_len, values, &msg.name, out)
    }

    /// Encodes several messages in `envelope` framing, appended to `out`.
    pub fn encode_envelope(
        &self,
        envelope: Envelope,
        messages: &[(u16, SbeValue)],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let mut buf = Vec::new();
        for (t, v) in messages {
            buf.clear();
            self.encode(*t, v, &mut buf)?;
            envelope
                .write_frame(out, &buf, self.ir.header_layout.size)
                .map_err(SbeEncodeError::Envelope)?;
        }
        Ok(())
    }
}

struct Writer<'a> {
    order: ByteOrder,
    acting: u16,
    full: bool,
    opts: &'a EncodeOptions,
}

impl Writer<'_> {
    /// Block length as written by a producer of the acting version.
    fn block_length(&self, b: &BlockIr) -> u32 {
        if self.full {
            return b.block_length;
        }
        b.fields
            .iter()
            .filter(|f| f.since_version <= self.acting)
            .map(|f| f.offset.saturating_add(f.encoded_length))
            .max()
            .unwrap_or(0)
    }

    fn block(
        &self,
        b: &BlockIr,
        block_len: u32,
        values: &BTreeMap<String, SbeValue>,
        path: &str,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        for k in values.keys() {
            let known = b.fields.iter().any(|f| &f.name == k)
                || b.groups.iter().any(|g| &g.name == k)
                || b.data.iter().any(|d| &d.name == k);
            if !known {
                return Err(SbeEncodeError::UnknownMember(format!("{path}.{k}")));
            }
        }
        let mut block = vec![0u8; block_len as usize];
        for f in &b.fields {
            let end = f.offset.saturating_add(f.encoded_length);
            if f.presence == Presence::Constant || end > block_len {
                continue;
            }
            let fpath = format!("{path}.{}", f.name);
            let v = if f.since_version > self.acting {
                &SbeValue::Null
            } else {
                values.get(&f.name).unwrap_or(&SbeValue::Null)
            };
            let presence = if f.since_version > self.acting {
                Presence::Optional
            } else {
                f.presence
            };
            self.value(
                &mut block,
                f.offset as usize,
                &f.ty,
                presence,
                v,
                &fpath,
                f.since_version,
            )?;
        }
        out.extend_from_slice(&block);
        for g in &b.groups {
            if g.since_version > self.acting {
                continue;
            }
            let gpath = format!("{path}.{}", g.name);
            let entries: &[BTreeMap<String, SbeValue>] = match values.get(&g.name) {
                None | Some(SbeValue::Null) => &[],
                Some(SbeValue::Group(e)) => e,
                Some(_) => return Err(mismatch(&gpath, "Group")),
            };
            let entry_len = self
                .block_length(&g.block)
                .saturating_add(u32::from(self.opts.extra_group_bytes));
            let d = &g.dimension;
            let mut dim = vec![0u8; d.encoded_length as usize];
            put_size(
                &mut dim,
                d.block_length,
                u64::from(entry_len),
                self.order,
                "group blockLength",
            )?;
            if entries.len() as u64 > d.num_in_group.primitive.mask() {
                return Err(SbeEncodeError::TooManyEntries {
                    path: gpath,
                    count: entries.len(),
                });
            }
            put_size(
                &mut dim,
                d.num_in_group,
                entries.len() as u64,
                self.order,
                "numInGroup",
            )?;
            out.extend_from_slice(&dim);
            for e in entries {
                self.block(&g.block, entry_len, e, &gpath, out)?;
            }
        }
        for d in &b.data {
            if d.since_version > self.acting {
                continue;
            }
            let dpath = format!("{path}.{}", d.name);
            let bytes: &[u8] = match values.get(&d.name) {
                None | Some(SbeValue::Null) => &[],
                Some(SbeValue::Str(s)) => {
                    if !s.is_ascii()
                        && d.character_encoding
                            .as_deref()
                            .is_some_and(is_ascii_encoding)
                    {
                        return Err(mismatch(&dpath, "ASCII string"));
                    }
                    s.as_bytes()
                }
                Some(SbeValue::Bytes(b)) => b,
                Some(_) => return Err(mismatch(&dpath, "Str or Bytes")),
            };
            let len = bytes.len() as u64;
            if len > d.length.primitive.mask() || d.max_length.is_some_and(|m| len > m) {
                return Err(SbeEncodeError::TooLong {
                    path: dpath,
                    len: bytes.len(),
                });
            }
            let mut head = vec![0u8; d.data_offset as usize];
            put_raw(
                &mut head,
                d.length.offset as usize,
                len,
                d.length.primitive.size(),
                self.order,
            );
            out.extend_from_slice(&head);
            out.extend_from_slice(bytes);
        }
        Ok(())
    }

    /// `field_since`: version of the enclosing top-level field (composite member rule).
    #[allow(clippy::too_many_arguments)]
    fn value(
        &self,
        buf: &mut [u8],
        at: usize,
        ty: &TypeIr,
        presence: Presence,
        v: &SbeValue,
        path: &str,
        field_since: u16,
    ) -> Result<()> {
        match ty {
            TypeIr::Encoded(t) => {
                if t.constant.is_some() {
                    return Ok(());
                }
                if t.primitive == Primitive::Char {
                    return self.chars(buf, at, t, presence, v, path);
                }
                if t.length == 1 {
                    let raw = match v {
                        SbeValue::Null => null_raw(t, presence, path)?,
                        v => scalar_raw(t.primitive, v, path)?,
                    };
                    put_raw(buf, at, raw, t.primitive.size(), self.order);
                    return Ok(());
                }
                let size = t.primitive.size() as usize;
                match v {
                    SbeValue::Null => {
                        let raw = null_raw(t, presence, path)?;
                        for i in 0..t.length as usize {
                            put_raw(buf, at + i * size, raw, t.primitive.size(), self.order);
                        }
                    }
                    SbeValue::Array(items) => {
                        if items.len() != t.length as usize {
                            return Err(SbeEncodeError::TooLong {
                                path: path.to_owned(),
                                len: items.len(),
                            });
                        }
                        for (i, item) in items.iter().enumerate() {
                            let raw = match item {
                                SbeValue::Null => null_raw(t, presence, path)?,
                                v => scalar_raw(t.primitive, v, path)?,
                            };
                            put_raw(buf, at + i * size, raw, t.primitive.size(), self.order);
                        }
                    }
                    _ => return Err(mismatch(path, "Array")),
                }
                Ok(())
            }
            TypeIr::Enum(e) => {
                let raw = match v {
                    // Any enum may carry its nullValue (sbe-tool `NULL_VAL`).
                    SbeValue::Null => e.encoding.raw_bits(e.null_value),
                    SbeValue::Str(name) => e
                        .values
                        .iter()
                        .find(|x| &x.name == name)
                        .map(|x| e.encoding.raw_bits(x.value))
                        .ok_or_else(|| SbeEncodeError::UnknownEnumName {
                            path: path.to_owned(),
                            name: name.clone(),
                        })?,
                    SbeValue::EnumRaw(r) if *r <= e.encoding.mask() => *r,
                    SbeValue::EnumRaw(_) => return Err(out_of_range(path)),
                    _ => return Err(mismatch(path, "Str or EnumRaw")),
                };
                put_raw(buf, at, raw, e.encoding.size(), self.order);
                Ok(())
            }
            TypeIr::Set(s) => {
                let raw = match v {
                    SbeValue::Null => 0,
                    SbeValue::SetRaw(r) if *r <= s.encoding.mask() => *r,
                    SbeValue::SetRaw(_) => return Err(out_of_range(path)),
                    SbeValue::Set(names) => {
                        let mut bits = 0u64;
                        for n in names {
                            let c = s.choices.iter().find(|c| &c.name == n).ok_or_else(|| {
                                SbeEncodeError::UnknownChoice {
                                    path: path.to_owned(),
                                    name: n.clone(),
                                }
                            })?;
                            // A choice newer than the acting version is not written.
                            if c.since_version <= self.acting {
                                bits |= 1 << c.bit;
                            }
                        }
                        bits
                    }
                    _ => return Err(mismatch(path, "Set or SetRaw")),
                };
                put_raw(buf, at, raw, s.encoding.size(), self.order);
                Ok(())
            }
            TypeIr::Composite(c) => {
                let empty = BTreeMap::new();
                let members = match v {
                    SbeValue::Null => &empty,
                    SbeValue::Composite(m) => m,
                    _ => return Err(mismatch(path, "Composite")),
                };
                for k in members.keys() {
                    if c.member(k).is_none() {
                        return Err(SbeEncodeError::UnknownMember(format!("{path}.{k}")));
                    }
                }
                for m in &c.members {
                    let name = &m.ty.meta().name;
                    // sbe-tool member version rule (see `plan::FieldOp::since_version`).
                    let own = match &m.ty {
                        TypeIr::Encoded(_) => c.meta.since_version,
                        other => other.meta().since_version,
                    };
                    let absent = field_since.max(own) > self.acting;
                    let mv = if absent {
                        &SbeValue::Null
                    } else {
                        members.get(name).unwrap_or(&SbeValue::Null)
                    };
                    // A null composite (version-gated field) or an absent member is null.
                    let mp = if absent
                        || (matches!(v, SbeValue::Null) && presence == Presence::Optional)
                    {
                        Presence::Optional
                    } else {
                        m.ty.meta().presence
                    };
                    self.value(
                        buf,
                        at + m.offset as usize,
                        &m.ty,
                        mp,
                        mv,
                        &format!("{path}.{name}"),
                        field_since,
                    )?;
                }
                Ok(())
            }
        }
    }

    fn chars(
        &self,
        buf: &mut [u8],
        at: usize,
        t: &EncodedType,
        presence: Presence,
        v: &SbeValue,
        path: &str,
    ) -> Result<()> {
        let bytes: &[u8] = match v {
            SbeValue::Null if presence == Presence::Optional => &[],
            SbeValue::Null => return Err(SbeEncodeError::NullOnRequired(path.to_owned())),
            SbeValue::Str(s) => {
                let ascii = t
                    .character_encoding
                    .as_deref()
                    .is_none_or(is_ascii_encoding);
                if ascii && !s.is_ascii() {
                    return Err(mismatch(path, "ASCII string"));
                }
                s.as_bytes()
            }
            SbeValue::Bytes(b) => b,
            _ => return Err(mismatch(path, "Str or Bytes")),
        };
        if bytes.len() > t.length as usize {
            return Err(SbeEncodeError::TooLong {
                path: path.to_owned(),
                len: bytes.len(),
            });
        }
        let dst = buf
            .get_mut(at..at + bytes.len())
            .ok_or_else(|| out_of_range(path))?;
        dst.copy_from_slice(bytes);
        Ok(())
    }
}

fn is_ascii_encoding(e: &str) -> bool {
    e.to_ascii_uppercase().contains("ASCII")
}

fn null_raw(t: &EncodedType, presence: Presence, path: &str) -> Result<u64> {
    if presence != Presence::Optional {
        return Err(SbeEncodeError::NullOnRequired(path.to_owned()));
    }
    Ok(t.primitive.raw_bits(t.effective_null()))
}

fn scalar_raw(p: Primitive, v: &SbeValue, path: &str) -> Result<u64> {
    let pv = match (*v).clone() {
        SbeValue::Int(i) => PrimValue::Int(i),
        SbeValue::UInt(u) => PrimValue::UInt(u),
        SbeValue::Float(f) => PrimValue::Float(f),
        _ => return Err(mismatch(path, "Int, UInt or Float")),
    };
    let fits = match (p, pv) {
        (p, PrimValue::Float(_)) => p.is_float(),
        (p, _) if p.is_float() => true,
        (p, PrimValue::Int(i)) if p.is_signed_int() => {
            p.from_raw(p.raw_bits(pv)) == PrimValue::Int(i)
        }
        (p, PrimValue::UInt(u)) if p.is_signed_int() => i64::try_from(u)
            .is_ok_and(|i| p.from_raw(p.raw_bits(PrimValue::Int(i))) == PrimValue::Int(i)),
        (p, PrimValue::Int(i)) => i >= 0 && (i as u64) <= p.mask(),
        (p, PrimValue::UInt(u)) => u <= p.mask(),
    };
    if !fits {
        return Err(out_of_range(path));
    }
    Ok(match (p, pv) {
        (Primitive::Float | Primitive::Double, PrimValue::Int(i)) => {
            p.raw_bits(PrimValue::Float(i as f64))
        }
        (Primitive::Float | Primitive::Double, PrimValue::UInt(u)) => {
            p.raw_bits(PrimValue::Float(u as f64))
        }
        (p, PrimValue::UInt(u)) if p.is_signed_int() => p.raw_bits(PrimValue::Int(u as i64)),
        _ => p.raw_bits(pv),
    })
}

fn put_raw(buf: &mut [u8], at: usize, raw: u64, size: u32, order: ByteOrder) {
    let mut tmp = Vec::with_capacity(8);
    order.write_uint(&mut tmp, raw, size);
    if let Some(dst) = buf.get_mut(at..at + tmp.len()) {
        dst.copy_from_slice(&tmp);
    }
}

fn put_size(
    buf: &mut [u8],
    f: SizeField,
    v: u64,
    order: ByteOrder,
    what: &'static str,
) -> Result<()> {
    if v > f.primitive.mask() {
        return Err(SbeEncodeError::HeaderOverflow(what));
    }
    put_raw(buf, f.offset as usize, v, f.primitive.size(), order);
    Ok(())
}

fn mismatch(path: &str, expected: &'static str) -> SbeEncodeError {
    SbeEncodeError::TypeMismatch {
        path: path.to_owned(),
        expected,
    }
}

fn out_of_range(path: &str) -> SbeEncodeError {
    SbeEncodeError::OutOfRange {
        path: path.to_owned(),
    }
}
