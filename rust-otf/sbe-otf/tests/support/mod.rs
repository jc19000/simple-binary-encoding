//! Shared test support of the workspace (also included by `sbe-arrow`'s tests):
//! - schema loading: workspace schemas under `schemas/`, sbe-tool's own test schemas under
//!   `sbe-tool/src/test/resources/` of this repository (`sbe-tool/...` paths);
//! - canonical JSON of a decoded message, the format of the golden fixtures (see
//!   `golden/README.md`): built by an [`OtfJson`] visitor, and expected from an encoder
//!   input, computed from the IR only;
//! - golden fixtures produced by sbe-tool's Java `OtfMessageDecoder`;
//! - a seeded generator of valid encoder inputs for any schema.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use sbe_otf::ir::{
    BlockIr, CompositeType, ConstValue, DataIr, EncodedType, EnumType, FieldIr, GroupIr, MessageIr,
    Presence, SetType, TypeIr,
};
use sbe_otf::otf::{EnumValue, MessageHeader, OtfVisitor, SetValue, Value as OtfValue, trim_nul};
use sbe_otf::{PrimValue, Primitive, SbeIr, SbeValue};
use serde_json::{Map, Value};

/// Root of the `rust-otf` workspace.
pub fn workspace_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

/// sbe-tool's test schemas, referenced in place rather than copied.
pub fn sbe_tool_resources() -> PathBuf {
    workspace_dir()
        .join("..")
        .join("sbe-tool")
        .join("src")
        .join("test")
        .join("resources")
}

pub fn schema_dir() -> PathBuf {
    workspace_dir().join("schemas")
}

/// `sbe-tool/<file>` is a schema of sbe-tool's test resources, anything else a workspace
/// schema.
pub fn schema_path(rel: &str) -> PathBuf {
    match rel.strip_prefix("sbe-tool/") {
        Some(file) => sbe_tool_resources().join(file),
        None => schema_dir().join(rel),
    }
}

pub fn schema_xml(rel: &str) -> String {
    std::fs::read_to_string(schema_path(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

pub fn load(rel: &str) -> SbeIr {
    SbeIr::from_xml(&schema_xml(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

/// The schemas every round trip runs on: sbe-tool's examples and the workspace corpus.
pub const CORPUS: [&str; 9] = [
    "sbe-tool/example-schema.xml",
    "sbe-tool/example-extension-schema.xml",
    "sbe-tool/example-extension-schema-custom-header.xml",
    "sbe-tool/example-bigendian-test-schema.xml",
    "market_feed_v1.xml",
    "market_feed_v2.xml",
    "types_showcase.xml",
    "nested_groups_vardata.xml",
    "custom_header_bigendian.xml",
];

/// Deterministic generator (SplitMix64).
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }

    pub fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    /// Uniform in `[lo, hi]`, boundaries favoured.
    pub fn in_range(&mut self, lo: i128, hi: i128) -> i128 {
        match self.below(8) {
            0 => lo,
            1 => hi,
            _ => {
                let span = (hi - lo) as u128 + 1;
                let r = (u128::from(self.next()) << 64 | u128::from(self.next())) % span;
                lo + r as i128
            }
        }
    }
}

// ---------- canonical JSON helpers ----------

pub fn unhex(s: &str) -> Result<Vec<u8>, String> {
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    if !s.len().is_multiple_of(2) {
        return Err("odd hex length".into());
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|e| e.to_string()))
        .collect()
}

/// `expected` matches `actual` (canonical JSON); floats are compared at single precision
/// when the decoded value is a `float` (exactly representable as f32).
pub fn json_matches(expected: &Value, actual: &Value, path: &str) -> Result<(), String> {
    let fail = || Err(format!("{path}: expected {expected}, decoded {actual}"));
    match (expected, actual) {
        (Value::Object(e), Value::Object(a)) => {
            for k in e.keys().chain(a.keys()) {
                if !e.contains_key(k) || !a.contains_key(k) {
                    return Err(format!("{path}.{k}: present on one side only"));
                }
            }
            for (k, ev) in e {
                json_matches(ev, &a[k], &format!("{path}.{k}"))?;
            }
            Ok(())
        }
        (Value::Array(e), Value::Array(a)) => {
            if e.len() != a.len() {
                return fail();
            }
            for (i, (ev, av)) in e.iter().zip(a).enumerate() {
                json_matches(ev, av, &format!("{path}[{i}]"))?;
            }
            Ok(())
        }
        (Value::Number(e), Value::Number(a)) => {
            if e == a {
                return Ok(());
            }
            match (e.as_f64(), a.as_f64()) {
                (Some(x), Some(y)) if (e.is_f64() || a.is_f64()) && x == y => Ok(()),
                (Some(x), Some(y)) if f64::from(y as f32) == y && (x as f32) == (y as f32) => {
                    Ok(())
                }
                _ => fail(),
            }
        }
        (e, a) if e == a => Ok(()),
        _ => fail(),
    }
}

pub fn float_json(f: f64) -> Value {
    if f.is_nan() {
        Value::String("NaN".into())
    } else if f.is_infinite() {
        Value::String(if f > 0.0 { "Infinity" } else { "-Infinity" }.into())
    } else {
        serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number)
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

// ---------- canonical JSON of a message, from the on-the-fly decoder ----------

/// Canonical JSON of a raw value of `p`: integers as numbers except `uint64` as a decimal
/// string, floats as numbers or `"NaN"`, `"Infinity"`, `"-Infinity"`.
pub fn prim_json(p: Primitive, v: PrimValue) -> Value {
    match v {
        PrimValue::Int(i) => i.into(),
        PrimValue::UInt(u) if p == Primitive::Uint64 => Value::String(u.to_string()),
        PrimValue::UInt(u) => u.into(),
        PrimValue::Float(f) => float_json(f),
    }
}

enum Frame {
    Object(Map<String, Value>),
    /// A group: its entries, and whether its entries have no member.
    Group(Vec<Value>, bool),
    /// A composite, and whether it is present at the acting version.
    Composite(Map<String, Value>, bool),
}

/// [`OtfVisitor`] building one canonical JSON row per message (see `golden/README.md`).
#[derive(Default)]
pub struct OtfJson {
    pub rows: Vec<Value>,
    stack: Vec<(String, Frame)>,
    /// Presence of the current top-level field.
    field: Option<(String, Presence)>,
}

impl OtfJson {
    fn put(&mut self, name: &str, v: Value) {
        match self.stack.last_mut() {
            Some((_, Frame::Object(m) | Frame::Composite(m, _))) => {
                m.insert(name.to_owned(), v);
            }
            Some((_, Frame::Group(..))) | None => panic!("value {name} outside an object"),
        }
    }

    /// Key of a value: the field name at field level, the member name inside a composite.
    fn key(&self, ty_name: &str) -> String {
        match (self.stack.last(), &self.field) {
            (Some((_, Frame::Composite(..))), _) => ty_name.to_owned(),
            (_, Some((f, _))) => f.clone(),
            _ => ty_name.to_owned(),
        }
    }

    fn presence(&self, own: Presence) -> Presence {
        match (self.stack.last(), &self.field) {
            (Some((_, Frame::Composite(..))), _) => own,
            (_, Some((_, p))) => *p,
            _ => own,
        }
    }
}

fn const_value(k: &ConstValue, p: Primitive) -> Value {
    match k {
        ConstValue::Prim(v) => prim_json(p, p.from_raw(p.raw_bits(*v))),
        ConstValue::Chars(b) => Value::String(String::from_utf8_lossy(b).into_owned()),
        ConstValue::Enum { value_name, .. } => Value::String(value_name.clone()),
    }
}

impl<'a> OtfVisitor<'a> for OtfJson {
    fn begin_message(&mut self, _msg: &'a MessageIr, h: &MessageHeader) {
        let mut m = Map::new();
        m.insert("_sbe_template_id".into(), h.template_id.into());
        m.insert("_sbe_schema_version".into(), h.version.into());
        m.insert("_sbe_block_length".into(), h.block_length.into());
        self.stack.push((String::new(), Frame::Object(m)));
    }

    fn end_message(&mut self, _msg: &'a MessageIr, _h: &MessageHeader) {
        if let Some((_, Frame::Object(m))) = self.stack.pop() {
            self.rows.push(Value::Object(m));
        }
    }

    fn begin_field(&mut self, f: &'a FieldIr) {
        self.field = Some((f.name.clone(), f.presence));
    }

    fn end_field(&mut self, _f: &'a FieldIr) {
        self.field = None;
    }

    fn encoding(&mut self, ty: &'a EncodedType, value: OtfValue<'a>) {
        let key = self.key(&ty.meta.name);
        let optional = self.presence(ty.meta.presence) == Presence::Optional;
        let v = match value {
            OtfValue::Absent | OtfValue::Null => Value::Null,
            OtfValue::Constant(k) => const_value(k, ty.primitive),
            OtfValue::Scalar(p) => prim_json(ty.primitive, p),
            OtfValue::Chars(b) => {
                let s = trim_nul(b);
                let null_char = ty.null_value.map(|n| ty.primitive.raw_bits(n));
                let first = u64::from(b.first().copied().unwrap_or(0));
                if optional && (s.is_empty() || (ty.length == 1 && null_char == Some(first))) {
                    Value::Null
                } else {
                    Value::String(String::from_utf8_lossy(s).into_owned())
                }
            }
            OtfValue::Array(a) => Value::Array(
                a.iter()
                    .map(|x| x.map_or(Value::Null, |p| prim_json(a.primitive(), p)))
                    .collect(),
            ),
        };
        self.put(&key, v);
    }

    fn enum_value(&mut self, ty: &'a EnumType, value: EnumValue<'a>) {
        let key = self.key(&ty.meta.name);
        let v = match value {
            EnumValue::Absent | EnumValue::Null => Value::Null,
            EnumValue::Constant { name, .. } => Value::String(name.to_owned()),
            EnumValue::Value { name: Some(n), .. } => Value::String(n.to_owned()),
            EnumValue::Value { raw, name: None } => {
                Value::String(match ty.encoding.from_raw(raw) {
                    PrimValue::Int(i) => i.to_string(),
                    PrimValue::UInt(u) => u.to_string(),
                    PrimValue::Float(f) => f.to_string(),
                })
            }
        };
        self.put(&key, v);
    }

    fn bit_set(&mut self, ty: &'a SetType, value: SetValue<'a>) {
        let key = self.key(&ty.meta.name);
        let v = match value {
            SetValue::Absent => Value::Null,
            SetValue::Bits(b) => Value::Object(
                b.choices()
                    .map(|(c, on)| (c.name.clone(), Value::Bool(on)))
                    .collect(),
            ),
        };
        self.put(&key, v);
    }

    fn begin_composite(&mut self, ty: &'a CompositeType, present: bool) {
        let key = self.key(&ty.meta.name);
        self.stack
            .push((key, Frame::Composite(Map::new(), present)));
    }

    fn end_composite(&mut self, _ty: &'a CompositeType) {
        if let Some((key, Frame::Composite(m, present))) = self.stack.pop() {
            // A composite above the acting version is null as a whole.
            let v = if present {
                Value::Object(m)
            } else {
                Value::Null
            };
            self.put(&key, v);
        }
    }

    fn begin_group(&mut self, g: &'a GroupIr, count: Option<u64>) {
        if count.is_none() {
            self.put(&g.name, Value::Null);
            return;
        }
        let empty =
            g.block.fields.is_empty() && g.block.groups.is_empty() && g.block.data.is_empty();
        self.stack
            .push((g.name.clone(), Frame::Group(Vec::new(), empty)));
    }

    fn begin_group_entry(&mut self, _g: &'a GroupIr, index: u64) {
        let mut m = Map::new();
        if let Some((_, Frame::Group(_, true))) = self.stack.last() {
            m.insert("_sbe_entry".into(), index.into());
        }
        self.stack.push((String::new(), Frame::Object(m)));
    }

    fn end_group_entry(&mut self, _g: &'a GroupIr, _index: u64) {
        if let Some((_, Frame::Object(m))) = self.stack.pop() {
            if let Some((_, Frame::Group(entries, _))) = self.stack.last_mut() {
                entries.push(Value::Object(m));
            }
        }
    }

    fn end_group(&mut self, g: &'a GroupIr) {
        if matches!(self.stack.last(), Some((k, Frame::Group(..))) if *k == g.name) {
            if let Some((key, Frame::Group(entries, _))) = self.stack.pop() {
                self.put(&key, Value::Array(entries));
            }
        }
    }

    fn var_data(&mut self, d: &'a DataIr, value: Option<&'a [u8]>) {
        let v = match value {
            None => Value::Null,
            Some(b) if d.character_encoding.is_some() => {
                Value::String(String::from_utf8_lossy(b).into_owned())
            }
            Some(b) => Value::String(hex(b)),
        };
        self.put(&d.name, v);
    }
}

// ---------- expected JSON (IR-driven) ----------

fn prim_value(v: &SbeValue) -> Option<PrimValue> {
    match v {
        SbeValue::Int(i) => Some(PrimValue::Int(*i)),
        SbeValue::UInt(u) => Some(PrimValue::UInt(*u)),
        SbeValue::Float(f) => Some(PrimValue::Float(*f)),
        _ => None,
    }
}

/// Canonical JSON of a raw wire value of `p`.
fn raw_json(p: Primitive, raw: u64) -> Value {
    match p.from_raw(raw) {
        PrimValue::Int(i) => i.into(),
        PrimValue::UInt(u) if p == Primitive::Uint64 => Value::String(u.to_string()),
        PrimValue::UInt(u) => u.into(),
        PrimValue::Float(f) => float_json(f),
    }
}

fn scalar(t: &EncodedType, optional: bool, v: &SbeValue) -> Value {
    let Some(pv) = prim_value(v) else {
        return Value::Null;
    };
    let pv = match (t.primitive.is_float(), pv) {
        (true, PrimValue::Int(i)) => PrimValue::Float(i as f64),
        (true, PrimValue::UInt(u)) => PrimValue::Float(u as f64),
        (false, PrimValue::UInt(u)) if t.primitive.is_signed_int() => PrimValue::Int(u as i64),
        (_, pv) => pv,
    };
    let raw = t.primitive.raw_bits(pv);
    if optional {
        let null = t.effective_null();
        let is_null = match null {
            PrimValue::Float(f) if f.is_nan() => match t.primitive {
                Primitive::Float => f32::from_bits(raw as u32).is_nan(),
                _ => f64::from_bits(raw).is_nan(),
            },
            n => raw == t.primitive.raw_bits(n),
        };
        if is_null {
            return Value::Null;
        }
    }
    raw_json(t.primitive, raw)
}

fn const_json(k: &ConstValue, p: Primitive) -> Value {
    match k {
        ConstValue::Prim(v) => raw_json(p, p.raw_bits(*v)),
        ConstValue::Chars(b) => Value::String(String::from_utf8_lossy(b).into_owned()),
        ConstValue::Enum { value_name, .. } => Value::String(value_name.clone()),
    }
}

fn chars(t: &EncodedType, optional: bool, v: &SbeValue) -> Value {
    let bytes: &[u8] = match v {
        SbeValue::Str(s) => s.as_bytes(),
        SbeValue::Bytes(b) => b,
        _ => &[],
    };
    let cut = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    let s = &bytes[..cut];
    let null_char = t.null_value.map(|n| t.primitive.raw_bits(n));
    if optional
        && (s.is_empty()
            || (t.length == 1 && null_char == Some(u64::from(bytes.first().copied().unwrap_or(0)))))
    {
        return Value::Null;
    }
    Value::String(String::from_utf8_lossy(s).into_owned())
}

/// Expected JSON of `ty` holding `v` (the field is present at the acting version).
fn typed(ty: &TypeIr, presence: Presence, v: &SbeValue, acting: u16, field_since: u16) -> Value {
    let optional = presence == Presence::Optional;
    match ty {
        TypeIr::Encoded(t) => {
            if let Some(k) = &t.constant {
                return const_json(k, t.primitive);
            }
            if t.primitive == Primitive::Char {
                return chars(t, optional, v);
            }
            if t.length == 1 {
                return scalar(t, optional, v);
            }
            match v {
                SbeValue::Array(items) => {
                    Value::Array(items.iter().map(|x| scalar(t, optional, x)).collect())
                }
                _ => Value::Array((0..t.length).map(|_| Value::Null).collect()),
            }
        }
        TypeIr::Enum(e) => {
            let raw = match v {
                SbeValue::Str(name) => e
                    .values
                    .iter()
                    .find(|x| &x.name == name)
                    .map(|x| e.encoding.raw_bits(x.value)),
                SbeValue::EnumRaw(r) => Some(*r),
                _ => None,
            };
            let Some(raw) = raw else {
                return Value::Null;
            };
            if raw == e.encoding.raw_bits(e.null_value) {
                return Value::Null;
            }
            // The last name of a duplicated raw value wins (sbe-tool value map).
            match e
                .values
                .iter()
                .rev()
                .find(|x| e.encoding.raw_bits(x.value) == raw)
            {
                Some(x) => Value::String(x.name.clone()),
                None => Value::String(match e.encoding.from_raw(raw) {
                    PrimValue::Int(i) => i.to_string(),
                    PrimValue::UInt(u) => u.to_string(),
                    PrimValue::Float(f) => f.to_string(),
                }),
            }
        }
        TypeIr::Set(s) => {
            let raw = match v {
                SbeValue::SetRaw(r) => *r,
                SbeValue::Set(names) => names
                    .iter()
                    .filter_map(|n| s.choices.iter().find(|c| &c.name == n))
                    .filter(|c| c.since_version <= acting)
                    .fold(0, |a, c| a | 1u64 << c.bit),
                _ => 0,
            };
            let mut m = Map::new();
            for c in &s.choices {
                let on = c.since_version <= acting && (raw >> c.bit) & 1 == 1;
                m.insert(c.name.clone(), on.into());
            }
            Value::Object(m)
        }
        TypeIr::Composite(c) => {
            let empty = BTreeMap::new();
            let members = match v {
                SbeValue::Composite(m) => m,
                _ => &empty,
            };
            let mut m = Map::new();
            for mem in &c.members {
                let mt = &mem.ty;
                let own = match mt {
                    TypeIr::Encoded(_) => c.meta.since_version,
                    other => other.meta().since_version,
                };
                let name = mt.meta().name.clone();
                let value =
                    if field_since.max(own) > acting && mt.meta().presence != Presence::Constant {
                        Value::Null
                    } else {
                        let mv = members.get(&name).unwrap_or(&SbeValue::Null);
                        let mp = if matches!(v, SbeValue::Null) && optional {
                            Presence::Optional
                        } else {
                            mt.meta().presence
                        };
                        typed(mt, mp, mv, acting, field_since)
                    };
                m.insert(name, value);
            }
            Value::Object(m)
        }
    }
}

/// Null JSON of a version-gated column.
fn gated_null(_ty: &TypeIr) -> Value {
    Value::Null
}

/// Expected JSON of a block (fields, groups, data) under `acting`.
pub fn expect_block(
    b: &BlockIr,
    vals: &BTreeMap<String, SbeValue>,
    acting: u16,
    parent_since: u16,
    out: &mut Map<String, Value>,
) {
    for f in &b.fields {
        let since = f.since_version.max(parent_since);
        let v = vals.get(&f.name).unwrap_or(&SbeValue::Null);
        let j = if since > acting {
            gated_null(&f.ty)
        } else if let Some(k) = &f.constant {
            let p = match &f.ty {
                TypeIr::Encoded(t) => t.primitive,
                TypeIr::Enum(e) => e.encoding,
                _ => Primitive::Uint8,
            };
            const_json(k, p)
        } else {
            typed(&f.ty, f.presence, v, acting, since)
        };
        out.insert(f.name.clone(), j);
    }
    for g in &b.groups {
        let since = g.since_version.max(parent_since);
        let j = if since > acting {
            Value::Null
        } else {
            let entries: &[BTreeMap<String, SbeValue>] = match vals.get(&g.name) {
                Some(SbeValue::Group(e)) => e,
                _ => &[],
            };
            let empty =
                g.block.fields.is_empty() && g.block.groups.is_empty() && g.block.data.is_empty();
            Value::Array(
                entries
                    .iter()
                    .enumerate()
                    .map(|(i, e)| {
                        let mut m = Map::new();
                        if empty {
                            m.insert("_sbe_entry".into(), (i as i64).into());
                        }
                        expect_block(&g.block, e, acting, since, &mut m);
                        Value::Object(m)
                    })
                    .collect(),
            )
        };
        out.insert(g.name.clone(), j);
    }
    for d in &b.data {
        let since = d.since_version.max(parent_since);
        let j = if since > acting {
            Value::Null
        } else {
            let bytes: &[u8] = match vals.get(&d.name) {
                Some(SbeValue::Str(s)) => s.as_bytes(),
                Some(SbeValue::Bytes(b)) => b,
                _ => &[],
            };
            if d.character_encoding.is_some() {
                Value::String(String::from_utf8_lossy(bytes).into_owned())
            } else {
                Value::String(hex(bytes))
            }
        };
        out.insert(d.name.clone(), j);
    }
}

/// Expected row of `template` decoded with `ir` from a message encoded at `acting` with
/// root `blockLength` `block_length`.
pub fn expect_row(
    ir: &SbeIr,
    template: u16,
    v: &SbeValue,
    acting: u16,
    block_length: u64,
) -> Value {
    let msg = &ir.messages[&template];
    let SbeValue::Composite(vals) = v else {
        panic!("not a message")
    };
    let mut m = Map::new();
    m.insert("_sbe_template_id".into(), i64::from(template).into());
    m.insert("_sbe_schema_version".into(), i64::from(acting).into());
    m.insert("_sbe_block_length".into(), block_length.into());
    expect_block(&msg.block, vals, acting, msg.since_version, &mut m);
    Value::Object(m)
}

// ---------- random encoder inputs ----------

fn bounds(t: &EncodedType) -> (PrimValue, PrimValue) {
    (
        t.min_value.unwrap_or_else(|| t.primitive.default_min()),
        t.max_value.unwrap_or_else(|| t.primitive.default_max()),
    )
}

fn gen_scalar(t: &EncodedType, optional: bool, rng: &mut Rng) -> SbeValue {
    if optional && rng.chance(15) {
        return SbeValue::Null;
    }
    let (lo, hi) = bounds(t);
    if t.primitive.is_float() {
        let f = match rng.below(6) {
            0 => 0.0,
            1 => -1.5,
            _ => (rng.next() as i64 as f64) / 1e9,
        };
        let f = if t.primitive == Primitive::Float {
            f64::from(f as f32)
        } else {
            f
        };
        return SbeValue::Float(f);
    }
    let (Some(lo), Some(hi)) = (lo.as_i128(), hi.as_i128()) else {
        return SbeValue::UInt(0);
    };
    let (lo, hi) = if lo <= hi { (lo, hi) } else { (hi, lo) };
    let v = rng.in_range(lo, hi);
    if t.primitive.is_signed_int() {
        SbeValue::Int(v as i64)
    } else {
        SbeValue::UInt(v as u64)
    }
}

fn gen_text(rng: &mut Rng, max: usize, utf8: bool) -> String {
    let n = rng.below(max as u64 + 1) as usize;
    let mut s = String::new();
    while s.len() < n {
        let c = if utf8 && rng.chance(10) && s.len() + 2 <= n {
            'é'
        } else {
            (b' ' + rng.below(95) as u8) as char
        };
        s.push(c);
    }
    s
}

fn is_utf8(enc: Option<&str>) -> bool {
    enc.is_some_and(|e| e.to_ascii_uppercase().replace('_', "-").contains("UTF"))
}

pub fn gen_type(ty: &TypeIr, presence: Presence, rng: &mut Rng) -> SbeValue {
    let optional = presence == Presence::Optional;
    match ty {
        TypeIr::Encoded(t) => {
            if t.primitive == Primitive::Char {
                if optional && rng.chance(15) {
                    return SbeValue::Null;
                }
                return SbeValue::Str(gen_text(
                    rng,
                    t.length as usize,
                    is_utf8(t.character_encoding.as_deref()),
                ));
            }
            if t.length == 1 {
                return gen_scalar(t, optional, rng);
            }
            SbeValue::Array(
                (0..t.length)
                    .map(|_| gen_scalar(t, optional, rng))
                    .collect(),
            )
        }
        TypeIr::Enum(e) => match rng.below(10) {
            0 => SbeValue::Null,
            1 => {
                let known: Vec<u64> = e
                    .values
                    .iter()
                    .map(|v| e.encoding.raw_bits(v.value))
                    .collect();
                let null = e.encoding.raw_bits(e.null_value);
                let r = (0..64)
                    .map(|_| rng.next() & e.encoding.mask())
                    .find(|r| !known.contains(r) && *r != null);
                r.map_or(SbeValue::Null, SbeValue::EnumRaw)
            }
            _ => {
                if e.values.is_empty() {
                    SbeValue::Null
                } else {
                    let i = rng.below(e.values.len() as u64) as usize;
                    SbeValue::Str(e.values[i].name.clone())
                }
            }
        },
        TypeIr::Set(s) => {
            if rng.chance(10) {
                SbeValue::SetRaw(rng.next() & s.encoding.mask())
            } else {
                SbeValue::Set(
                    s.choices
                        .iter()
                        .filter(|_| rng.chance(50))
                        .map(|c| c.name.clone())
                        .collect(),
                )
            }
        }
        TypeIr::Composite(c) => {
            if optional && rng.chance(10) {
                return SbeValue::Null;
            }
            let mut m = BTreeMap::new();
            for mem in &c.members {
                let meta = mem.ty.meta();
                if meta.presence == Presence::Constant {
                    continue;
                }
                m.insert(meta.name.clone(), gen_type(&mem.ty, meta.presence, rng));
            }
            SbeValue::Composite(m)
        }
    }
}

pub fn gen_block(b: &BlockIr, rng: &mut Rng, depth: u32) -> BTreeMap<String, SbeValue> {
    let mut m = BTreeMap::new();
    for f in &b.fields {
        if f.presence == Presence::Constant {
            continue;
        }
        m.insert(f.name.clone(), gen_type(&f.ty, f.presence, rng));
    }
    for g in &b.groups {
        let max = if depth > 2 { 1 } else { 4 };
        let n = rng.below(max + 1);
        let entries = (0..n)
            .map(|_| gen_block(&g.block, rng, depth + 1))
            .collect();
        m.insert(g.name.clone(), SbeValue::Group(entries));
    }
    for d in &b.data {
        let cap = d
            .length
            .primitive
            .mask()
            .min(d.max_length.unwrap_or(u64::MAX))
            .min(40) as usize;
        let v = match d.character_encoding.as_deref() {
            Some(e) => SbeValue::Str(gen_text(rng, cap, is_utf8(Some(e)))),
            None => SbeValue::Bytes(
                (0..rng.below(cap as u64 + 1))
                    .map(|_| rng.next() as u8)
                    .collect(),
            ),
        };
        m.insert(d.name.clone(), v);
    }
    m
}

pub fn gen_message(ir: &SbeIr, template: u16, rng: &mut Rng) -> SbeValue {
    SbeValue::Composite(gen_block(&ir.messages[&template].block, rng, 0))
}

fn type_enums_to_raw(ty: &TypeIr, v: &SbeValue) -> SbeValue {
    match (ty, v) {
        (TypeIr::Enum(e), SbeValue::Str(name)) => e
            .values
            .iter()
            .find(|x| &x.name == name)
            .map_or(SbeValue::Null, |x| {
                SbeValue::EnumRaw(e.encoding.raw_bits(x.value))
            }),
        (TypeIr::Composite(c), SbeValue::Composite(m)) => SbeValue::Composite(
            m.iter()
                .map(|(k, x)| {
                    let x = c
                        .member(k)
                        .map_or(x.clone(), |mem| type_enums_to_raw(&mem.ty, x));
                    (k.clone(), x)
                })
                .collect(),
        ),
        _ => v.clone(),
    }
}

fn block_enums_to_raw(
    b: &BlockIr,
    vals: &BTreeMap<String, SbeValue>,
) -> BTreeMap<String, SbeValue> {
    vals.iter()
        .map(|(k, v)| {
            let v = if let Some(f) = b.fields.iter().find(|f| &f.name == k) {
                type_enums_to_raw(&f.ty, v)
            } else if let (Some(g), SbeValue::Group(entries)) =
                (b.groups.iter().find(|g| &g.name == k), v)
            {
                SbeValue::Group(
                    entries
                        .iter()
                        .map(|e| block_enums_to_raw(&g.block, e))
                        .collect(),
                )
            } else {
                v.clone()
            };
            (k.clone(), v)
        })
        .collect()
}

/// `v` with enum names replaced by the raw values of `ir` (the encoding schema), so that
/// its expectation under another schema version does not depend on names that version
/// may not know.
pub fn enums_to_raw(ir: &SbeIr, template: u16, v: &SbeValue) -> SbeValue {
    match v {
        SbeValue::Composite(m) => {
            SbeValue::Composite(block_enums_to_raw(&ir.messages[&template].block, m))
        }
        _ => v.clone(),
    }
}

/// Root `blockLength` of an encoded message, read from its header.
pub fn header_block_length(ir: &SbeIr, msg: &[u8]) -> u64 {
    let f = ir.header_layout.block_length;
    ir.byte_order
        .read_uint(msg, f.offset as usize, f.primitive.size())
        .expect("header")
}

// ---------- golden fixtures (see `golden/README.md`) ----------

pub fn golden_dir() -> PathBuf {
    workspace_dir().join("golden").join("fixtures")
}

/// One message of a fixture: label, bytes, expected canonical rows.
pub type GoldenMessage = (String, Vec<u8>, Vec<Value>);

/// Schema, envelope and messages of a fixture.
pub fn golden_parts(
    name: &str,
    fixture: &Value,
) -> Result<(SbeIr, sbe_otf::Envelope, Vec<GoldenMessage>), String> {
    let schema = fixture["schema"]
        .as_str()
        .ok_or_else(|| format!("{name}: missing \"schema\""))?;
    let envelope = match fixture["envelope"].as_str().unwrap_or("single") {
        "single" => sbe_otf::Envelope::Single,
        "u16le" => sbe_otf::Envelope::U16_DEFAULT,
        other => return Err(format!("{name}: unknown envelope {other:?}")),
    };
    let xml = std::fs::read_to_string(schema_path(schema))
        .map_err(|e| format!("{name}: {schema}: {e}"))?;
    let ir = SbeIr::from_xml(&xml).map_err(|e| format!("{name}: {e}"))?;
    let messages = fixture["messages"]
        .as_array()
        .ok_or_else(|| format!("{name}: missing \"messages\""))?;
    let mut out = Vec::new();
    for (i, m) in messages.iter().enumerate() {
        let label = format!("{name}/{}", m["name"].as_str().unwrap_or(&i.to_string()));
        let bytes =
            unhex(m["hex"].as_str().unwrap_or_default()).map_err(|e| format!("{label}: {e}"))?;
        let want = m["rows"]
            .as_array()
            .ok_or_else(|| format!("{label}: missing \"rows\""))?
            .clone();
        out.push((label, bytes, want));
    }
    Ok((ir, envelope, out))
}

/// Every fixture of `golden/fixtures/`, parsed. Empty (with a note) when there is none,
/// unless `SBE_GOLDEN_REQUIRED=1`.
pub fn golden_fixtures() -> Vec<(String, Value)> {
    let required = std::env::var("SBE_GOLDEN_REQUIRED").is_ok_and(|v| v == "1");
    let mut files: Vec<PathBuf> = std::fs::read_dir(golden_dir())
        .map(|d| {
            d.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|x| x == "json"))
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    if files.is_empty() {
        assert!(!required, "no golden fixture, but SBE_GOLDEN_REQUIRED=1");
        eprintln!("no golden fixture: sbe-tool oracle skipped");
    }
    files
        .into_iter()
        .map(|f| {
            let name = f
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let text = std::fs::read_to_string(&f).expect("read fixture");
            let v = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{name}: {e}"));
            (name, v)
        })
        .collect()
}

/// The hand-computed fixture of `custom_header_bigendian.xml` used to check the harnesses.
pub fn hand_fixture() -> Value {
    serde_json::json!({
        "generator": "hand-computed",
        "schema": "custom_header_bigendian.xml",
        "messages": [{
            "name": "status-failed",
            "hex": "000200330200000e00000000 01f4 fffffffffffffffe ffffffff 01000004 00000007 0001 78 0002 6f6b",
            "rows": [{
                "_sbe_template_id": 2, "_sbe_schema_version": 2, "_sbe_block_length": 14,
                "status": "Failed", "count": -2, "extended": null,
                "items": [{"value": 7, "label": "x"}],
                "detail": "ok"
            }]
        }]
    })
}
