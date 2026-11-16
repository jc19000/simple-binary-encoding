//! Independent oracle: a hand-written SBE writer that follows the SBE 1.0 wire rules
//! (sbe-tool layout: fields packed in declaration order without implicit alignment,
//! header then root block, then groups as `dimension + entries`, then `data` as
//! `length + bytes`, nested in that order inside every group entry).
//!
//! Layouts below are derived by hand from the committed XML schemas, NOT from the crate's
//! IR, plan or encoder. Every helper records the position of the header fields, group
//! dimensions and data lengths it writes (`Mark`), so that the fuzzer can target them.
#![allow(dead_code)]

use std::sync::Arc;

use sbe_arrow::{
    MetaColumn, MetaType, MetaValue, PushError, SbeColumnar, SbeCounters, SbeIr, SbeMapping,
    SbePlan, SbeReject,
};

/// Stable rejection reasons.
pub const STABLE_KINDS: [&str; 15] = [
    "bad_envelope",
    "truncated",
    "bad_length",
    "schema_mismatch",
    "unknown_template",
    "plan_error",
    "bad_version",
    "version_below_template",
    "short_block",
    "bad_utf8",
    "timestamp_overflow",
    "trailing_bytes",
    "too_many_entries",
    "row_budget",
    "too_large",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum K {
    HdrBlockLength,
    HdrTemplate,
    HdrSchema,
    HdrVersion,
    DimBlockLength,
    DimCount,
    VarLength,
}

#[derive(Clone, Copy, Debug)]
pub struct Mark {
    pub at: usize,
    pub size: usize,
    pub kind: K,
}

/// Byte writer with explicit byte order.
#[derive(Default, Clone)]
pub struct W {
    pub b: Vec<u8>,
    pub be: bool,
    pub marks: Vec<Mark>,
}

impl W {
    pub fn le() -> Self {
        W::default()
    }

    pub fn be() -> Self {
        W {
            be: true,
            ..W::default()
        }
    }

    pub fn len(&self) -> usize {
        self.b.len()
    }

    pub fn uint(&mut self, v: u64, size: usize) {
        if self.be {
            self.b.extend_from_slice(&v.to_be_bytes()[8 - size..]);
        } else {
            self.b.extend_from_slice(&v.to_le_bytes()[..size]);
        }
    }

    pub fn mark(&mut self, kind: K, v: u64, size: usize) {
        self.marks.push(Mark {
            at: self.b.len(),
            size,
            kind,
        });
        self.uint(v, size);
    }

    pub fn u8(&mut self, v: u8) {
        self.uint(u64::from(v), 1);
    }
    pub fn u16(&mut self, v: u16) {
        self.uint(u64::from(v), 2);
    }
    pub fn u32(&mut self, v: u32) {
        self.uint(u64::from(v), 4);
    }
    pub fn u64(&mut self, v: u64) {
        self.uint(v, 8);
    }
    pub fn i8(&mut self, v: i8) {
        self.uint(u64::from(v as u8), 1);
    }
    pub fn i32(&mut self, v: i32) {
        self.uint(u64::from(v as u32), 4);
    }
    pub fn i64(&mut self, v: i64) {
        self.uint(v as u64, 8);
    }
    pub fn f64(&mut self, v: f64) {
        self.uint(v.to_bits(), 8);
    }
    /// Fixed `char` array: bytes then `\0` up to `n`.
    pub fn chars(&mut self, s: &[u8], n: usize) {
        assert!(s.len() <= n);
        self.b.extend_from_slice(s);
        self.b.resize(self.b.len() + n - s.len(), 0);
    }
    pub fn fill(&mut self, n: usize, byte: u8) {
        self.b.resize(self.b.len() + n, byte);
    }

    /// Standard 8-byte `messageHeader` (uint16 ×4).
    pub fn std_header(&mut self, block_length: u16, template: u16, schema: u16, version: u16) {
        self.mark(K::HdrBlockLength, u64::from(block_length), 2);
        self.mark(K::HdrTemplate, u64::from(template), 2);
        self.mark(K::HdrSchema, u64::from(schema), 2);
        self.mark(K::HdrVersion, u64::from(version), 2);
    }

    /// `data` with a length prefix of `size` bytes.
    pub fn var(&mut self, size: usize, bytes: &[u8]) {
        self.mark(K::VarLength, bytes.len() as u64, size);
        self.b.extend_from_slice(bytes);
    }

    /// Brings the block started at `start` to exactly `bl` bytes: zero/`pad` padding when the
    /// fields written are shorter, truncation when longer (short `blockLength`).
    pub fn close_block(&mut self, start: usize, bl: usize, pad: u8) {
        let end = start + bl;
        if self.b.len() < end {
            self.b.resize(end, pad);
        } else {
            self.b.truncate(end);
        }
    }
}

/// Metadata of every table built by these tests: a source offset and an optional key.
pub fn metadata() -> Vec<MetaColumn> {
    vec![
        MetaColumn::new("offset", MetaType::Int64, false),
        MetaColumn::new("key", MetaType::Binary, true),
    ]
}

pub fn mapping() -> SbeMapping {
    SbeMapping {
        metadata: metadata(),
        ..SbeMapping::default()
    }
}

pub fn meta(offset: i64) -> [MetaValue<'static>; 2] {
    [MetaValue::Int64(offset), MetaValue::Null]
}

/// A workspace schema (`schemas/`).
pub fn schema_xml(rel: &str) -> String {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../schemas")
        .join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

pub fn ir_of(rel: &str) -> Arc<SbeIr> {
    Arc::new(SbeIr::from_xml(&schema_xml(rel)).unwrap_or_else(|e| panic!("{rel}: {e}")))
}

pub fn plan_of(rel: &str, mapping: SbeMapping) -> Arc<SbePlan> {
    Arc::new(SbePlan::compile_strict(&ir_of(rel), &mapping).expect("plan"))
}

/// Snapshot of everything observable about the pending state of a decoder.
#[derive(Debug, PartialEq, Eq)]
pub struct State {
    pub rows: Vec<(u16, usize)>,
    pub bytes: usize,
    pub counters: SbeCounters,
}

pub fn state(d: &SbeColumnar) -> State {
    State {
        rows: d.plan().templates.keys().map(|&t| (t, d.rows(t))).collect(),
        bytes: d.buffered_bytes(),
        counters: d.counters(),
    }
}

// ---------------------------------------------------------------------------------------
// market_feed_v1.xml (id 21, v4) / market_feed_v2.xml (id 21, v7), little-endian.
// Header: blockLength u16 @0, templateId u16 @2, schemaId u16 @4, version u16 @6.
// groupSizeEncoding: blockLength u8, numInGroup u8. groupSizeEncoding16: u16, u8.
// ---------------------------------------------------------------------------------------

pub const FEED_SCHEMA: u16 = 21;

#[derive(Clone, Debug)]
pub struct Trade {
    pub send: u64,
    pub instr: u32,
    pub trade_id: u64,
    pub price: i64,
    pub qty: u64,
    pub aggressor: u8,
    pub flags: u16,
    pub venue: [u8; 4],
    pub price_scale: i8,
    pub features: u64,
}

impl Default for Trade {
    fn default() -> Self {
        Trade {
            send: 1,
            instr: 2,
            trade_id: 3,
            price: 4,
            qty: 5,
            aggressor: 1,
            flags: 0,
            venue: *b"XPAR",
            price_scale: 0,
            features: 0,
        }
    }
}

/// Trade 1003: sendTime u64@0, instrumentId u32@8, tradeId u64@12, price i64@20,
/// quantity u64@28, aggressor u8@36, flags u16@37, venue char4@39 (v3) → 43;
/// v2 schema adds priceScale i8@43 (v6), features u64@44 (v7) → 52.
pub fn trade_natural_bl(version: u16) -> u16 {
    match version {
        0..=2 => 39,
        3..=5 => 43,
        6 => 44,
        _ => 52,
    }
}

pub fn feed_trade(w: &mut W, version: u16, bl: Option<u16>, pad: u8, t: &Trade) {
    let bl = bl.unwrap_or(trade_natural_bl(version));
    w.std_header(bl, 1003, FEED_SCHEMA, version);
    let s = w.len();
    w.u64(t.send);
    w.u32(t.instr);
    w.u64(t.trade_id);
    w.i64(t.price);
    w.u64(t.qty);
    w.u8(t.aggressor);
    w.u16(t.flags);
    if version >= 3 {
        w.chars(&t.venue, 4);
    }
    if version >= 6 {
        w.i8(t.price_scale);
    }
    if version >= 7 {
        w.u64(t.features);
    }
    w.close_block(s, bl as usize, pad);
}

pub fn feed_heartbeat(w: &mut W, version: u16, send: u64) {
    w.std_header(8, 1001, FEED_SCHEMA, version);
    w.u64(send);
}

#[derive(Clone, Debug)]
pub struct Level {
    pub kind: u8,
    pub side: u8,
    pub level: u8,
    pub price: i64,
    pub qty: u64,
    pub order_count: u32,
}

/// BookUpdate 1002: sendTime u64@0, instrumentId u32@8, seqNo u64@12, phase u8@20,
/// exchangeTime u64@21 (v4) → 29. Group levels (u8 bl, u8 n): kind char@0, side u8@1,
/// level u8@2, price i64@3, quantity u64@11 → 19; v2 adds orderCount u32@19 (v5) → 23.
#[allow(clippy::too_many_arguments)]
pub fn feed_book(
    w: &mut W,
    version: u16,
    root_bl: Option<u16>,
    entry_bl: Option<u8>,
    pad: u8,
    root: (u64, u32, u64, u8, u64),
    levels: &[Level],
) {
    let natural = if version >= 4 { 29 } else { 21 };
    let bl = root_bl.unwrap_or(natural);
    w.std_header(bl, 1002, FEED_SCHEMA, version);
    let s = w.len();
    w.u64(root.0);
    w.u32(root.1);
    w.u64(root.2);
    w.u8(root.3);
    if version >= 4 {
        w.u64(root.4);
    }
    w.close_block(s, bl as usize, pad);
    let ebl = entry_bl.unwrap_or(if version >= 5 { 23 } else { 19 });
    w.mark(K::DimBlockLength, u64::from(ebl), 1);
    w.mark(K::DimCount, levels.len() as u64, 1);
    for l in levels {
        let s = w.len();
        w.u8(l.kind);
        w.u8(l.side);
        w.u8(l.level);
        w.i64(l.price);
        w.u64(l.qty);
        if version >= 5 {
            w.u32(l.order_count);
        }
        w.close_block(s, ebl as usize, pad);
    }
}

/// InstrumentStatus 1004: sendTime u64@0, instrumentId u32@8, phase u8@12, reason char12@13
/// → 25; v2 adds halted char@25 (v5) → 26 and group legs (v5, u16 bl, u8 n):
/// legInstrumentId u32@0, ratio i32@4, legSide u8@8 → 9.
pub fn feed_status(
    w: &mut W,
    version: u16,
    root: (u64, u32, u8, &[u8]),
    halted: u8,
    legs: &[(u32, i32, u8)],
) {
    let bl = if version >= 5 { 26 } else { 25 };
    w.std_header(bl, 1004, FEED_SCHEMA, version);
    w.u64(root.0);
    w.u32(root.1);
    w.u8(root.2);
    w.chars(root.3, 12);
    if version >= 5 {
        w.u8(halted);
        w.mark(K::DimBlockLength, 9, 2);
        w.mark(K::DimCount, legs.len() as u64, 1);
        for &(a, b, c) in legs {
            w.u32(a);
            w.i32(b);
            w.u8(c);
        }
    }
}

/// Statistics 1005 (since 3): sendTime, instrumentId, open, high, low, close, volume → 52;
/// v2 adds turnover u64 (v7) → 60.
pub fn feed_statistics(w: &mut W, version: u16, v: u64) {
    let bl = if version >= 7 { 60 } else { 52 };
    w.std_header(bl, 1005, FEED_SCHEMA, version);
    w.u64(v);
    w.u32(v as u32);
    for _ in 0..4 {
        w.i64(v as i64);
    }
    w.u64(v);
    if version >= 7 {
        w.u64(v);
    }
}

/// Snapshot 1006: sendTime u64, instrumentId u32, lastSeqNo u64 → 20. Group entries
/// (u8 bl, u8 n): side u8@0, price i64@1, quantity u64@9 → 17. v2 adds group tradesSummary
/// (v6, u16 bl, u8 n): count u32@0, flags u16@4 → 6.
pub fn feed_snapshot(w: &mut W, version: u16, entries: &[(u8, i64, u64)], summary: &[(u32, u16)]) {
    w.std_header(20, 1006, FEED_SCHEMA, version);
    w.u64(1);
    w.u32(2);
    w.u64(3);
    w.mark(K::DimBlockLength, 17, 1);
    w.mark(K::DimCount, entries.len() as u64, 1);
    for &(s, p, q) in entries {
        w.u8(s);
        w.i64(p);
        w.u64(q);
    }
    if version >= 6 {
        w.mark(K::DimBlockLength, 6, 2);
        w.mark(K::DimCount, summary.len() as u64, 1);
        for &(c, f) in summary {
            w.u32(c);
            w.u16(f);
        }
    }
}

// ---------------------------------------------------------------------------------------
// custom_header_bigendian.xml (id 51, v2), big-endian.
// frameHeader: templateId u16@0, schemaId u16@2, version u8@4, flags u8@5,
// blockLength u16@6, sequence u32@8 → 12.
// countedGroup: numInGroup u8@0, reserved u8@1, blockLength u16@2 → 4.
// text16: length u16 + UTF-8.
// ---------------------------------------------------------------------------------------

pub fn be_header(w: &mut W, block_length: u16, template: u16, version: u8, sequence: u32) {
    w.mark(K::HdrTemplate, u64::from(template), 2);
    w.mark(K::HdrSchema, 51, 2);
    w.mark(K::HdrVersion, u64::from(version), 1);
    w.u8(0xA5); // flags: unknown member, ignored
    w.mark(K::HdrBlockLength, u64::from(block_length), 2);
    w.u32(sequence);
}

/// Report 2: status u16@0, count i64@2, extended u32@10 (v2) → 14. Group items
/// (countedGroup): value i32 → 4, then data label. Then data detail (v1).
pub fn be_report(
    w: &mut W,
    version: u8,
    status: u16,
    count: i64,
    extended: u32,
    items: &[(i32, &[u8])],
    detail: &[u8],
) {
    let bl = if version >= 2 { 14 } else { 10 };
    be_header(w, bl, 2, version, 0xDEAD_BEEF);
    w.u16(status);
    w.i64(count);
    if version >= 2 {
        w.u32(extended);
    }
    w.mark(K::DimCount, items.len() as u64, 1);
    w.u8(0);
    w.mark(K::DimBlockLength, 4, 2);
    for &(v, label) in items {
        w.i32(v);
        w.var(2, label);
    }
    if version >= 1 {
        w.var(2, detail);
    }
}

pub fn be_ping(w: &mut W, version: u8, nonce: u32) {
    be_header(w, 4, 1, version, 1);
    w.u32(nonce);
}

// ---------------------------------------------------------------------------------------
// nested_groups_vardata.xml (id 31, v1), little-endian, standard header.
// groupSizeEncoding: u16 bl, u16 n. smallGroup: u8 bl, u8 n.
// shortString: u8 len UTF-8; mediumBlob: u16 len binary; longText: u32 len US-ASCII.
// ---------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct Order {
    pub order_id: u64,
    pub qty: i32,
    pub fills: Vec<(i32, f64, Vec<u8>)>,
    pub tags: Vec<u16>,
    pub client_ref: Vec<u8>,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, Default)]
pub struct Basket {
    pub basket_id: u64,
    pub created: i64,
    pub orders: Vec<Order>,
    pub notes: Vec<(u8, Vec<u8>)>,
    pub owner: Vec<u8>,
    pub signature: Vec<u8>,
    pub comment: Vec<u8>,
}

/// Basket 1: basketId u64, createdNs i64 → 16. orders (u16/u16): orderId u64, qty i32 → 12,
/// then fills (u8/u8: fillQty i32, fillPx double → 12, data fillVenue u8), tags (u8/u8,
/// explicit blockLength 8: tag u16 + 6 padding bytes), data clientRef u8, payload u16.
/// notes (u16/u16): severity u8 → 1, data text u32. Then owner u8, signature u16,
/// comment u32 (v1).
pub fn basket(w: &mut W, version: u16, pad: u8, b: &Basket) {
    w.std_header(16, 1, 31, version);
    w.u64(b.basket_id);
    w.i64(b.created);
    w.mark(K::DimBlockLength, 12, 2);
    w.mark(K::DimCount, b.orders.len() as u64, 2);
    for o in &b.orders {
        w.u64(o.order_id);
        w.i32(o.qty);
        w.mark(K::DimBlockLength, 12, 1);
        w.mark(K::DimCount, o.fills.len() as u64, 1);
        for (q, px, venue) in &o.fills {
            w.i32(*q);
            w.f64(*px);
            w.var(1, venue);
        }
        w.mark(K::DimBlockLength, 8, 1);
        w.mark(K::DimCount, o.tags.len() as u64, 1);
        for t in &o.tags {
            let s = w.len();
            w.u16(*t);
            w.close_block(s, 8, pad);
        }
        w.var(1, &o.client_ref);
        w.var(2, &o.payload);
    }
    w.mark(K::DimBlockLength, 1, 2);
    w.mark(K::DimCount, b.notes.len() as u64, 2);
    for (sev, text) in &b.notes {
        w.u8(*sev);
        w.var(4, text);
    }
    w.var(1, &b.owner);
    w.var(2, &b.signature);
    if version >= 1 {
        w.var(4, &b.comment);
    }
}

/// u16 little-endian prefix covering the whole message (header included).
pub fn frame_u16le(out: &mut Vec<u8>, msg: &[u8]) {
    out.extend_from_slice(&(msg.len() as u16).to_le_bytes());
    out.extend_from_slice(msg);
}

/// `PushError` seen from the tests: `kind()` of a reject, a marker otherwise (so that a
/// kind comparison fails on `Full` or `Internal`), and the reject itself.
pub trait PushExt {
    fn kind(&self) -> &'static str;
    fn rej(self) -> SbeReject;
}

impl PushExt for PushError {
    fn kind(&self) -> &'static str {
        match self {
            PushError::Reject(r) => r.kind(),
            PushError::Full { .. } => "<full>",
            PushError::Metadata { .. } => "<metadata>",
            PushError::Internal(_) => "<internal>",
        }
    }

    fn rej(self) -> SbeReject {
        match self {
            PushError::Reject(r) => r,
            other => panic!("not a reject: {other}"),
        }
    }
}
