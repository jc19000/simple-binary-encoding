//! Columnar decoding of SBE messages into Arrow record batches, one table per template.
//!
//! - Driven by the compiled [`SbePlan`] only; the IR is never looked at.
//! - Columns are plain `Vec`s and bitmaps owned by the decoder: a row is undone by
//!   truncating them, which Arrow builders cannot do. They become Arrow arrays at
//!   [`SbeColumnar::finish`], which moves the buffers out and re-reserves the same capacity,
//!   so a warmed-up decoder does not allocate per message.
//! - Every read is bounded: malformed input yields an [`SbeReject`], never a panic.
//! - An input buffer is atomic: if any of its messages (or its envelope) is rejected, the
//!   rows of the messages already decoded from it are removed too, so a buffer is either
//!   fully decoded or fully rejected.
//! - Its output is bounded per buffer, not per message ([`DecodeLimits`]).
//!
//! Calling contract of [`SbeColumnar::push`]:
//! - `Ok(n)`: `n` messages, hence `n` rows, appended;
//! - `Err(PushError::Reject(r))`: final; the caller may keep the whole buffer aside (a
//!   dead-letter record) with `r.kind()` and `r.detail()`;
//! - `Err(PushError::Full { .. })`: not a reject; `finish_all`, hand the batches over, then
//!   push the same buffer again. A buffer is `Full` only if the table it overflows had rows
//!   before it; on an empty decoder the same overflow is the final reject `too_large`, so
//!   the caller loop makes at most two attempts;
//! - `Err(PushError::Metadata { .. })`: the metadata values do not match the plan's
//!   metadata columns, a caller bug; nothing was decoded;
//! - `Err(PushError::Internal(e))`: decoder bug, stop without retry.
//! - Recursion follows group nesting and struct nesting, both bounded by
//!   `SbeLimits::max_depth`; threads running the decoder need a 2 MiB stack (the `std`
//!   default), see `tests/hostile.rs::deepest_accepted_ir_fits_a_small_stack`.

use std::sync::Arc;

use arrow_array::{
    ArrayRef, BinaryArray, BooleanArray, Decimal128Array, Float32Array, Float64Array, Int32Array,
    Int64Array, ListArray, RecordBatch, StringArray, StructArray, TimestampMicrosecondArray,
};
use arrow_buffer::{BooleanBufferBuilder, Buffer, NullBuffer, OffsetBuffer, ScalarBuffer};
use arrow_schema::{ArrowError, DataType, FieldRef, TimeUnit};
use sbe_otf::SbeDecodeError;
use sbe_otf::ir::SizeField;
use sbe_otf::otf::envelope_position;
use sbe_otf::primitive::{ByteOrder, Primitive};

use crate::error::{PushError, SbeInternalError, SbeReject, excerpt};
use crate::plan::{
    BlockPlan, ColumnNode, ConstScalar, Conv, FieldOp, MetaColumn, MetaType, NewerVersion,
    NullCheck, OpPresence, SbePlan, Scalar, TemplatePlan,
};

/// Internal failure of a decoding step: a reject reason, a full column, or a bug.
#[derive(Debug)]
enum Fault {
    Decode(SbeDecodeError),
    /// A column of `template` would exceed its capacity (`u16::MAX` until the template is
    /// known, see `in_template`).
    Full(u16),
    Internal(&'static str),
}

impl From<SbeDecodeError> for Fault {
    fn from(e: SbeDecodeError) -> Self {
        Fault::Decode(e)
    }
}

impl Fault {
    fn in_template(self, template: u16) -> Self {
        match self {
            Fault::Full(_) => Fault::Full(template),
            f => f,
        }
    }

    fn at(&self) -> Option<usize> {
        match self {
            Fault::Decode(e) => e.at(),
            _ => None,
        }
    }
}

const FULL: Fault = Fault::Full(u16::MAX);

type DResult<T> = Result<T, Fault>;

/// Bytes of the `_sbe_*` columns of one row, and fixed cost of each metadata column.
const META_ROW_COST: u64 = 16;
/// Offsets and validity of one variable-length metadata value.
const VAR_META_COST: u64 = 5;

/// Value of one caller-provided metadata column ([`crate::MetaColumn`]), copied into every
/// row decoded from the buffer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MetaValue<'a> {
    Null,
    Boolean(bool),
    Int32(i32),
    Int64(i64),
    /// Microseconds since the Unix epoch.
    TimestampMicros(i64),
    Utf8(&'a str),
    Binary(&'a [u8]),
}

impl MetaValue<'_> {
    /// Whether the value fits `column`.
    pub fn fits(&self, column: &MetaColumn) -> bool {
        matches!(
            (self, column.ty),
            (MetaValue::Boolean(_), MetaType::Boolean)
                | (MetaValue::Int32(_), MetaType::Int32)
                | (MetaValue::Int64(_), MetaType::Int64)
                | (MetaValue::TimestampMicros(_), MetaType::TimestampMicros)
                | (MetaValue::Utf8(_), MetaType::Utf8)
                | (MetaValue::Binary(_), MetaType::Binary)
        ) || (matches!(self, MetaValue::Null) && column.nullable)
    }

    /// Upper bound of the bytes one row of this value appends.
    fn cost(&self) -> u64 {
        match self {
            MetaValue::Null | MetaValue::Boolean(_) => 1,
            MetaValue::Int32(_) => 5,
            MetaValue::Int64(_) | MetaValue::TimestampMicros(_) => 9,
            MetaValue::Utf8(v) => VAR_META_COST + v.len() as u64,
            MetaValue::Binary(v) => VAR_META_COST + v.len() as u64,
        }
    }
}

/// Bounds of the output of one input buffer, whatever its bytes say: zero-length group
/// entries, constants, enum names and the metadata copied on every row take no or few wire
/// bytes. Both are capped at `i32::MAX` by
/// [`SbeColumnar::with_limits`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeLimits {
    /// Group entries of the whole buffer (all messages, groups and levels), empty ones
    /// included.
    pub max_entries_per_value: u64,
    /// Bytes appended to the columns by the whole buffer: fixed row costs (values, constants,
    /// enum names, bitmaps, offsets) of every row and group entry, copied `data`, and the
    /// metadata copied on every message's row.
    pub max_row_bytes_per_value: u64,
}

impl Default for DecodeLimits {
    fn default() -> Self {
        // Room for an envelope of 100 messages with groups of a few hundred entries.
        DecodeLimits {
            max_entries_per_value: 65_536,
            max_row_bytes_per_value: 64 << 20,
        }
    }
}

/// Decoding counters, cumulative since the decoder was built. A rejected buffer leaves
/// them unchanged except `rejected`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SbeCounters {
    /// Decoded messages (rows of the template tables).
    pub messages: u64,
    pub rejected: u64,
    /// Messages whose acting version is above the schema version.
    pub newer_version: u64,
    /// Enum values without a name in the schema (written as their decimal number).
    pub unknown_enum: u64,
    /// Set values carrying bits without a choice in the schema (ignored).
    pub unknown_set_bits: u64,
    /// Newer messages with bytes after the last known element (skipped).
    pub skipped_trailing: u64,
}

pub struct SbeColumnar {
    plan: Arc<SbePlan>,
    limits: DecodeLimits,
    /// Template ids, sorted; `stores[i]` is the table of `ids[i]`.
    ids: Vec<u16>,
    stores: Vec<TemplateStore>,
    counters: SbeCounters,
    /// `(store, rows before the value)` of the stores touched by the value being pushed.
    touched: Vec<(usize, usize)>,
    /// Bytes (or items) of one string, binary or list column per batch: `i32::MAX`, the
    /// reach of Arrow offsets, unless lowered for tests.
    max_column_bytes: usize,
    /// Rows reserved for a table at its first row (`capacity` of `new`).
    capacity: usize,
}

/// Largest per-table row reservation [`SbeColumnar::new`] honours.
pub const MAX_CAPACITY_HINT: usize = 1 << 20;

impl SbeColumnar {
    /// `capacity`: rows reserved per template table, a batch size hint capped at
    /// [`MAX_CAPACITY_HINT`]. It is reserved for every template of the plan: size it for one
    /// table, not for the whole topic.
    pub fn new(plan: Arc<SbePlan>, capacity: usize) -> Self {
        Self::with_limits(plan, capacity, DecodeLimits::default())
    }

    pub fn with_limits(plan: Arc<SbePlan>, capacity: usize, limits: DecodeLimits) -> Self {
        // A configuration value: an absurd hint must not abort on `Vec::with_capacity`.
        let capacity = capacity.min(MAX_CAPACITY_HINT);
        let cap = i32::MAX as u64;
        let limits = DecodeLimits {
            max_entries_per_value: limits.max_entries_per_value.min(cap),
            max_row_bytes_per_value: limits.max_row_bytes_per_value.min(cap),
        };
        let multi = plan.envelope.is_multi();
        let ids: Vec<u16> = plan.templates.keys().copied().collect();
        let stores = plan
            .templates
            .values()
            .map(|t| TemplateStore::new(t.clone(), &plan.metadata, multi))
            .collect();
        SbeColumnar {
            plan,
            limits,
            ids,
            stores,
            counters: SbeCounters::default(),
            touched: Vec::with_capacity(16),
            capacity,
            max_column_bytes: i32::MAX as usize,
        }
    }

    /// Lowers the per-batch capacity of string, binary and list columns (tests of the
    /// `Full` / `too_large` paths; capped at `i32::MAX`). Feature `test-hooks` only.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn set_max_column_bytes(&mut self, bytes: usize) {
        self.max_column_bytes = bytes.min(i32::MAX as usize);
    }

    pub fn plan(&self) -> &Arc<SbePlan> {
        &self.plan
    }

    pub fn counters(&self) -> SbeCounters {
        self.counters
    }

    /// Pending rows of a template table.
    pub fn rows(&self, template: u16) -> usize {
        self.slot(template).map_or(0, |s| self.stores[s].block.rows)
    }

    /// Templates with pending rows.
    pub fn pending(&self) -> impl Iterator<Item = u16> + '_ {
        self.ids
            .iter()
            .zip(&self.stores)
            .filter(|(_, s)| s.block.rows > 0)
            .map(|(id, _)| *id)
    }

    /// Bytes held by the pending rows of all tables (values, offsets, bitmaps).
    pub fn buffered_bytes(&self) -> usize {
        self.stores
            .iter()
            .map(|s| s.meta.bytes(false) + s.block.bytes(false))
            .sum()
    }

    /// Bytes reserved by the column buffers (capacities), for memory accounting. After an
    /// exceptional batch, `finish` gives the peak capacity back.
    pub fn reserved_bytes(&self) -> usize {
        self.stores
            .iter()
            .map(|s| s.meta.bytes(true) + s.block.bytes(true))
            .sum()
    }

    fn slot(&self, template: u16) -> Option<usize> {
        self.ids.binary_search(&template).ok()
    }

    /// Decodes every SBE message of one input buffer (framed by the plan's envelope) and
    /// appends one row per message to its template table, with `meta` (one value per
    /// metadata column of the plan) copied into each row. Returns the number of messages.
    /// On error nothing of the buffer is kept; see the module documentation for the calling
    /// contract.
    pub fn push(&mut self, meta: &[MetaValue<'_>], value: &[u8]) -> Result<u32, PushError> {
        let columns = &self.plan.metadata;
        if meta.len() != columns.len() {
            return Err(PushError::Metadata {
                column: meta.len().min(columns.len()),
            });
        }
        let mut meta_cost = META_ROW_COST;
        for (column, (v, c)) in meta.iter().zip(columns).enumerate() {
            if !v.fits(c) {
                return Err(PushError::Metadata { column });
            }
            meta_cost = meta_cost.saturating_add(v.cost());
        }
        self.touched.clear();
        let saved = self.counters;
        let mut cx = Cx {
            order: self.plan.byte_order,
            acting: 0,
            entries: 0,
            max_entries: self.limits.max_entries_per_value,
            budget: self.limits.max_row_bytes_per_value,
            max_column_bytes: self.max_column_bytes,
            unknown_enum: 0,
            unknown_set_bits: 0,
        };
        let envelope = self.plan.envelope;
        let multi = envelope.is_multi();
        let mut next_frame = 0usize;
        let mut n = 0u32;
        for item in envelope.split(value, self.plan.header.size) {
            match item {
                Err(e) => {
                    let at = envelope_position(&e);
                    return Err(self.fail(
                        saved,
                        Fault::Decode(SbeDecodeError::Envelope(e)),
                        n,
                        at,
                        at,
                        value.get(at..).unwrap_or_default(),
                    ));
                }
                Ok((index, msg)) => {
                    let base = if multi { next_frame + 2 } else { 0 };
                    next_frame = base + msg.len();
                    if let Err(f) = self.decode_message(meta, msg, index, meta_cost, &mut cx) {
                        let position = base + f.at().unwrap_or(0);
                        return Err(self.fail(saved, f, index, base, position, msg));
                    }
                    n += 1;
                }
            }
        }
        self.counters.messages += u64::from(n);
        self.counters.unknown_enum += cx.unknown_enum;
        self.counters.unknown_set_bits += cx.unknown_set_bits;
        Ok(n)
    }

    /// Rolls the buffer back, then classifies the failure.
    fn fail(
        &mut self,
        saved: SbeCounters,
        fault: Fault,
        envelope_index: u32,
        message_offset: usize,
        position: usize,
        raw: &[u8],
    ) -> PushError {
        // Rows the overflowing table held before the buffer: decoding is deterministic and
        // a table's bytes depend on the buffer only, so from an empty table the same overflow
        // recurs whatever the other tables hold.
        let overflowed_had_rows = match &fault {
            Fault::Full(t) => self
                .slot(*t)
                .and_then(|s| self.touched.iter().find(|(x, _)| *x == s))
                .is_some_and(|&(_, rows)| rows > 0),
            _ => false,
        };
        for &(slot, rows) in &self.touched {
            if let Some(s) = self.stores.get_mut(slot) {
                s.truncate(rows);
                // The buffer's peak must not stay reserved (no `finish` visits a table
                // without rows).
                s.release_peak();
            }
        }
        self.touched.clear();
        self.counters = saved;
        let error = match fault {
            // `finish_all` empties that table: the retry cannot overflow it again.
            Fault::Full(template) if overflowed_had_rows => {
                return PushError::Full { template };
            }
            // It was already empty: a retry would fail the same way.
            Fault::Full(template) => SbeDecodeError::TooLarge { template },
            Fault::Internal(what) => return PushError::Internal(SbeInternalError { what }),
            Fault::Decode(e) => e,
        };
        self.counters.rejected += 1;
        PushError::Reject(SbeReject {
            error,
            envelope_index,
            message_offset,
            position,
            raw: excerpt(raw),
        })
    }

    fn decode_message(
        &mut self,
        meta: &[MetaValue<'_>],
        msg: &[u8],
        envelope_index: u32,
        meta_cost: u64,
        cx: &mut Cx,
    ) -> DResult<()> {
        let plan = &*self.plan;
        let h = plan.header;
        let order = cx.order;
        let hdr = msg
            .get(..h.size as usize)
            .ok_or(SbeDecodeError::Truncated { at: 0 })?;
        let field = |f: SizeField| {
            read_raw(hdr, f.offset as usize, f.primitive.size(), order)
                .ok_or(SbeDecodeError::Truncated { at: 0 })
        };
        let block_length = field(h.block_length)?;
        let template = field(h.template_id)?;
        let schema_id = field(h.schema_id)?;
        let version = field(h.version)?;
        if schema_id != u64::from(plan.schema_id) {
            return Err(SbeDecodeError::SchemaMismatch { got: schema_id }.into());
        }
        let Some(slot) = u16::try_from(template)
            .ok()
            .and_then(|t| self.ids.binary_search(&t).ok())
        else {
            return Err(match u16::try_from(template) {
                Ok(t) if plan.failed.contains_key(&t) => SbeDecodeError::TemplateUnavailable(t),
                _ => SbeDecodeError::UnknownTemplate(template),
            }
            .into());
        };
        let id = template as u16;
        let acting =
            u16::try_from(version).map_err(|_| SbeDecodeError::BadVersion { got: version })?;
        let newer = acting > plan.schema_version;
        if newer && plan.newer_version == NewerVersion::Reject {
            return Err(SbeDecodeError::BadVersion { got: version }.into());
        }
        let store = self
            .stores
            .get_mut(slot)
            .ok_or(Fault::Internal("template slot"))?;
        if acting < store.plan.since_version {
            return Err(SbeDecodeError::VersionBelowTemplate {
                version: acting,
                since: store.plan.since_version,
            }
            .into());
        }
        if !store.reserved {
            // Lazily: a schema may declare 100 templates of which a few are active.
            store.reserve(self.capacity);
        }
        if !self.touched.iter().any(|(s, _)| *s == slot) {
            self.touched.push((slot, store.block.rows));
        }
        cx.acting = acting;
        cx.charge(store.block.row_cost.saturating_add(meta_cost), 0)?;
        let mut pos = h.size as usize;
        let bl =
            usize::try_from(block_length).map_err(|_| SbeDecodeError::Truncated { at: pos })?;
        let TemplateStore {
            plan: tplan,
            meta: mstore,
            block,
            ..
        } = store;
        decode_block(&tplan.root, block, msg, &mut pos, bl, cx).map_err(|f| f.in_template(id))?;
        let skipped = pos < msg.len();
        if skipped && !newer {
            return Err(SbeDecodeError::TrailingBytes { at: pos }.into());
        }
        mstore
            .push(meta, acting, bl, envelope_index, cx.max_column_bytes)
            .map_err(|f| f.in_template(id))?;
        block.rows += 1;
        self.counters.newer_version += u64::from(newer);
        self.counters.skipped_trailing += u64::from(skipped);
        Ok(())
    }

    /// Moves the pending rows of `template` into a record batch (`None` without rows).
    /// An error is an internal inconsistency, never a property of the input; the table is
    /// then emptied and its pending rows lost.
    pub fn finish(&mut self, template: u16) -> Result<Option<RecordBatch>, ArrowError> {
        let Some(slot) = self.slot(template) else {
            return Ok(None);
        };
        let Some(store) = self.stores.get_mut(slot) else {
            return Ok(None);
        };
        if store.block.rows == 0 {
            return Ok(None);
        }
        match store.finish() {
            Ok(b) => Ok(Some(b)),
            Err(e) => {
                // Some columns may already be moved out: only an empty table is consistent.
                store.truncate(0);
                Err(e)
            }
        }
    }

    /// Finishes every template with pending rows.
    pub fn finish_all(&mut self) -> Result<Vec<(u16, RecordBatch)>, ArrowError> {
        let ids: Vec<u16> = self.pending().collect();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(b) = self.finish(id)? {
                out.push((id, b));
            }
        }
        Ok(out)
    }
}

/// Decoding context of one input buffer, shared by all its messages: the limits are per
/// buffer.
struct Cx {
    order: ByteOrder,
    /// Acting version of the message being decoded.
    acting: u16,
    entries: u64,
    max_entries: u64,
    /// Bytes the value may still append.
    budget: u64,
    max_column_bytes: usize,
    unknown_enum: u64,
    unknown_set_bits: u64,
}

impl Cx {
    fn charge(&mut self, bytes: u64, at: usize) -> DResult<()> {
        self.budget = self
            .budget
            .checked_sub(bytes)
            .ok_or(SbeDecodeError::RowBudget { at })?;
        Ok(())
    }
}

/// Decodes one block (message root or group entry) starting at `*pos`, whose fixed part is
/// `bl` bytes long on the wire, then its groups and data; advances `*pos` past them.
fn decode_block(
    plan: &BlockPlan,
    store: &mut BlockStore,
    msg: &[u8],
    pos: &mut usize,
    bl: usize,
    cx: &mut Cx,
) -> DResult<()> {
    let start = *pos;
    let end = start
        .checked_add(bl)
        .ok_or(SbeDecodeError::Truncated { at: start })?;
    let blk = msg
        .get(start..end)
        .ok_or(SbeDecodeError::Truncated { at: start })?;
    store.decode_fixed(plan, blk, start, cx)?;
    *pos = end;
    let acting = cx.acting;
    for (g, gs) in plan.groups.iter().zip(store.groups.iter_mut()) {
        if g.since_version > acting {
            gs.push_absent();
            continue;
        }
        let at = *pos;
        let dim_end = at
            .checked_add(g.dim.size as usize)
            .ok_or(SbeDecodeError::Truncated { at })?;
        let dim = msg
            .get(at..dim_end)
            .ok_or(SbeDecodeError::Truncated { at })?;
        let read = |f: SizeField| {
            read_raw(dim, f.offset as usize, f.primitive.size(), cx.order)
                .ok_or(SbeDecodeError::Truncated { at })
        };
        let entry_bl = read(g.dim.block_length)?;
        let count = read(g.dim.num_in_group)?;
        *pos = dim_end;
        let remaining = (msg.len() - dim_end) as u64;
        if count.saturating_mul(entry_bl) > remaining {
            return Err(SbeDecodeError::BadLength { at }.into());
        }
        // Checked before any row: empty entries count too.
        cx.entries = cx.entries.saturating_add(count);
        if cx.entries > cx.max_entries {
            return Err(SbeDecodeError::TooManyEntries { at, count }.into());
        }
        cx.charge(count.saturating_mul(gs.child.row_cost), at)?;
        // Both bounded by `remaining` (non-empty entries) or by `max_entries`.
        let entry_bl = entry_bl as usize;
        for e in 0..count {
            decode_block(&g.block, &mut gs.child, msg, pos, entry_bl, cx)?;
            if let Some(ix) = &mut gs.child.entry_index {
                ix.push(i32::try_from(e).map_err(|_| FULL)?);
            }
            gs.child.rows += 1;
        }
        gs.push_present()?;
    }
    for (v, col) in plan.var_data.iter().zip(store.vars.iter_mut()) {
        if v.since_version > acting {
            col.push_null();
            continue;
        }
        let at = *pos;
        let len = at
            .checked_add(v.len_offset as usize)
            .and_then(|o| read_raw(msg, o, v.len_prim.size(), cx.order))
            .ok_or(SbeDecodeError::Truncated { at })?;
        let from = at
            .checked_add(v.data_offset as usize)
            .ok_or(SbeDecodeError::Truncated { at })?;
        let bytes = usize::try_from(len)
            .ok()
            .and_then(|l| from.checked_add(l))
            .and_then(|to| msg.get(from..to))
            .ok_or(SbeDecodeError::Truncated { at })?;
        match v.utf8 {
            Some(true) if std::str::from_utf8(bytes).is_err() => {
                return Err(SbeDecodeError::BadUtf8 { at: from }.into());
            }
            Some(false) if !bytes.is_ascii() => {
                return Err(SbeDecodeError::BadUtf8 { at: from }.into());
            }
            _ => {}
        }
        cx.charge(bytes.len() as u64, at)?;
        col.push_bytes(bytes, cx.max_column_bytes)?;
        *pos = from + bytes.len();
    }
    Ok(())
}

/// Reads an unsigned integer of `size` bytes (1, 2, 4 or 8) at `at`, `None` out of bounds.
#[inline]
fn read_raw(b: &[u8], at: usize, size: u32, order: ByteOrder) -> Option<u64> {
    let le = order == ByteOrder::LittleEndian;
    match size {
        1 => b.get(at).map(|v| u64::from(*v)),
        2 => {
            let a: [u8; 2] = b.get(at..at.checked_add(2)?)?.try_into().ok()?;
            Some(u64::from(if le {
                u16::from_le_bytes(a)
            } else {
                u16::from_be_bytes(a)
            }))
        }
        4 => {
            let a: [u8; 4] = b.get(at..at.checked_add(4)?)?.try_into().ok()?;
            Some(u64::from(if le {
                u32::from_le_bytes(a)
            } else {
                u32::from_be_bytes(a)
            }))
        }
        8 => {
            let a: [u8; 8] = b.get(at..at.checked_add(8)?)?.try_into().ok()?;
            Some(if le {
                u64::from_le_bytes(a)
            } else {
                u64::from_be_bytes(a)
            })
        }
        _ => None,
    }
}

/// Signed view of a raw integer (sign-extended for signed primitives).
#[inline]
fn int_of(p: Primitive, raw: u64) -> i64 {
    match p {
        Primitive::Int8 => i64::from(raw as u8 as i8),
        Primitive::Int16 => i64::from(raw as u16 as i16),
        Primitive::Int32 => i64::from(raw as u32 as i32),
        _ => raw as i64,
    }
}

#[inline]
fn is_null(check: NullCheck, p: Primitive, raw: u64) -> bool {
    match check {
        NullCheck::Bits(n) => raw == n,
        NullCheck::NaN => match p {
            Primitive::Float => f32::from_bits(raw as u32).is_nan(),
            Primitive::Double => f64::from_bits(raw).is_nan(),
            _ => false,
        },
    }
}

fn timestamp_us(unit: TimeUnit, v: i64) -> Option<i64> {
    match unit {
        TimeUnit::Second => v.checked_mul(1_000_000),
        TimeUnit::Millisecond => v.checked_mul(1_000),
        TimeUnit::Microsecond => Some(v),
        TimeUnit::Nanosecond => Some(v.div_euclid(1_000)),
    }
}

/// Values of one column. Byte columns keep Arrow offsets (first offset 0).
enum Values {
    I32(Vec<i32>),
    I64(Vec<i64>),
    I128(Vec<i128>),
    F32(Vec<f32>),
    F64(Vec<f64>),
    Bool(BooleanBufferBuilder),
    Bytes {
        offsets: Vec<i32>,
        data: Vec<u8>,
    },
    List {
        offsets: Vec<i32>,
        items: Box<Column>,
    },
}

struct Column {
    values: Values,
    /// Validity, only for a nullable column.
    nulls: Option<BooleanBufferBuilder>,
}

fn offsets_with(cap: usize) -> Vec<i32> {
    let mut v = Vec::with_capacity(cap + 1);
    v.push(0);
    v
}

/// Elements a column keeps reserved between batches whatever its last batch.
const KEEP_MIN: usize = 4096;

/// Capacity to reserve for the next batch: the current one (steady state, no allocation per
/// message), unless it is a peak far above the last batch, which is given back.
fn next_capacity(cap: usize, len: usize) -> usize {
    let base = len.max(KEEP_MIN);
    if cap > 4 * base { 2 * base } else { cap }
}

/// Moves a vector out, leaving an empty one reserved for the next batch. The moved buffer is
/// shrunk when mostly empty, since Arrow keeps its whole allocation alive with the batch.
fn take_vec<T>(v: &mut Vec<T>) -> Vec<T> {
    let next = next_capacity(v.capacity(), v.len());
    let mut old = std::mem::replace(v, Vec::with_capacity(next));
    if old.capacity() > 4 * old.len().max(KEEP_MIN) {
        old.shrink_to_fit();
    }
    old
}

fn take_offsets(v: &mut Vec<i32>) -> Result<OffsetBuffer<i32>, ArrowError> {
    let old = take_vec(v);
    v.push(0);
    if old.first() != Some(&0) || old.windows(2).any(|w| w[0] > w[1]) {
        return Err(ArrowError::InvalidArgumentError(
            "non-monotonic offsets".into(),
        ));
    }
    Ok(OffsetBuffer::new(ScalarBuffer::from(old)))
}

fn take_bits(b: &mut BooleanBufferBuilder) -> arrow_buffer::BooleanBuffer {
    let next = next_capacity(b.capacity(), b.len());
    std::mem::replace(b, BooleanBufferBuilder::new(next)).finish()
}

/// Gives back a capacity peak (see `next_capacity`) without touching the content.
fn release_vec<T>(v: &mut Vec<T>) {
    let next = next_capacity(v.capacity(), v.len());
    if next < v.capacity() {
        v.shrink_to(next);
    }
}

fn release_bits(b: &mut BooleanBufferBuilder) {
    let next = next_capacity(b.capacity(), b.len());
    if next < b.capacity() {
        let mut nb = BooleanBufferBuilder::new(next);
        nb.append_packed_range(0..b.len(), b.as_slice());
        *b = nb;
    }
}

/// Length or capacity in bytes of a vector.
fn vec_bytes<T>(v: &Vec<T>, reserved: bool) -> usize {
    std::mem::size_of::<T>() * if reserved { v.capacity() } else { v.len() }
}

fn bits_bytes(b: &BooleanBufferBuilder, reserved: bool) -> usize {
    if reserved { b.capacity() } else { b.len() }.div_ceil(8)
}

impl Values {
    fn release_peak(&mut self) {
        match self {
            Values::I32(v) => release_vec(v),
            Values::I64(v) => release_vec(v),
            Values::I128(v) => release_vec(v),
            Values::F32(v) => release_vec(v),
            Values::F64(v) => release_vec(v),
            Values::Bool(b) => release_bits(b),
            Values::Bytes { offsets, data } => {
                release_vec(offsets);
                release_vec(data);
            }
            Values::List { offsets, items } => {
                release_vec(offsets);
                items.release_peak();
            }
        }
    }

    fn reserve(&mut self, rows: usize) {
        match self {
            Values::I32(v) => v.reserve(rows),
            Values::I64(v) => v.reserve(rows),
            Values::I128(v) => v.reserve(rows),
            Values::F32(v) => v.reserve(rows),
            Values::F64(v) => v.reserve(rows),
            Values::Bool(b) => b.reserve(rows),
            Values::Bytes { offsets, .. } => offsets.reserve(rows),
            Values::List { offsets, items } => {
                offsets.reserve(rows);
                items.reserve(rows);
            }
        }
    }

    fn scalar(s: Scalar, cap: usize) -> Self {
        match s {
            Scalar::Int32 => Values::I32(Vec::with_capacity(cap)),
            Scalar::Int64 | Scalar::Uint64Long => Values::I64(Vec::with_capacity(cap)),
            Scalar::Uint64Decimal => Values::I128(Vec::with_capacity(cap)),
            Scalar::Float32 => Values::F32(Vec::with_capacity(cap)),
            Scalar::Float64 => Values::F64(Vec::with_capacity(cap)),
        }
    }

    fn bytes(cap: usize) -> Self {
        Values::Bytes {
            offsets: offsets_with(cap),
            data: Vec::new(),
        }
    }

    fn push_default(&mut self) {
        match self {
            Values::I32(v) => v.push(0),
            Values::I64(v) => v.push(0),
            Values::I128(v) => v.push(0),
            Values::F32(v) => v.push(0.0),
            Values::F64(v) => v.push(0.0),
            Values::Bool(b) => b.append(false),
            Values::Bytes { offsets, .. } | Values::List { offsets, .. } => {
                let last = offsets.last().copied().unwrap_or(0);
                offsets.push(last);
            }
        }
    }

    fn truncate(&mut self, n: usize) {
        match self {
            Values::I32(v) => v.truncate(n),
            Values::I64(v) => v.truncate(n),
            Values::I128(v) => v.truncate(n),
            Values::F32(v) => v.truncate(n),
            Values::F64(v) => v.truncate(n),
            Values::Bool(b) => b.truncate(n),
            Values::Bytes { offsets, data } => {
                offsets.truncate(n + 1);
                data.truncate(offsets.last().copied().unwrap_or(0) as usize);
            }
            Values::List { offsets, items } => {
                offsets.truncate(n + 1);
                items.truncate(offsets.last().copied().unwrap_or(0) as usize);
            }
        }
    }

    fn bytes_held(&self, r: bool) -> usize {
        match self {
            Values::I32(v) => vec_bytes(v, r),
            Values::I64(v) => vec_bytes(v, r),
            Values::I128(v) => vec_bytes(v, r),
            Values::F32(v) => vec_bytes(v, r),
            Values::F64(v) => vec_bytes(v, r),
            Values::Bool(b) => bits_bytes(b, r),
            Values::Bytes { offsets, data } => vec_bytes(offsets, r) + vec_bytes(data, r),
            Values::List { offsets, items } => vec_bytes(offsets, r) + items.bytes(r),
        }
    }
}

impl Column {
    fn release_peak(&mut self) {
        self.values.release_peak();
        if let Some(n) = &mut self.nulls {
            release_bits(n);
        }
    }

    fn reserve(&mut self, rows: usize) {
        self.values.reserve(rows);
        if let Some(n) = &mut self.nulls {
            n.reserve(rows);
        }
    }

    fn new(values: Values, nullable: bool, cap: usize) -> Self {
        Column {
            values,
            nulls: nullable.then(|| BooleanBufferBuilder::new(cap)),
        }
    }

    #[inline]
    fn valid(&mut self) {
        if let Some(n) = &mut self.nulls {
            n.append(true);
        }
    }

    fn push_null(&mut self) {
        self.values.push_default();
        if let Some(n) = &mut self.nulls {
            n.append(false);
        }
    }

    /// Integer of a scalar column (int, long, decimal, timestamp).
    #[inline]
    fn push_int(&mut self, v: i64, raw: u64) {
        match &mut self.values {
            Values::I32(x) => x.push(v as i32),
            Values::I64(x) => x.push(v),
            Values::I128(x) => x.push(i128::from(raw)),
            Values::F32(x) => x.push(v as f32),
            Values::F64(x) => x.push(v as f64),
            Values::Bool(b) => b.append(v != 0),
            Values::Bytes { .. } | Values::List { .. } => self.values.push_default(),
        }
        self.valid();
    }

    #[inline]
    fn push_float(&mut self, v: f64) {
        match &mut self.values {
            Values::F32(x) => x.push(v as f32),
            Values::F64(x) => x.push(v),
            other => other.push_default(),
        }
        self.valid();
    }

    #[inline]
    fn push_bool(&mut self, v: bool) {
        match &mut self.values {
            Values::Bool(b) => b.append(v),
            other => other.push_default(),
        }
        self.valid();
    }

    /// `max`: capacity of the column in bytes (at most `i32::MAX`).
    fn push_bytes(&mut self, bytes: &[u8], max: usize) -> DResult<()> {
        match &mut self.values {
            Values::Bytes { offsets, data } => {
                let end = data.len().saturating_add(bytes.len());
                if end > max {
                    return Err(FULL);
                }
                let end = i32::try_from(end).map_err(|_| FULL)?;
                data.extend_from_slice(bytes);
                offsets.push(end);
            }
            other => other.push_default(),
        }
        self.valid();
        Ok(())
    }

    /// Appends the decimal form of an unknown enum value, without allocating.
    fn push_decimal(&mut self, v: i64, max: usize) -> DResult<()> {
        let mut buf = [0u8; 20];
        let mut i = buf.len();
        let mut u = v.unsigned_abs();
        loop {
            i -= 1;
            buf[i] = b'0' + (u % 10) as u8;
            u /= 10;
            if u == 0 {
                break;
            }
        }
        if v < 0 {
            i -= 1;
            buf[i] = b'-';
        }
        self.push_bytes(&buf[i..], max)
    }

    fn push_const(&mut self, k: &ConstScalar, max: usize) -> DResult<()> {
        match k {
            ConstScalar::Int(i) => self.push_int(*i, *i as u64),
            ConstScalar::UInt(u) => self.push_int(*u as i64, *u),
            ConstScalar::Float(f) => self.push_float(*f),
            ConstScalar::Str(s) => return self.push_bytes(s.as_bytes(), max),
        }
        Ok(())
    }

    fn truncate(&mut self, n: usize) {
        self.values.truncate(n);
        if let Some(b) = &mut self.nulls {
            b.truncate(n);
        }
    }

    fn bytes(&self, reserved: bool) -> usize {
        self.values.bytes_held(reserved)
            + self.nulls.as_ref().map_or(0, |b| bits_bytes(b, reserved))
    }

    /// Moves the column into an Arrow array of type `dt`.
    fn finish(&mut self, dt: &DataType) -> Result<ArrayRef, ArrowError> {
        let nulls = self.nulls.as_mut().map(|b| NullBuffer::new(take_bits(b)));
        let mismatch = || ArrowError::SchemaError(format!("decoder column does not fit {dt}"));
        Ok(match (&mut self.values, dt) {
            (Values::I32(v), DataType::Int32) => {
                Arc::new(Int32Array::try_new(ScalarBuffer::from(take_vec(v)), nulls)?)
            }
            (Values::I64(v), DataType::Int64) => {
                Arc::new(Int64Array::try_new(ScalarBuffer::from(take_vec(v)), nulls)?)
            }
            (Values::I64(v), DataType::Timestamp(TimeUnit::Microsecond, tz)) => Arc::new(
                TimestampMicrosecondArray::try_new(ScalarBuffer::from(take_vec(v)), nulls)?
                    .with_timezone_opt(tz.clone()),
            ),
            (Values::I128(v), DataType::Decimal128(p, s)) => Arc::new(
                Decimal128Array::try_new(ScalarBuffer::from(take_vec(v)), nulls)?
                    .with_precision_and_scale(*p, *s)?,
            ),
            (Values::F32(v), DataType::Float32) => Arc::new(Float32Array::try_new(
                ScalarBuffer::from(take_vec(v)),
                nulls,
            )?),
            (Values::F64(v), DataType::Float64) => Arc::new(Float64Array::try_new(
                ScalarBuffer::from(take_vec(v)),
                nulls,
            )?),
            (Values::Bool(b), DataType::Boolean) => {
                let values = take_bits(b);
                if nulls.as_ref().is_some_and(|n| n.len() != values.len()) {
                    return Err(mismatch());
                }
                Arc::new(BooleanArray::new(values, nulls))
            }
            (Values::Bytes { offsets, data }, DataType::Utf8) => Arc::new(StringArray::try_new(
                take_offsets(offsets)?,
                Buffer::from_vec(take_vec(data)),
                nulls,
            )?),
            (Values::Bytes { offsets, data }, DataType::Binary) => Arc::new(BinaryArray::try_new(
                take_offsets(offsets)?,
                Buffer::from_vec(take_vec(data)),
                nulls,
            )?),
            (Values::List { offsets, items }, DataType::List(item)) => {
                let values = items.finish(item.data_type())?;
                Arc::new(ListArray::try_new(
                    item.clone(),
                    take_offsets(offsets)?,
                    values,
                    nulls,
                )?)
            }
            _ => return Err(mismatch()),
        })
    }
}

/// Columns of one block (message root or group entry), filled per row.
struct BlockStore {
    leaves: Vec<Column>,
    /// Validity of each `StructOp`, when nullable.
    structs: Vec<Option<BooleanBufferBuilder>>,
    groups: Vec<GroupStore>,
    vars: Vec<Column>,
    /// `_sbe_entry` of a group entry without members.
    entry_index: Option<Vec<i32>>,
    rows: usize,
    /// Upper bound of the fixed-width bytes one row appends (`DecodeLimits`).
    row_cost: u64,
}

struct GroupStore {
    offsets: Vec<i32>,
    nulls: Option<BooleanBufferBuilder>,
    child: BlockStore,
}

impl GroupStore {
    /// Group newer than the acting version: null if the column is nullable, else empty.
    fn push_absent(&mut self) {
        let last = self.offsets.last().copied().unwrap_or(0);
        self.offsets.push(last);
        if let Some(n) = &mut self.nulls {
            n.append(false);
        }
    }

    fn push_present(&mut self) -> DResult<()> {
        let end = i32::try_from(self.child.rows).map_err(|_| FULL)?;
        self.offsets.push(end);
        if let Some(n) = &mut self.nulls {
            n.append(true);
        }
        Ok(())
    }
}

impl BlockStore {
    fn release_peak(&mut self) {
        for c in &mut self.leaves {
            c.release_peak();
        }
        for b in self.structs.iter_mut().flatten() {
            release_bits(b);
        }
        for g in &mut self.groups {
            release_vec(&mut g.offsets);
            if let Some(n) = &mut g.nulls {
                release_bits(n);
            }
            g.child.release_peak();
        }
        for c in &mut self.vars {
            c.release_peak();
        }
        if let Some(ix) = &mut self.entry_index {
            release_vec(ix);
        }
    }

    /// Rows of the block; nested groups get the same, a hint for their entries.
    fn reserve(&mut self, rows: usize) {
        for c in &mut self.leaves {
            c.reserve(rows);
        }
        for b in self.structs.iter_mut().flatten() {
            b.reserve(rows);
        }
        for g in &mut self.groups {
            g.offsets.reserve(rows);
            if let Some(n) = &mut g.nulls {
                n.reserve(rows);
            }
            g.child.reserve(rows);
        }
        for c in &mut self.vars {
            c.reserve(rows);
        }
        if let Some(ix) = &mut self.entry_index {
            ix.reserve(rows);
        }
    }

    fn new(plan: &BlockPlan, cap: usize) -> Self {
        let mut leaves = Vec::with_capacity(plan.leaf_count as usize);
        let mut row_cost: u64 = 0;
        for op in &plan.ops {
            let (cols, cost) = leaf_columns(op, cap);
            leaves.extend(cols);
            row_cost += cost;
        }
        let structs = plan
            .structs
            .iter()
            .map(|s| s.nullable.then(|| BooleanBufferBuilder::new(cap)))
            .collect();
        row_cost += plan.structs.len() as u64;
        let groups = plan
            .groups
            .iter()
            .map(|g| GroupStore {
                offsets: offsets_with(cap),
                nulls: g.nullable.then(|| BooleanBufferBuilder::new(cap)),
                child: BlockStore::new(&g.block, cap),
            })
            .collect();
        row_cost += 5 * plan.groups.len() as u64;
        let vars = plan
            .var_data
            .iter()
            .map(|v| Column::new(Values::bytes(cap), v.nullable, cap))
            .collect();
        row_cost += 5 * plan.var_data.len() as u64;
        let entry_index = plan.entry_index_column.then(|| Vec::with_capacity(cap));
        row_cost += 4;
        BlockStore {
            leaves,
            structs,
            groups,
            vars,
            entry_index,
            rows: 0,
            row_cost,
        }
    }

    fn truncate(&mut self, n: usize) {
        for c in &mut self.leaves {
            c.truncate(n);
        }
        for b in self.structs.iter_mut().flatten() {
            b.truncate(n);
        }
        for g in &mut self.groups {
            g.offsets.truncate(n + 1);
            let child_rows = g.offsets.last().copied().unwrap_or(0) as usize;
            if let Some(b) = &mut g.nulls {
                b.truncate(n);
            }
            g.child.truncate(child_rows);
        }
        for c in &mut self.vars {
            c.truncate(n);
        }
        if let Some(ix) = &mut self.entry_index {
            ix.truncate(n);
        }
        self.rows = self.rows.min(n);
    }

    fn bytes(&self, r: bool) -> usize {
        self.leaves.iter().map(|c| c.bytes(r)).sum::<usize>()
            + self
                .structs
                .iter()
                .flatten()
                .map(|b| bits_bytes(b, r))
                .sum::<usize>()
            + self
                .groups
                .iter()
                .map(|g| {
                    vec_bytes(&g.offsets, r)
                        + g.nulls.as_ref().map_or(0, |b| bits_bytes(b, r))
                        + g.child.bytes(r)
                })
                .sum::<usize>()
            + self.vars.iter().map(|c| c.bytes(r)).sum::<usize>()
            + self.entry_index.as_ref().map_or(0, |v| vec_bytes(v, r))
    }

    /// Fixed part of one row: `blk` is exactly the wire block, `base` its position in the
    /// message (for error positions).
    fn decode_fixed(
        &mut self,
        plan: &BlockPlan,
        blk: &[u8],
        base: usize,
        cx: &mut Cx,
    ) -> DResult<()> {
        let acting = cx.acting;
        let short = |needed: u32| SbeDecodeError::ShortBlock {
            at: base,
            block_length: blk.len(),
            needed,
        };
        for (s, validity) in plan.structs.iter().zip(self.structs.iter_mut()) {
            let present = s.since_version <= acting;
            if present && s.gate_end as usize > blk.len() {
                return Err(short(s.gate_end).into());
            }
            if let Some(b) = validity {
                b.append(present);
            }
        }
        for op in &plan.ops {
            let col = op.column as usize;
            let absent = op.since_version > acting;
            if let OpPresence::Constant(k) = &op.presence {
                if absent && op.nullable {
                    self.push_null_op(op);
                } else if let Some(c) = self.leaves.get_mut(col) {
                    c.push_const(k, cx.max_column_bytes)?;
                }
                continue;
            }
            if absent {
                self.push_null_op(op);
                continue;
            }
            if op.gate_end as usize > blk.len() {
                return Err(short(op.gate_end).into());
            }
            let at = op.offset as usize;
            let size = op.prim.size();
            let pos_err = || SbeDecodeError::Truncated { at: base + at };
            match &op.conv {
                Conv::Set { bits } => {
                    let raw = read_raw(blk, at, size, cx.order).ok_or_else(pos_err)?;
                    let mut known = 0u64;
                    for (j, b) in bits.iter().enumerate() {
                        known |= 1u64.checked_shl(u32::from(b.bit)).unwrap_or(0);
                        let v = b.since_version <= acting && (raw >> b.bit) & 1 == 1;
                        if let Some(c) = self.leaves.get_mut(col + j) {
                            c.push_bool(v);
                        }
                    }
                    if raw & !known != 0 {
                        cx.unknown_set_bits += 1;
                    }
                    continue;
                }
                Conv::Chars { utf8 } => {
                    let end = at + op.len as usize;
                    let bytes = blk.get(at..end).ok_or_else(pos_err)?;
                    let cut = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
                    let s = &bytes[..cut];
                    let ok = if *utf8 {
                        std::str::from_utf8(s).is_ok()
                    } else {
                        s.is_ascii()
                    };
                    if !ok {
                        return Err(SbeDecodeError::BadUtf8 { at: base + at }.into());
                    }
                    let null = match op.presence {
                        OpPresence::Optional(NullCheck::Bits(n)) => {
                            s.is_empty() || (op.len == 1 && u64::from(bytes[0]) == n)
                        }
                        OpPresence::Optional(NullCheck::NaN) => s.is_empty(),
                        _ => false,
                    };
                    let c = self.leaf(col)?;
                    if null {
                        c.push_null();
                    } else {
                        c.push_bytes(s, cx.max_column_bytes)?;
                    }
                    continue;
                }
                Conv::Array(s) => {
                    let check = match op.presence {
                        OpPresence::Optional(n) => Some(n),
                        _ => None,
                    };
                    let c = self.leaf(col)?;
                    let Values::List { offsets, items } = &mut c.values else {
                        continue;
                    };
                    for i in 0..op.len as usize {
                        let raw = read_raw(blk, at + i * size as usize, size, cx.order)
                            .ok_or_else(pos_err)?;
                        if check.is_some_and(|n| is_null(n, op.prim, raw)) {
                            items.push_null();
                        } else {
                            push_scalar(items, *s, op.prim, raw);
                        }
                    }
                    let end = offsets.last().copied().unwrap_or(0) as usize + op.len as usize;
                    if end > cx.max_column_bytes {
                        return Err(FULL);
                    }
                    offsets.push(i32::try_from(end).map_err(|_| FULL)?);
                    c.valid();
                    continue;
                }
                _ => {}
            }
            let raw = read_raw(blk, at, size, cx.order).ok_or_else(pos_err)?;
            let null = match op.presence {
                OpPresence::Optional(n) => is_null(n, op.prim, raw),
                _ => false,
            };
            let c = self.leaf(col)?;
            if null {
                c.push_null();
                continue;
            }
            match &op.conv {
                Conv::Scalar(s) => push_scalar(c, *s, op.prim, raw),
                Conv::Enum(table) => match table.name_of(raw) {
                    Some(name) => c.push_bytes(name.as_bytes(), cx.max_column_bytes)?,
                    None => {
                        cx.unknown_enum += 1;
                        c.push_decimal(int_of(op.prim, raw), cx.max_column_bytes)?;
                    }
                },
                Conv::Timestamp { unit } => {
                    let us = timestamp_us(*unit, int_of(op.prim, raw))
                        .ok_or(SbeDecodeError::TimestampOverflow { at: base + at })?;
                    c.push_int(us, raw);
                }
                Conv::Set { .. } | Conv::Chars { .. } | Conv::Array(_) => {}
            }
        }
        Ok(())
    }

    #[inline]
    fn leaf(&mut self, col: usize) -> DResult<&mut Column> {
        // Columns are built from the same plan: a miss is a bug, reported, not a panic.
        self.leaves
            .get_mut(col)
            .ok_or(Fault::Internal("leaf column"))
    }

    fn push_null_op(&mut self, op: &FieldOp) {
        let n = match &op.conv {
            Conv::Set { bits } => bits.len(),
            _ => 1,
        };
        let col = op.column as usize;
        for c in self.leaves.iter_mut().skip(col).take(n) {
            c.push_null();
        }
    }

    /// Arrays of the block's columns, in Arrow field order; leaves the store empty.
    fn finish(
        &mut self,
        plan: &BlockPlan,
        fields: &[FieldRef],
    ) -> Result<Vec<ArrayRef>, ArrowError> {
        let mut out = Vec::with_capacity(fields.len());
        let mut fields = fields.iter();
        let mut next = || {
            fields
                .next()
                .ok_or_else(|| ArrowError::SchemaError("fewer fields than columns".into()))
        };
        if let Some(ix) = &mut self.entry_index {
            next()?;
            out.push(
                Arc::new(Int32Array::try_new(ScalarBuffer::from(take_vec(ix)), None)?) as ArrayRef,
            );
        }
        for node in &plan.columns {
            let f = next()?;
            out.push(self.finish_node(node, f.data_type())?);
        }
        for (g, gs) in plan.groups.iter().zip(self.groups.iter_mut()) {
            let f = next()?;
            let DataType::List(item) = f.data_type() else {
                return Err(ArrowError::SchemaError(format!(
                    "group {} not a list",
                    g.name
                )));
            };
            let DataType::Struct(sf) = item.data_type() else {
                return Err(ArrowError::SchemaError(format!(
                    "group {} not a struct",
                    g.name
                )));
            };
            let children = gs.child.finish(&g.block, sf)?;
            let values = StructArray::try_new(sf.clone(), children, None)?;
            let nulls = gs.nulls.as_mut().map(|b| NullBuffer::new(take_bits(b)));
            out.push(Arc::new(ListArray::try_new(
                item.clone(),
                take_offsets(&mut gs.offsets)?,
                Arc::new(values),
                nulls,
            )?));
        }
        for c in &mut self.vars {
            let f = next()?;
            out.push(c.finish(f.data_type())?);
        }
        self.rows = 0;
        Ok(out)
    }

    fn finish_node(&mut self, node: &ColumnNode, dt: &DataType) -> Result<ArrayRef, ArrowError> {
        match node {
            ColumnNode::Leaf(c) => self
                .leaves
                .get_mut(*c as usize)
                .ok_or_else(|| ArrowError::SchemaError("leaf out of range".into()))?
                .finish(dt),
            ColumnNode::Struct { index, children } => {
                let DataType::Struct(fs) = dt else {
                    return Err(ArrowError::SchemaError(format!("{dt} is not a struct")));
                };
                let mut arrays = Vec::with_capacity(children.len());
                for (child, f) in children.iter().zip(fs.iter()) {
                    arrays.push(self.finish_node(child, f.data_type())?);
                }
                let nulls = self
                    .structs
                    .get_mut(*index as usize)
                    .and_then(Option::as_mut)
                    .map(|b| NullBuffer::new(take_bits(b)));
                Ok(Arc::new(StructArray::try_new(fs.clone(), arrays, nulls)?))
            }
        }
    }
}

#[inline]
fn push_scalar(c: &mut Column, s: Scalar, p: Primitive, raw: u64) {
    match s {
        Scalar::Float32 => c.push_float(f64::from(f32::from_bits(raw as u32))),
        Scalar::Float64 => c.push_float(f64::from_bits(raw)),
        _ => c.push_int(int_of(p, raw), raw),
    }
}

/// Columns of one op, and an upper bound of the bytes one row appends to them.
fn leaf_columns(op: &FieldOp, cap: usize) -> (Vec<Column>, u64) {
    let nullable = op.nullable;
    let scalar_cost = |s: Scalar| match s {
        Scalar::Int32 | Scalar::Float32 => 4,
        Scalar::Int64 | Scalar::Uint64Long | Scalar::Float64 => 8,
        Scalar::Uint64Decimal => 16,
    };
    match &op.conv {
        Conv::Set { bits } => (
            bits.iter()
                .map(|_| Column::new(Values::Bool(BooleanBufferBuilder::new(cap)), nullable, cap))
                .collect(),
            2 * bits.len() as u64,
        ),
        Conv::Scalar(s) => (
            vec![Column::new(Values::scalar(*s, cap), nullable, cap)],
            1 + scalar_cost(*s),
        ),
        Conv::Timestamp { .. } => (
            vec![Column::new(
                Values::I64(Vec::with_capacity(cap)),
                nullable,
                cap,
            )],
            9,
        ),
        Conv::Chars { .. } => {
            let k = match &op.presence {
                OpPresence::Constant(ConstScalar::Str(s)) => s.len() as u64,
                _ => u64::from(op.len),
            };
            (vec![Column::new(Values::bytes(cap), nullable, cap)], 5 + k)
        }
        Conv::Enum(t) => {
            let longest = t.values.iter().map(|(_, n)| n.len()).max().unwrap_or(0);
            (
                vec![Column::new(Values::bytes(cap), nullable, cap)],
                5 + longest.max(20) as u64,
            )
        }
        Conv::Array(s) => {
            let item_nullable = matches!(op.presence, OpPresence::Optional(_));
            let items = Column::new(Values::scalar(*s, cap), item_nullable, cap);
            (
                vec![Column::new(
                    Values::List {
                        offsets: offsets_with(cap),
                        items: Box::new(items),
                    },
                    nullable,
                    cap,
                )],
                5 + u64::from(op.len) * (1 + scalar_cost(*s)),
            )
        }
    }
}

/// Metadata and `_sbe_*` columns of a template table.
struct MetaStore {
    columns: Vec<Column>,
    version: Vec<i32>,
    block_length: Vec<i32>,
    envelope_index: Option<Vec<i32>>,
}

fn meta_column(c: &MetaColumn, cap: usize) -> Column {
    let values = match c.ty {
        MetaType::Boolean => Values::Bool(BooleanBufferBuilder::new(cap)),
        MetaType::Int32 => Values::I32(Vec::with_capacity(cap)),
        MetaType::Int64 | MetaType::TimestampMicros => Values::I64(Vec::with_capacity(cap)),
        MetaType::Utf8 | MetaType::Binary => Values::bytes(cap),
    };
    Column::new(values, c.nullable, cap)
}

impl MetaStore {
    fn release_peak(&mut self) {
        for c in &mut self.columns {
            c.release_peak();
        }
        release_vec(&mut self.version);
        release_vec(&mut self.block_length);
        if let Some(e) = &mut self.envelope_index {
            release_vec(e);
        }
    }

    fn reserve(&mut self, rows: usize) {
        for c in &mut self.columns {
            c.reserve(rows);
        }
        self.version.reserve(rows);
        self.block_length.reserve(rows);
        if let Some(e) = &mut self.envelope_index {
            e.reserve(rows);
        }
    }

    fn new(metadata: &[MetaColumn], multi: bool, cap: usize) -> Self {
        MetaStore {
            columns: metadata.iter().map(|c| meta_column(c, cap)).collect(),
            version: Vec::with_capacity(cap),
            block_length: Vec::with_capacity(cap),
            envelope_index: multi.then(|| Vec::with_capacity(cap)),
        }
    }

    /// `meta` was checked against the columns by `push`.
    fn push(
        &mut self,
        meta: &[MetaValue<'_>],
        acting: u16,
        block_length: usize,
        envelope_index: u32,
        max: usize,
    ) -> DResult<()> {
        for (c, v) in self.columns.iter_mut().zip(meta) {
            match *v {
                MetaValue::Null => c.push_null(),
                MetaValue::Boolean(b) => c.push_bool(b),
                MetaValue::Int32(i) => c.push_int(i64::from(i), i as u64),
                MetaValue::Int64(i) | MetaValue::TimestampMicros(i) => c.push_int(i, i as u64),
                MetaValue::Utf8(t) => c.push_bytes(t.as_bytes(), max)?,
                MetaValue::Binary(b) => c.push_bytes(b, max)?,
            }
        }
        self.version.push(i32::from(acting));
        self.block_length
            .push(i32::try_from(block_length).unwrap_or(i32::MAX));
        if let Some(e) = &mut self.envelope_index {
            e.push(i32::try_from(envelope_index).unwrap_or(i32::MAX));
        }
        Ok(())
    }

    fn truncate(&mut self, n: usize) {
        for c in &mut self.columns {
            c.truncate(n);
        }
        self.version.truncate(n);
        self.block_length.truncate(n);
        if let Some(e) = &mut self.envelope_index {
            e.truncate(n);
        }
    }

    fn bytes(&self, r: bool) -> usize {
        self.columns.iter().map(|c| c.bytes(r)).sum::<usize>()
            + vec_bytes(&self.version, r)
            + vec_bytes(&self.block_length, r)
            + self.envelope_index.as_ref().map_or(0, |v| vec_bytes(v, r))
    }
}

struct TemplateStore {
    plan: TemplatePlan,
    meta: MetaStore,
    block: BlockStore,
    /// Whether the `capacity` hint was reserved (at the table's first row). Afterwards
    /// `finish` keeps or releases capacity after the batches actually seen.
    reserved: bool,
}

impl TemplateStore {
    /// Built empty: nothing is reserved until the table's first row (`reserve`).
    fn new(plan: TemplatePlan, metadata: &[MetaColumn], multi: bool) -> Self {
        let block = BlockStore::new(&plan.root, 0);
        TemplateStore {
            plan,
            meta: MetaStore::new(metadata, multi, 0),
            block,
            reserved: false,
        }
    }

    fn reserve(&mut self, rows: usize) {
        self.meta.reserve(rows);
        self.block.reserve(rows);
        self.reserved = true;
    }

    /// After a rollback: capacities back near the pending rows.
    fn release_peak(&mut self) {
        self.meta.release_peak();
        self.block.release_peak();
    }

    /// Restores the table to `rows` rows (the metadata are pushed last, so a partial row
    /// only ever has block columns ahead).
    fn truncate(&mut self, rows: usize) {
        self.meta.truncate(rows);
        self.block.truncate(rows);
    }

    fn finish(&mut self) -> Result<RecordBatch, ArrowError> {
        let TemplateStore {
            plan, meta, block, ..
        } = self;
        let schema = plan.schema.clone();
        let fields = schema.fields();
        let rows = block.rows;
        let (Some(head), Some(sbe)) = (
            fields.get(..plan.first_sbe_column),
            fields.get(plan.first_sbe_column..),
        ) else {
            return Err(ArrowError::SchemaError("bad first_sbe_column".into()));
        };
        let i32s = |v: &mut Vec<i32>| -> Result<ArrayRef, ArrowError> {
            Ok(Arc::new(Int32Array::try_new(
                ScalarBuffer::from(take_vec(v)),
                None,
            )?))
        };
        let mut cols: Vec<ArrayRef> = Vec::with_capacity(fields.len());
        for (c, f) in meta.columns.iter_mut().zip(head) {
            cols.push(c.finish(f.data_type())?);
        }
        if cols.len() != meta.columns.len() {
            return Err(ArrowError::SchemaError("metadata columns mismatch".into()));
        }
        cols.push(Arc::new(Int32Array::from(vec![i32::from(plan.id); rows])));
        cols.push(i32s(&mut meta.version)?);
        cols.push(i32s(&mut meta.block_length)?);
        if let Some(e) = &mut meta.envelope_index {
            cols.push(i32s(e)?);
        }
        if cols.len() != head.len() {
            return Err(ArrowError::SchemaError("metadata columns mismatch".into()));
        }
        cols.extend(block.finish(&plan.root, sbe)?);
        RecordBatch::try_new(schema, cols)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SbeMapping;
    use sbe_otf::SbeIr;

    fn decoder() -> SbeColumnar {
        let ir = SbeIr::from_xml(
            r#"<sbe:messageSchema xmlns:sbe="http://fixprotocol.io/2016/sbe" id="1" version="0">
              <types><composite name="messageHeader">
                <type name="blockLength" primitiveType="uint16"/><type name="templateId" primitiveType="uint16"/>
                <type name="schemaId" primitiveType="uint16"/><type name="version" primitiveType="uint16"/>
              </composite></types>
              <sbe:message name="M" id="1"><field name="a" id="1" type="uint8"/></sbe:message>
            </sbe:messageSchema>"#,
        )
        .expect("ir");
        let plan = SbePlan::compile_strict(&ir, &SbeMapping::default()).expect("plan");
        SbeColumnar::new(Arc::new(plan), 4)
    }

    const MSG: [u8; 9] = [1, 0, 1, 0, 1, 0, 0, 0, 42];

    /// After a failed `finish`, the table is empty and usable again.
    #[test]
    fn failed_finish_empties_the_table() {
        let mut dec = decoder();
        let empty = dec.buffered_bytes();
        dec.push(&[], &MSG).expect("push");
        // Corruption only a bug could cause: one leaf column a row ahead.
        dec.stores[0].block.leaves[0].push_null();
        assert!(dec.finish(1).is_err());
        assert_eq!((dec.rows(1), dec.buffered_bytes()), (0, empty));
        dec.push(&[], &MSG).expect("push after the failure");
        let b = dec.finish(1).expect("arrow").expect("row");
        assert_eq!(b.num_rows(), 1);
    }

    /// An inconsistent plan is `Internal`, neither a reject nor `Full`.
    #[test]
    fn plan_inconsistency_is_internal() {
        let mut dec = decoder();
        dec.push(&[], &MSG).expect("push");
        let counters = dec.counters();
        dec.stores[0].block.leaves.clear();
        assert_eq!(
            dec.push(&[], &MSG),
            Err(PushError::Internal(SbeInternalError {
                what: "leaf column"
            }))
        );
        assert_eq!((dec.counters(), dec.rows(1)), (counters, 1));
    }
}
