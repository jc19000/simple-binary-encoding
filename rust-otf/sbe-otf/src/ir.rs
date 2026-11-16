//! Typed, validated intermediate representation of an SBE `messageSchema`.
//!
//! Every offset and length is resolved here (explicit `offset` attributes included), so the
//! plan compiler never has to look at XML again. `ref` and named types are cloned into their
//! use site: an IR node is self-contained.

use std::collections::BTreeMap;

use crate::primitive::{ByteOrder, PrimValue, Primitive};

/// Default header composite name (`headerType` attribute).
pub const DEFAULT_HEADER_TYPE: &str = "messageHeader";
/// Default group dimension composite name (`dimensionType` attribute).
pub const DEFAULT_DIMENSION_TYPE: &str = "groupSizeEncoding";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Presence {
    #[default]
    Required,
    Optional,
    Constant,
}

impl Presence {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "required" => Some(Presence::Required),
            "optional" => Some(Presence::Optional),
            "constant" => Some(Presence::Constant),
            _ => None,
        }
    }
}

/// Attributes shared by every encoding type.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct TypeMeta {
    /// Name at the use site (the `ref` name for a referenced type).
    pub name: String,
    /// Name of the declaration (differs from `name` behind a `ref`).
    pub declared_name: String,
    pub presence: Presence,
    pub since_version: u16,
    pub deprecated: Option<u16>,
    /// Explicit `offset` attribute (inside a composite).
    pub offset_attr: Option<u32>,
    pub semantic_type: Option<String>,
    pub description: Option<String>,
}

/// Value of a constant (`presence="constant"`), never on the wire.
#[derive(Clone, Debug, PartialEq)]
pub enum ConstValue {
    /// Numeric constant.
    Prim(PrimValue),
    /// `char` constant (one or more characters), raw bytes.
    Chars(Vec<u8>),
    /// Constant enum field (`valueRef="Enum.Value"`): symbolic name and raw value.
    Enum { value_name: String, raw: PrimValue },
}

/// `<type>`: a primitive or a fixed array of primitives.
#[derive(Clone, Debug, PartialEq)]
pub struct EncodedType {
    pub meta: TypeMeta,
    pub primitive: Primitive,
    /// Array length (`length`, default 1). 0 only for the `varData` member of a data encoding.
    pub length: u32,
    pub null_value: Option<PrimValue>,
    pub min_value: Option<PrimValue>,
    pub max_value: Option<PrimValue>,
    /// Effective encoding: declared, or `US-ASCII` for `char` (sbe-tool default).
    pub character_encoding: Option<String>,
    pub constant: Option<ConstValue>,
    pub value_ref: Option<String>,
}

impl EncodedType {
    /// `nullValue` attribute or the SBE default of the primitive.
    pub fn effective_null(&self) -> PrimValue {
        self.null_value
            .unwrap_or_else(|| self.primitive.default_null())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ValidValue {
    pub name: String,
    pub value: PrimValue,
    pub since_version: u16,
    pub deprecated: Option<u16>,
    pub description: Option<String>,
}

/// `<enum>`.
#[derive(Clone, Debug, PartialEq)]
pub struct EnumType {
    pub meta: TypeMeta,
    pub encoding: Primitive,
    /// Named `<type>` used as `encodingType`, if any.
    pub encoding_type_name: Option<String>,
    /// Presence of the named encoding type (`Required` for a bare primitive).
    pub encoding_presence: Presence,
    pub null_value: PrimValue,
    pub values: Vec<ValidValue>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub name: String,
    pub bit: u8,
    pub since_version: u16,
    pub deprecated: Option<u16>,
    pub description: Option<String>,
}

/// `<set>` (bitset).
#[derive(Clone, Debug, PartialEq)]
pub struct SetType {
    pub meta: TypeMeta,
    pub encoding: Primitive,
    pub encoding_type_name: Option<String>,
    pub choices: Vec<Choice>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompositeMember {
    /// Offset from the start of the composite (explicit or computed).
    pub offset: u32,
    pub ty: TypeIr,
}

/// `<composite>`.
#[derive(Clone, Debug, PartialEq)]
pub struct CompositeType {
    pub meta: TypeMeta,
    pub members: Vec<CompositeMember>,
    /// Encoded length, explicit offsets included, constants excluded.
    pub encoded_length: u32,
    /// `1 + max(member heights)`: nesting height of the type, bounded by
    /// `SbeLimits::max_depth` at construction (every recursion over the IR relies on it).
    pub height: u32,
}

impl CompositeType {
    pub fn member(&self, name: &str) -> Option<&CompositeMember> {
        self.members.iter().find(|m| m.ty.meta().name == name)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum TypeIr {
    Encoded(EncodedType),
    Enum(EnumType),
    Set(SetType),
    Composite(CompositeType),
}

impl TypeIr {
    pub fn meta(&self) -> &TypeMeta {
        match self {
            TypeIr::Encoded(t) => &t.meta,
            TypeIr::Enum(t) => &t.meta,
            TypeIr::Set(t) => &t.meta,
            TypeIr::Composite(t) => &t.meta,
        }
    }

    pub fn meta_mut(&mut self) -> &mut TypeMeta {
        match self {
            TypeIr::Encoded(t) => &mut t.meta,
            TypeIr::Enum(t) => &mut t.meta,
            TypeIr::Set(t) => &mut t.meta,
            TypeIr::Composite(t) => &mut t.meta,
        }
    }

    /// Nesting height: 1 for a non-composite type.
    pub fn height(&self) -> u32 {
        match self {
            TypeIr::Composite(c) => c.height,
            _ => 1,
        }
    }

    /// Arrow leaf columns of this type (a set has one per choice).
    pub fn leaf_count(&self) -> u64 {
        match self {
            TypeIr::Encoded(_) | TypeIr::Enum(_) => 1,
            TypeIr::Set(s) => s.choices.len().max(1) as u64,
            TypeIr::Composite(c) => c.members.iter().map(|m| m.ty.leaf_count()).sum(),
        }
    }

    /// IR nodes held by this type (enum values and set choices included).
    pub fn node_count(&self) -> u64 {
        match self {
            TypeIr::Encoded(_) => 1,
            TypeIr::Enum(e) => 1 + e.values.len() as u64,
            TypeIr::Set(s) => 1 + s.choices.len() as u64,
            TypeIr::Composite(c) => 1 + c.members.iter().map(|m| m.ty.node_count()).sum::<u64>(),
        }
    }

    /// Bytes taken in a fixed block; 0 for a constant.
    pub fn encoded_length(&self) -> u32 {
        if self.meta().presence == Presence::Constant {
            return 0;
        }
        match self {
            // Bounded by `SbeLimits::max_array_length` at load; saturating as a defence.
            TypeIr::Encoded(t) => t.primitive.size().saturating_mul(t.length),
            TypeIr::Enum(t) => t.encoding.size(),
            TypeIr::Set(t) => t.encoding.size(),
            TypeIr::Composite(t) => t.encoded_length,
        }
    }
}

/// An unsigned length/count field of a header, dimension or data encoding composite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizeField {
    pub offset: u32,
    pub primitive: Primitive,
}

/// `<field>` of a block, resolved.
#[derive(Clone, Debug, PartialEq)]
pub struct FieldIr {
    pub name: String,
    pub id: u16,
    pub type_name: String,
    pub ty: TypeIr,
    /// Offset from the start of the block (explicit or computed).
    pub offset: u32,
    pub offset_attr: Option<u32>,
    /// Effective presence: the field's, else its type's.
    pub presence: Presence,
    /// Effective constant value when `presence == Constant`.
    pub constant: Option<ConstValue>,
    pub value_ref: Option<String>,
    /// `max(field sinceVersion, type sinceVersion)`, as sbe-tool's IR generator.
    pub since_version: u16,
    pub deprecated: Option<u16>,
    /// The field's `semanticType`, else its type's.
    pub semantic_type: Option<String>,
    pub epoch: Option<String>,
    pub time_unit: Option<String>,
    pub description: Option<String>,
    /// Bytes taken in the block (0 for a constant).
    pub encoded_length: u32,
}

/// `field*`, `group*`, `data*` of a message or group entry.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct BlockIr {
    /// Effective block length: `max(blockLength attribute, end of the last field)`.
    pub block_length: u32,
    /// `blockLength` attribute, if any.
    pub block_length_attr: Option<u32>,
    pub fields: Vec<FieldIr>,
    pub groups: Vec<GroupIr>,
    pub data: Vec<DataIr>,
}

impl BlockIr {
    /// Arrow leaf columns of the block, nested groups included (an empty group entry
    /// counts its placeholder column).
    pub fn leaf_count(&self) -> u64 {
        let fields: u64 = self.fields.iter().map(|f| f.ty.leaf_count()).sum();
        let groups: u64 = self
            .groups
            .iter()
            .map(|g| g.block.leaf_count().max(1))
            .sum();
        fields + groups + self.data.len() as u64
    }
}

/// Layout of a group dimension composite (`dimensionType`).
#[derive(Clone, Debug, PartialEq)]
pub struct DimensionIr {
    pub type_name: String,
    pub encoded_length: u32,
    pub block_length: SizeField,
    pub num_in_group: SizeField,
}

/// `<group>`.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupIr {
    pub name: String,
    pub id: u16,
    pub since_version: u16,
    pub deprecated: Option<u16>,
    pub semantic_type: Option<String>,
    pub description: Option<String>,
    pub dimension: DimensionIr,
    pub block: BlockIr,
}

/// `<data>` (variable-length field).
#[derive(Clone, Debug, PartialEq)]
pub struct DataIr {
    pub name: String,
    pub id: u16,
    pub type_name: String,
    pub since_version: u16,
    pub deprecated: Option<u16>,
    pub semantic_type: Option<String>,
    pub description: Option<String>,
    /// `length` member of the data encoding composite.
    pub length: SizeField,
    /// Offset of the `varData` member: the payload starts that far after the encoding start.
    pub data_offset: u32,
    /// `maxValue` of the `length` member, if declared.
    pub max_length: Option<u64>,
    /// `characterEncoding` of the `varData` member: string if set, binary otherwise.
    pub character_encoding: Option<String>,
}

/// `<message>` (template).
#[derive(Clone, Debug, PartialEq)]
pub struct MessageIr {
    pub name: String,
    pub id: u16,
    pub since_version: u16,
    pub deprecated: Option<u16>,
    pub semantic_type: Option<String>,
    pub description: Option<String>,
    pub block: BlockIr,
}

/// Layout of the message header, found by member name in the `headerType` composite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeaderLayout {
    pub size: u32,
    pub block_length: SizeField,
    pub template_id: SizeField,
    pub schema_id: SizeField,
    pub version: SizeField,
}

/// A loaded `sbe:messageSchema`.
#[derive(Clone, Debug, PartialEq)]
pub struct SbeIr {
    pub package: String,
    pub id: u16,
    pub version: u16,
    pub semantic_version: Option<String>,
    pub description: Option<String>,
    pub byte_order: ByteOrder,
    pub header_type: String,
    pub header: CompositeType,
    pub header_layout: HeaderLayout,
    /// Top-level types by name (built-in primitives excluded).
    pub types: BTreeMap<String, TypeIr>,
    pub messages: BTreeMap<u16, MessageIr>,
}
