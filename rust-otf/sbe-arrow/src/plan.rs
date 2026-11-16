//! Flat per-template extraction plans and their Arrow schemas.
//!
//! A plan is compiled once per schema; decoding walks `ops`/`groups`/`var_data` linearly
//! and never looks at the IR. Nothing in a plan is allocated per message: every
//! table (enum names, constants) is built here.
//!
//! Column addressing, per block (message root or group entry), in Arrow field order
//! (fields, then groups, then data):
//! - `FieldOp::column` indexes the block's *leaf* columns, depth-first; a set op writes the
//!   `choices.len()` consecutive leaves starting there;
//! - `StructOp`s (composites and sets), `GroupPlan`s and `VarOp`s are indexed by their
//!   position in their own vector, in the same depth-first order.

use std::collections::BTreeMap;
use std::sync::Arc;

use arrow_schema::{DataType, Field, Fields, Schema, SchemaRef, TimeUnit};

pub use sbe_otf::NewerVersion;
use sbe_otf::envelope::Envelope;
use sbe_otf::ir::*;
use sbe_otf::primitive::{ByteOrder, PrimValue, Primitive};

use crate::error::SbePlanError;

/// Arrow type of `uint64` values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Uint64As {
    /// `decimal(20,0)`: exact.
    #[default]
    Decimal,
    /// `long`: bit reinterpretation, values above `i64::MAX` become negative.
    Long,
}

/// Arrow type of a caller-provided metadata column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetaType {
    Boolean,
    Int32,
    Int64,
    /// `Timestamp(Microsecond, "UTC")`.
    TimestampMicros,
    Utf8,
    Binary,
}

impl MetaType {
    pub fn data_type(self) -> DataType {
        match self {
            MetaType::Boolean => DataType::Boolean,
            MetaType::Int32 => DataType::Int32,
            MetaType::Int64 => DataType::Int64,
            MetaType::TimestampMicros => timestamp_type(),
            MetaType::Utf8 => DataType::Utf8,
            MetaType::Binary => DataType::Binary,
        }
    }
}

/// A metadata column set by the caller for every row decoded from one input buffer (source
/// offset, receive time, partition, key...). Metadata columns come first in every table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetaColumn {
    pub name: String,
    pub ty: MetaType,
    pub nullable: bool,
}

impl MetaColumn {
    pub fn new(name: impl Into<String>, ty: MetaType, nullable: bool) -> Self {
        MetaColumn {
            name: name.into(),
            ty,
            nullable,
        }
    }
}

/// Arrow mapping options of one schema.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct SbeMapping {
    pub uint64: Uint64As,
    /// `semanticType` → unit of the integer on the wire, mapped to `Timestamp(µs, "UTC")`.
    /// Empty by default: no automatic timestamp recognition.
    pub timestamp_hints: BTreeMap<String, TimeUnit>,
    pub envelope: Envelope,
    pub newer_version: NewerVersion,
    /// Caller-provided columns, first in every table (none by default).
    pub metadata: Vec<MetaColumn>,
}

/// Arrow conversion of one scalar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scalar {
    /// int8, int16, int32, uint8, uint16 → `Int32`.
    Int32,
    /// int64, uint32 → `Int64`.
    Int64,
    /// uint64 → `Decimal128(20, 0)`.
    Uint64Decimal,
    /// uint64 → `Int64` (reinterpreted).
    Uint64Long,
    Float32,
    Float64,
}

impl Scalar {
    fn of(p: Primitive, m: &SbeMapping) -> Self {
        match p {
            Primitive::Int8
            | Primitive::Int16
            | Primitive::Int32
            | Primitive::Uint8
            | Primitive::Uint16 => Scalar::Int32,
            // `char` reaches here only as an enum/set encoding, never as a column.
            Primitive::Char => Scalar::Int32,
            Primitive::Int64 | Primitive::Uint32 => Scalar::Int64,
            Primitive::Uint64 => match m.uint64 {
                Uint64As::Decimal => Scalar::Uint64Decimal,
                Uint64As::Long => Scalar::Uint64Long,
            },
            Primitive::Float => Scalar::Float32,
            Primitive::Double => Scalar::Float64,
        }
    }

    pub fn data_type(self) -> DataType {
        match self {
            Scalar::Int32 => DataType::Int32,
            Scalar::Int64 | Scalar::Uint64Long => DataType::Int64,
            Scalar::Uint64Decimal => DataType::Decimal128(20, 0),
            Scalar::Float32 => DataType::Float32,
            Scalar::Float64 => DataType::Float64,
        }
    }
}

/// Symbolic names of an enum, sorted by raw value for a binary search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnumTable {
    /// `(raw wire bits, name)`, sorted by raw bits.
    pub values: Vec<(u64, String)>,
}

impl EnumTable {
    pub fn name_of(&self, raw: u64) -> Option<&str> {
        self.values
            .binary_search_by_key(&raw, |(r, _)| *r)
            .ok()
            .map(|i| self.values[i].1.as_str())
    }
}

/// What a field op produces.
#[derive(Clone, Debug, PartialEq)]
pub enum Conv {
    Scalar(Scalar),
    /// `char` (any length) → `Utf8`, cut at the first NUL; `utf8 == false` means ASCII
    /// (rejected as `bad_utf8` if a byte ≥ 0x80).
    Chars {
        utf8: bool,
    },
    /// Fixed array of a non-`char` primitive → `List<scalar>` of exactly `len` items.
    Array(Scalar),
    /// Enum → `Utf8` symbolic name; unknown values as their decimal number.
    Enum(EnumTable),
    /// Set → `Struct<choice: Boolean>`: bit of each consecutive leaf, in schema order.
    /// Unknown bits are ignored (and counted). A choice whose `sinceVersion` is above the
    /// acting version reads `false`, as sbe-tool (`JavaGenerator.generateChoiceNotPresentCondition`).
    Set {
        bits: Vec<SetBit>,
    },
    /// Integer timestamp (from `SbeMapping::timestamp_hints`) → `Timestamp(µs, "UTC")`.
    Timestamp {
        unit: TimeUnit,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetBit {
    pub bit: u8,
    pub since_version: u16,
}

/// Null detection of an optional op.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NullCheck {
    /// Null if the raw wire bits equal these (`nullValue`, explicit or SBE default).
    Bits(u64),
    /// Null if the float is NaN (SBE default for `float`/`double`).
    NaN,
}

/// Constant column value (nothing on the wire).
#[derive(Clone, Debug, PartialEq)]
pub enum ConstScalar {
    Int(i64),
    UInt(u64),
    Float(f64),
    Str(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum OpPresence {
    Required,
    /// For a scalar, null iff the value matches. For an array (`List` of nullable items),
    /// each matching element is null and the list itself is not. For `Chars`,
    /// null iff the string is empty after the NUL cut.
    Optional(NullCheck),
    Constant(ConstScalar),
}

/// One leaf extraction of a fixed block.
#[derive(Clone, Debug, PartialEq)]
pub struct FieldOp {
    /// Offset from the start of the block.
    pub offset: u32,
    pub prim: Primitive,
    /// Array length (1 for a scalar).
    pub len: u32,
    /// Null when `actingVersion < since_version` (no bytes read). Composite members follow
    /// sbe-tool (`IrGenerator.add(CompositeType)`): a `<type>` member takes
    /// `max(field, enclosing composite)`, an enum/set/composite member `max(field, member)`.
    pub since_version: u16,
    /// End of the enclosing top-level field. With `actingVersion >= since_version`, a wire
    /// block length below it is a malformed message (rejected), whatever `nullable`: a
    /// producer of that version must write these bytes. Ignored for
    /// constants, which are never on the wire.
    pub gate_end: u32,
    pub presence: OpPresence,
    pub conv: Conv,
    pub column: u32,
    pub nullable: bool,
}

/// Validity of a struct column (composite or set).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StructOp {
    pub since_version: u16,
    pub gate_end: u32,
    pub nullable: bool,
}

/// Shape of one Arrow column of a block's fixed part: how leaves and struct validities
/// nest. The decoder fills leaves and structs flat, then assembles arrays along this tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ColumnNode {
    /// Leaf column index (`FieldOp::column`).
    Leaf(u32),
    /// Struct (composite or set): index in `BlockPlan::structs`, then its children.
    Struct {
        index: u32,
        children: Vec<ColumnNode>,
    },
}

/// Fixed block, then repeating groups, then variable-length data.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct BlockPlan {
    /// Block length of the schema (the wire `blockLength` prevails when decoding).
    pub block_length: u32,
    pub ops: Vec<FieldOp>,
    /// One node per `field`, in Arrow order (groups and data follow, one column each).
    pub columns: Vec<ColumnNode>,
    pub structs: Vec<StructOp>,
    pub leaf_count: u32,
    pub groups: Vec<GroupPlan>,
    pub var_data: Vec<VarOp>,
    /// Group entry without any member: its only column is `_sbe_entry`, the 0-based index
    /// of the entry in the group.
    pub entry_index_column: bool,
}

/// Group dimension layout (`dimensionType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DimLayout {
    pub size: u32,
    pub block_length: SizeField,
    pub num_in_group: SizeField,
}

/// Repeating group → `List<Struct<…>>`.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupPlan {
    pub name: String,
    /// Absent (empty list, or null if nullable) when `actingVersion < since_version`.
    pub since_version: u16,
    pub dim: DimLayout,
    pub block: BlockPlan,
    pub nullable: bool,
}

/// Variable-length data → `Utf8` (character encoding declared) or `Binary`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VarOp {
    pub since_version: u16,
    pub len_prim: Primitive,
    pub len_offset: u32,
    /// Payload start, from the start of the data encoding.
    pub data_offset: u32,
    /// `None` = binary; `Some(true)` = UTF-8, `Some(false)` = ASCII.
    pub utf8: Option<bool>,
    pub nullable: bool,
}

/// Plan of one message template, and its target table schema.
#[derive(Clone, Debug, PartialEq)]
pub struct TemplatePlan {
    pub id: u16,
    pub name: String,
    pub since_version: u16,
    pub root: BlockPlan,
    pub schema: SchemaRef,
    /// Index in `schema` of the first SBE column (after the metadata and `_sbe_*` columns).
    pub first_sbe_column: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SbePlan {
    pub schema_id: u16,
    pub schema_version: u16,
    pub byte_order: ByteOrder,
    pub header: HeaderLayout,
    pub envelope: Envelope,
    pub newer_version: NewerVersion,
    /// Caller-provided columns, first in every table.
    pub metadata: Vec<MetaColumn>,
    pub templates: BTreeMap<u16, TemplatePlan>,
    /// Templates refused by the plan compiler: their messages are rejected, the other
    /// templates of the schema are still decoded.
    pub failed: BTreeMap<u16, FailedTemplate>,
}

/// A template the plan compiler refused.
#[derive(Clone, Debug, PartialEq)]
pub struct FailedTemplate {
    pub name: String,
    pub error: SbePlanError,
}

/// Arrow item field name of lists (the Parquet list convention).
pub const LIST_ITEM: &str = "element";
/// Only column of a group entry that has no member.
pub const GROUP_ENTRY_INDEX: &str = "_sbe_entry";
/// Index of the message in its buffer, for a multi-message envelope.
pub const ENVELOPE_INDEX: &str = "_sbe_envelope_index";
/// Prefix of the columns the decoder adds itself; refused for SBE and metadata names.
pub const RESERVED_PREFIX: &str = "_sbe_";

/// Arrow fields of the caller-provided metadata columns.
pub fn metadata_fields(metadata: &[MetaColumn]) -> Vec<Field> {
    metadata
        .iter()
        .map(|c| Field::new(c.name.clone(), c.ty.data_type(), c.nullable))
        .collect()
}

/// `_sbe_*` columns, then `_sbe_envelope_index` for a multi-message envelope.
pub fn sbe_columns(envelope: Envelope) -> Vec<Field> {
    let mut v = vec![
        Field::new("_sbe_template_id", DataType::Int32, false),
        Field::new("_sbe_schema_version", DataType::Int32, false),
        Field::new("_sbe_block_length", DataType::Int32, false),
    ];
    if envelope.is_multi() {
        v.push(Field::new(ENVELOPE_INDEX, DataType::Int32, false));
    }
    v
}

fn timestamp_type() -> DataType {
    DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into()))
}

fn list_of(item: DataType, item_nullable: bool) -> DataType {
    DataType::List(Arc::new(Field::new(LIST_ITEM, item, item_nullable)))
}

impl SbePlan {
    /// Compiles every template independently: a refused template lands in
    /// [`SbePlan::failed`] instead of failing the whole schema. The `Result` carries
    /// schema-wide errors (invalid metadata columns).
    pub fn compile(ir: &SbeIr, m: &SbeMapping) -> Result<Self, SbePlanError> {
        check_metadata(&m.metadata)?;
        let mut templates = BTreeMap::new();
        let mut failed = BTreeMap::new();
        for msg in ir.messages.values() {
            match compile_template(msg, m) {
                Ok(t) => {
                    templates.insert(msg.id, t);
                }
                Err(error) => {
                    failed.insert(
                        msg.id,
                        FailedTemplate {
                            name: msg.name.clone(),
                            error,
                        },
                    );
                }
            }
        }
        Ok(SbePlan {
            schema_id: ir.id,
            schema_version: ir.version,
            byte_order: ir.byte_order,
            header: ir.header_layout,
            envelope: m.envelope,
            newer_version: m.newer_version,
            metadata: m.metadata.clone(),
            templates,
            failed,
        })
    }

    /// As [`SbePlan::compile`], but the first refused template fails the whole schema
    /// (tooling, tests).
    pub fn compile_strict(ir: &SbeIr, m: &SbeMapping) -> Result<Self, SbePlanError> {
        let plan = Self::compile(ir, m)?;
        match plan.failed.values().next() {
            Some(f) => Err(f.error.clone()),
            None => Ok(plan),
        }
    }

    pub fn template(&self, id: u16) -> Option<&TemplatePlan> {
        self.templates.get(&id)
    }

    /// Target Arrow schema of a template, metadata and `_sbe_*` columns included.
    pub fn arrow_schema(&self, template: u16) -> Option<SchemaRef> {
        self.templates.get(&template).map(|t| t.schema.clone())
    }
}

fn compile_template(msg: &MessageIr, m: &SbeMapping) -> Result<TemplatePlan, SbePlanError> {
    check_ident("messageSchema", &msg.name)?;
    let mut c = Compiler {
        m,
        path: msg.name.clone(),
    };
    let (root, fields) = c.block(&msg.block, msg.since_version)?;
    let mut columns = metadata_fields(&m.metadata);
    columns.extend(sbe_columns(m.envelope));
    let first_sbe_column = columns.len();
    for f in &fields {
        let reserved = f.name().starts_with(RESERVED_PREFIX)
            || m.metadata
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(f.name()));
        if reserved {
            return Err(SbePlanError::ReservedColumn {
                template: msg.name.clone(),
                column: f.name().clone(),
            });
        }
    }
    columns.extend(fields);
    check_case(&msg.name, &columns)?;
    Ok(TemplatePlan {
        id: msg.id,
        name: msg.name.clone(),
        since_version: msg.since_version,
        root,
        schema: Arc::new(Schema::new(columns)),
        first_sbe_column,
    })
}

struct Compiler<'a> {
    m: &'a SbeMapping,
    path: String,
}

/// Version and length gate inherited from a top-level field.
#[derive(Clone, Copy)]
struct Gate {
    since: u16,
    /// Version of the top-level field (sbe-tool's `field.sinceVersion()` for members).
    field_since: u16,
    end: u32,
    nullable: bool,
}

impl Compiler<'_> {
    fn block(
        &mut self,
        b: &BlockIr,
        parent_since: u16,
    ) -> Result<(BlockPlan, Vec<Field>), SbePlanError> {
        let mut plan = BlockPlan {
            block_length: b.block_length,
            ..BlockPlan::default()
        };
        let mut fields = Vec::with_capacity(b.fields.len() + b.groups.len() + b.data.len());
        for f in &b.fields {
            let since = f.since_version.max(parent_since);
            let gate = Gate {
                since,
                field_since: since,
                end: f.offset.saturating_add(f.encoded_length),
                nullable: since > parent_since,
            };
            let saved = self.path.len();
            self.path.push('.');
            self.path.push_str(&f.name);
            let (dt, node) = match &f.constant {
                Some(k) => self.constant(&mut plan, f, k, gate)?,
                None => self.typed(
                    &mut plan,
                    &f.ty,
                    f.offset,
                    f.presence,
                    f.semantic_type.as_deref(),
                    gate,
                )?,
            };
            self.path.truncate(saved);
            plan.columns.push(node);
            let nullable =
                gate.nullable || (f.constant.is_none() && column_nullable(&f.ty, f.presence));
            fields.push(Field::new(f.name.clone(), dt, nullable));
        }
        for g in &b.groups {
            let since = g.since_version.max(parent_since);
            let saved = self.path.len();
            self.path.push('.');
            self.path.push_str(&g.name);
            let (mut block, mut item_fields) = self.block(&g.block, since)?;
            if item_fields.is_empty() {
                // Parquet cannot store an empty struct: an entry without members gets its
                // index in the group as only column.
                item_fields.push(Field::new(GROUP_ENTRY_INDEX, DataType::Int32, false));
                block.entry_index_column = true;
            }
            self.path.truncate(saved);
            let nullable = since > parent_since;
            fields.push(Field::new(
                g.name.clone(),
                list_of(DataType::Struct(Fields::from(item_fields)), false),
                nullable,
            ));
            plan.groups.push(GroupPlan {
                name: g.name.clone(),
                since_version: since,
                dim: DimLayout {
                    size: g.dimension.encoded_length,
                    block_length: g.dimension.block_length,
                    num_in_group: g.dimension.num_in_group,
                },
                block,
                nullable,
            });
        }
        for d in &b.data {
            let since = d.since_version.max(parent_since);
            let utf8 = match &d.character_encoding {
                None => None,
                Some(e) => Some(self.encoding(e, &d.name)?),
            };
            let nullable = since > parent_since;
            let dt = if utf8.is_some() {
                DataType::Utf8
            } else {
                DataType::Binary
            };
            fields.push(Field::new(d.name.clone(), dt, nullable));
            plan.var_data.push(VarOp {
                since_version: since,
                len_prim: d.length.primitive,
                len_offset: d.length.offset,
                data_offset: d.data_offset,
                utf8,
                nullable,
            });
        }
        self.check_case(&fields)?;
        Ok((plan, fields))
    }

    /// Many query engines resolve names case-insensitively: two names of one struct
    /// differing only by case are refused.
    fn check_case(&self, fields: &[Field]) -> Result<(), SbePlanError> {
        check_case(&self.path, fields)
    }

    fn encoding(&self, e: &str, member: &str) -> Result<bool, SbePlanError> {
        match e.to_ascii_uppercase().replace('_', "-").as_str() {
            "UTF-8" | "UTF8" => Ok(true),
            "US-ASCII" | "ASCII" => Ok(false),
            _ => Err(SbePlanError::UnsupportedCharacterEncoding {
                path: format!("{}.{member}", self.path),
                encoding: e.to_owned(),
            }),
        }
    }

    fn leaf(plan: &mut BlockPlan, op: FieldOp) -> ColumnNode {
        let column = op.column;
        plan.leaf_count += match &op.conv {
            Conv::Set { bits } => bits.len() as u32,
            _ => 1,
        };
        plan.ops.push(op);
        ColumnNode::Leaf(column)
    }

    fn push_struct(plan: &mut BlockPlan, op: StructOp) -> u32 {
        plan.structs.push(op);
        plan.structs.len() as u32 - 1
    }

    fn constant(
        &mut self,
        plan: &mut BlockPlan,
        f: &FieldIr,
        k: &ConstValue,
        gate: Gate,
    ) -> Result<(DataType, ColumnNode), SbePlanError> {
        let (prim, len) = match &f.ty {
            TypeIr::Encoded(t) => (t.primitive, t.length),
            TypeIr::Enum(e) => (e.encoding, 1),
            _ => (Primitive::Uint8, 1),
        };
        let (value, conv, dt) = const_column(k, prim, self.m);
        let node = Self::leaf(
            plan,
            FieldOp {
                offset: f.offset,
                prim,
                len,
                since_version: gate.since,
                gate_end: gate.end,
                presence: OpPresence::Constant(value),
                conv,
                column: plan.leaf_count,
                nullable: gate.nullable,
            },
        );
        Ok((dt, node))
    }

    /// Ops of a non-constant field or composite member at `offset` (from the block start).
    fn typed(
        &mut self,
        plan: &mut BlockPlan,
        ty: &TypeIr,
        offset: u32,
        presence: Presence,
        semantic_type: Option<&str>,
        gate: Gate,
    ) -> Result<(DataType, ColumnNode), SbePlanError> {
        match ty {
            TypeIr::Encoded(t) => {
                if let Some(k) = &t.constant {
                    return self.constant_member(plan, t, k, offset, gate);
                }
                let optional = presence == Presence::Optional;
                let null = optional.then(|| null_check(t.primitive, t.effective_null()));
                let hint = semantic_type
                    .or(t.meta.semantic_type.as_deref())
                    .and_then(|s| self.m.timestamp_hints.get(s));
                let (conv, dt) = if t.primitive == Primitive::Char {
                    let utf8 = match &t.character_encoding {
                        Some(e) => self.encoding(e, &t.meta.name)?,
                        None => false,
                    };
                    (Conv::Chars { utf8 }, DataType::Utf8)
                } else if let Some(unit) = hint {
                    if t.length != 1 || !matches!(t.primitive, Primitive::Int64 | Primitive::Uint64)
                    {
                        return Err(SbePlanError::BadTimestampHint {
                            path: self.path.clone(),
                        });
                    }
                    (Conv::Timestamp { unit: *unit }, timestamp_type())
                } else if t.length == 1 {
                    let s = Scalar::of(t.primitive, self.m);
                    (Conv::Scalar(s), s.data_type())
                } else {
                    let s = Scalar::of(t.primitive, self.m);
                    (Conv::Array(s), list_of(s.data_type(), optional))
                };
                let node = Self::leaf(
                    plan,
                    FieldOp {
                        offset,
                        prim: t.primitive,
                        len: t.length,
                        since_version: gate.since,
                        gate_end: gate.end,
                        presence: null.map_or(OpPresence::Required, OpPresence::Optional),
                        conv,
                        column: plan.leaf_count,
                        nullable: gate.nullable || column_nullable(ty, presence),
                    },
                );
                Ok((dt, node))
            }
            TypeIr::Enum(e) => {
                // sbe-tool maps the enum nullValue to `NULL_VAL` whatever the presence
                // (`JavaGenerator.generateEnumLookupMethod`), and marks
                // the enum optional when the type or its encoding type is
                // (`IrGenerator.add(EnumType)`). We map
                // `NULL_VAL` as null: every enum column is nullable.
                let _ = presence;
                // A duplicate raw value keeps its last name (sbe-tool value map); the
                // validValue `sinceVersion` has no effect on decoding, as in sbe-tool's
                // generated `get`.
                let by_raw: BTreeMap<u64, String> = e
                    .values
                    .iter()
                    .map(|v| (e.encoding.raw_bits(v.value), v.name.clone()))
                    .collect();
                let values: Vec<(u64, String)> = by_raw.into_iter().collect();
                let node = Self::leaf(
                    plan,
                    FieldOp {
                        offset,
                        prim: e.encoding,
                        len: 1,
                        since_version: gate.since,
                        gate_end: gate.end,
                        presence: OpPresence::Optional(null_check(e.encoding, e.null_value)),
                        conv: Conv::Enum(EnumTable { values }),
                        column: plan.leaf_count,
                        nullable: true,
                    },
                );
                Ok((DataType::Utf8, node))
            }
            TypeIr::Set(s) => {
                let index = Self::push_struct(
                    plan,
                    StructOp {
                        since_version: gate.since,
                        gate_end: gate.end,
                        nullable: gate.nullable,
                    },
                );
                let children: Vec<Field> = s
                    .choices
                    .iter()
                    .map(|c| Field::new(c.name.clone(), DataType::Boolean, gate.nullable))
                    .collect();
                self.check_case(&children)?;
                let first = plan.leaf_count;
                Self::leaf(
                    plan,
                    FieldOp {
                        offset,
                        prim: s.encoding,
                        len: 1,
                        since_version: gate.since,
                        gate_end: gate.end,
                        presence: OpPresence::Required,
                        conv: Conv::Set {
                            bits: s
                                .choices
                                .iter()
                                .map(|c| SetBit {
                                    bit: c.bit,
                                    since_version: c.since_version,
                                })
                                .collect(),
                        },
                        column: plan.leaf_count,
                        nullable: gate.nullable,
                    },
                );
                let leaves = (first..plan.leaf_count).map(ColumnNode::Leaf).collect();
                Ok((
                    DataType::Struct(Fields::from(children)),
                    ColumnNode::Struct {
                        index,
                        children: leaves,
                    },
                ))
            }
            TypeIr::Composite(c) => {
                let index = Self::push_struct(
                    plan,
                    StructOp {
                        since_version: gate.since,
                        gate_end: gate.end,
                        nullable: gate.nullable,
                    },
                );
                let mut children = Vec::with_capacity(c.members.len());
                let mut nodes = Vec::with_capacity(c.members.len());
                for mem in &c.members {
                    let mt = &mem.ty;
                    let own = match mt {
                        TypeIr::Encoded(_) => c.meta.since_version,
                        _ => mt.meta().since_version,
                    };
                    let since = gate.field_since.max(own);
                    let gate = Gate {
                        since,
                        nullable: gate.nullable || since > gate.field_since,
                        ..gate
                    };
                    let saved = self.path.len();
                    self.path.push('.');
                    self.path.push_str(&mt.meta().name);
                    let (dt, node) = self.typed(
                        plan,
                        mt,
                        offset.saturating_add(mem.offset),
                        mt.meta().presence,
                        mt.meta().semantic_type.as_deref(),
                        gate,
                    )?;
                    self.path.truncate(saved);
                    nodes.push(node);
                    let constant = mt.meta().presence == Presence::Constant;
                    children.push(Field::new(
                        mt.meta().name.clone(),
                        dt,
                        !constant && (gate.nullable || column_nullable(mt, mt.meta().presence)),
                    ));
                }
                self.check_case(&children)?;
                Ok((
                    DataType::Struct(Fields::from(children)),
                    ColumnNode::Struct {
                        index,
                        children: nodes,
                    },
                ))
            }
        }
    }

    fn constant_member(
        &mut self,
        plan: &mut BlockPlan,
        t: &EncodedType,
        k: &ConstValue,
        offset: u32,
        gate: Gate,
    ) -> Result<(DataType, ColumnNode), SbePlanError> {
        let (value, conv, dt) = const_column(k, t.primitive, self.m);
        let node = Self::leaf(
            plan,
            FieldOp {
                offset,
                prim: t.primitive,
                len: t.length,
                since_version: gate.since,
                gate_end: gate.end,
                presence: OpPresence::Constant(value),
                conv,
                column: plan.leaf_count,
                // A constant inside a present composite is never null.
                nullable: false,
            },
        );
        Ok((dt, node))
    }
}

/// Whether the column itself (not a version gate) can be null: enums always (sbe-tool
/// `NULL_VAL`, see `Compiler::typed`), optional scalars and `char` strings. An optional
/// non-`char` array is a non-null list of nullable items.
fn column_nullable(ty: &TypeIr, presence: Presence) -> bool {
    match ty {
        TypeIr::Enum(_) => true,
        TypeIr::Encoded(t) => {
            presence == Presence::Optional && (t.length == 1 || t.primitive == Primitive::Char)
        }
        TypeIr::Set(_) | TypeIr::Composite(_) => false,
    }
}

/// Names that become table or column names must be identifiers. They are refused rather
/// than normalised: query engines read `.` as a path separator, Parquet tools mishandle
/// spaces and control characters, and a normalisation would create collisions and break
/// any name-based schema evolution, which matches columns against SBE names.
fn check_ident(path: &str, name: &str) -> Result<(), SbePlanError> {
    let mut chars = name.chars();
    let ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if ok {
        Ok(())
    } else {
        Err(SbePlanError::BadName {
            path: path.to_owned(),
            name: name.to_owned(),
        })
    }
}

fn check_metadata(metadata: &[MetaColumn]) -> Result<(), SbePlanError> {
    for c in metadata {
        check_ident("metadata", &c.name)?;
        if c.name.starts_with(RESERVED_PREFIX) {
            return Err(SbePlanError::ReservedColumn {
                template: "metadata".to_owned(),
                column: c.name.clone(),
            });
        }
    }
    check_case("metadata", &metadata_fields(metadata))
}

fn check_case(path: &str, fields: &[Field]) -> Result<(), SbePlanError> {
    let mut seen: BTreeMap<String, &str> = BTreeMap::new();
    for f in fields {
        check_ident(path, f.name())?;
        if let Some(prev) = seen.insert(f.name().to_lowercase(), f.name()) {
            return Err(SbePlanError::CaseCollision {
                path: path.to_owned(),
                a: prev.to_owned(),
                b: f.name().clone(),
            });
        }
    }
    Ok(())
}

fn null_check(p: Primitive, null: PrimValue) -> NullCheck {
    match null {
        PrimValue::Float(f) if f.is_nan() => NullCheck::NaN,
        v => NullCheck::Bits(p.raw_bits(v)),
    }
}

fn const_column(k: &ConstValue, prim: Primitive, m: &SbeMapping) -> (ConstScalar, Conv, DataType) {
    match k {
        ConstValue::Chars(b) => (
            ConstScalar::Str(String::from_utf8_lossy(b).into_owned()),
            Conv::Chars { utf8: false },
            DataType::Utf8,
        ),
        ConstValue::Enum { value_name, raw } => (
            ConstScalar::Str(value_name.clone()),
            Conv::Enum(EnumTable {
                values: vec![(prim.raw_bits(*raw), value_name.clone())],
            }),
            DataType::Utf8,
        ),
        ConstValue::Prim(v) => {
            let s = Scalar::of(prim, m);
            let value = match *v {
                PrimValue::Int(i) => ConstScalar::Int(i),
                PrimValue::UInt(u) => ConstScalar::UInt(u),
                PrimValue::Float(f) => ConstScalar::Float(f),
            };
            (value, Conv::Scalar(s), s.data_type())
        }
    }
}
