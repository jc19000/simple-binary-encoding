use std::collections::BTreeMap;
use std::time::Instant;

use arrow_schema::{DataType, TimeUnit};

use sbe_otf::{Envelope, Primitive, SbeIr};

use crate::error::SbePlanError;
use crate::plan::*;

const STD_TYPES: &str = r#"
    <composite name="messageHeader">
        <type name="blockLength" primitiveType="uint16"/>
        <type name="templateId" primitiveType="uint16"/>
        <type name="schemaId" primitiveType="uint16"/>
        <type name="version" primitiveType="uint16"/>
    </composite>
    <composite name="groupSizeEncoding">
        <type name="blockLength" primitiveType="uint16"/>
        <type name="numInGroup" primitiveType="uint16"/>
    </composite>
    <composite name="varStringEncoding">
        <type name="length" primitiveType="uint16"/>
        <type name="varData" primitiveType="uint8" length="0" characterEncoding="UTF-8"/>
    </composite>
    <composite name="varDataEncoding">
        <type name="length" primitiveType="uint32"/>
        <type name="varData" primitiveType="uint8" length="0"/>
    </composite>"#;

fn ir(types: &str, messages: &str) -> SbeIr {
    let xml = format!(
        r#"<sbe:messageSchema xmlns:sbe="http://fixprotocol.io/2016/sbe" id="5" version="1">
             <types>{STD_TYPES}{types}</types>{messages}</sbe:messageSchema>"#
    );
    match SbeIr::from_xml(&xml) {
        Ok(ir) => ir,
        Err(e) => panic!("{e}"),
    }
}

fn plan(ir: &SbeIr, m: &SbeMapping) -> SbePlan {
    match SbePlan::compile_strict(ir, m) {
        Ok(p) => p,
        Err(e) => panic!("{e}"),
    }
}

const TYPES: &str = r#"
    <enum name="Side" encodingType="char"><validValue name="BUY">B</validValue><validValue name="SELL">S</validValue></enum>
    <set name="Flags" encodingType="uint8"><choice name="a">0</choice><choice name="b">3</choice></set>
    <type name="Qty" primitiveType="uint32" presence="optional"/>
    <type name="Px" primitiveType="double" presence="optional"/>
    <type name="Sym" primitiveType="char" length="8"/>
    <type name="Nums" primitiveType="int16" length="3"/>
    <composite name="Dec">
        <type name="mantissa" primitiveType="int64"/>
        <type name="exponent" primitiveType="int8" presence="constant">-4</type>
    </composite>"#;

const MSG: &str = r#"
    <sbe:message name="Order" id="9">
        <field name="id" id="1" type="uint64"/>
        <field name="side" id="2" type="Side"/>
        <field name="flags" id="3" type="Flags"/>
        <field name="qty" id="4" type="Qty"/>
        <field name="px" id="5" type="Px"/>
        <field name="sym" id="6" type="Sym"/>
        <field name="nums" id="7" type="Nums"/>
        <field name="price" id="8" type="Dec"/>
        <field name="late" id="9" type="int32" sinceVersion="1"/>
        <group name="legs" id="10">
            <field name="ratio" id="11" type="uint8"/>
            <group name="fills" id="12" sinceVersion="1"><field name="q" id="13" type="int32"/></group>
            <data name="note" id="14" type="varStringEncoding"/>
        </group>
        <data name="text" id="15" type="varStringEncoding"/>
        <data name="blob" id="16" type="varDataEncoding" sinceVersion="1"/>
    </sbe:message>"#;

#[test]
fn compiles_flat_ops_and_arrow_schema() {
    let ir = ir(TYPES, MSG);
    let p = plan(&ir, &SbeMapping::default());
    assert_eq!((p.schema_id, p.schema_version, p.header.size), (5, 1, 8));
    let t = p.template(9).expect("template");
    let ops = &t.root.ops;
    // id, side, flags, qty, px, sym, nums, mantissa, exponent, late
    assert_eq!(ops.len(), 10);
    assert_eq!(t.root.leaf_count, 11, "set takes one leaf per choice");
    assert_eq!(
        ops.iter().map(|o| o.offset).collect::<Vec<_>>(),
        [0, 8, 9, 10, 14, 22, 30, 36, 44, 44]
    );
    assert_eq!(
        ops.iter().map(|o| o.column).collect::<Vec<_>>(),
        [0, 1, 2, 4, 5, 6, 7, 8, 9, 10]
    );
    assert_eq!(ops[0].conv, Conv::Scalar(Scalar::Uint64Decimal));
    let Conv::Enum(e) = &ops[1].conv else {
        panic!()
    };
    assert_eq!(
        (e.name_of(u64::from(b'S')), e.name_of(0)),
        (Some("SELL"), None)
    );
    let bit = |bit| SetBit {
        bit,
        since_version: 0,
    };
    assert_eq!(
        ops[2].conv,
        Conv::Set {
            bits: vec![bit(0), bit(3)]
        }
    );
    assert_eq!(
        ops[3].presence,
        OpPresence::Optional(NullCheck::Bits(0xFFFF_FFFF))
    );
    assert_eq!(ops[3].conv, Conv::Scalar(Scalar::Int64));
    assert_eq!(ops[4].presence, OpPresence::Optional(NullCheck::NaN));
    assert_eq!(ops[5].conv, Conv::Chars { utf8: false });
    assert_eq!(
        (ops[6].conv.clone(), ops[6].len),
        (Conv::Array(Scalar::Int32), 3)
    );
    assert_eq!(ops[8].presence, OpPresence::Constant(ConstScalar::Int(-4)));
    assert_eq!(
        (ops[9].since_version, ops[9].nullable, ops[9].gate_end),
        (1, true, 48)
    );
    assert!(!ops[0].nullable);
    assert_eq!(t.root.structs.len(), 2);
    assert_eq!(t.root.block_length, 48);

    let legs = &t.root.groups[0];
    assert_eq!(
        (legs.dim.size, legs.block.block_length, legs.nullable),
        (4, 1, false)
    );
    assert_eq!(
        (
            legs.block.groups[0].since_version,
            legs.block.groups[0].nullable
        ),
        (1, true)
    );
    assert_eq!(legs.block.var_data[0].utf8, Some(true));
    let vd = &t.root.var_data;
    assert_eq!(
        (vd[0].len_prim, vd[0].data_offset, vd[0].nullable),
        (Primitive::Uint16, 2, false)
    );
    assert_eq!(
        (vd[1].utf8, vd[1].since_version, vd[1].nullable),
        (None, 1, true)
    );

    let s = p.arrow_schema(9).expect("schema");
    assert_eq!(t.first_sbe_column, 3);
    assert_eq!(s.field(0).name(), "_sbe_template_id");
    assert!(s.field_with_name(ENVELOPE_INDEX).is_err());
    let names: Vec<_> = s.fields()[3..].iter().map(|f| f.name().as_str()).collect();
    assert_eq!(
        names,
        [
            "id", "side", "flags", "qty", "px", "sym", "nums", "price", "late", "legs", "text",
            "blob"
        ]
    );
    assert_eq!(
        s.field_with_name("id").map(|f| f.data_type().clone()).ok(),
        Some(DataType::Decimal128(20, 0))
    );
    let DataType::List(item) = s.field_with_name("legs").expect("legs").data_type() else {
        panic!()
    };
    let DataType::Struct(leg) = item.data_type() else {
        panic!()
    };
    assert_eq!(item.name(), LIST_ITEM);
    assert_eq!(
        leg.iter().map(|f| f.name().as_str()).collect::<Vec<_>>(),
        ["ratio", "fills", "note"]
    );
    assert!(leg[1].is_nullable());
    assert_eq!(
        s.field_with_name("blob").expect("blob").data_type(),
        &DataType::Binary
    );
}

#[test]
fn mapping_options() {
    let ir = ir(
        r#"<type name="Ts" primitiveType="uint64" semanticType="UTCTimestamp"/>"#,
        r#"<sbe:message name="M" id="1"><field name="u" id="1" type="uint64"/><field name="ts" id="2" type="Ts"/></sbe:message>"#,
    );
    let m = SbeMapping {
        uint64: Uint64As::Long,
        timestamp_hints: BTreeMap::from([("UTCTimestamp".to_owned(), TimeUnit::Nanosecond)]),
        envelope: Envelope::U16_DEFAULT,
        newer_version: NewerVersion::Tolerate,
        metadata: vec![
            MetaColumn::new("offset", MetaType::Int64, false),
            MetaColumn::new("key", MetaType::Binary, true),
        ],
    };
    let p = plan(&ir, &m);
    let t = p.template(1).expect("template");
    assert_eq!(t.root.ops[0].conv, Conv::Scalar(Scalar::Uint64Long));
    assert_eq!(
        t.root.ops[1].conv,
        Conv::Timestamp {
            unit: TimeUnit::Nanosecond
        }
    );
    let s = p.arrow_schema(1).expect("schema");
    let names: Vec<_> = s.fields().iter().map(|f| f.name().as_str()).collect();
    assert_eq!(
        names,
        [
            "offset",
            "key",
            "_sbe_template_id",
            "_sbe_schema_version",
            "_sbe_block_length",
            ENVELOPE_INDEX,
            "u",
            "ts"
        ]
    );
    assert_eq!(t.first_sbe_column, 6);
    assert!(s.field(1).is_nullable() && !s.field(0).is_nullable());
    assert_eq!(
        s.field_with_name(ENVELOPE_INDEX)
            .map(|f| f.data_type().clone())
            .ok(),
        Some(DataType::Int32)
    );
    assert_eq!(
        s.field_with_name("u").expect("u").data_type(),
        &DataType::Int64
    );
    assert!(matches!(
        s.field_with_name("ts").expect("ts").data_type(),
        DataType::Timestamp(TimeUnit::Microsecond, Some(_))
    ));
    assert_eq!(p.envelope, Envelope::U16_DEFAULT);

    let bad = ir_hint_on_int32();
    assert!(matches!(
        SbePlan::compile_strict(&bad, &m),
        Err(SbePlanError::BadTimestampHint { .. })
    ));
}

fn ir_hint_on_int32() -> SbeIr {
    ir(
        r#"<type name="Ts" primitiveType="int32" semanticType="UTCTimestamp"/>"#,
        r#"<sbe:message name="M" id="1"><field name="ts" id="1" type="Ts"/></sbe:message>"#,
    )
}

#[test]
fn refuses_reserved_columns_and_unknown_encodings() {
    let r = ir(
        "",
        r#"<sbe:message name="M" id="1"><field name="_sbe_offset" id="1" type="int64"/>
             <field name="Source" id="2" type="int64"/></sbe:message>"#,
    );
    assert!(matches!(
        SbePlan::compile_strict(&r, &SbeMapping::default()),
        Err(SbePlanError::ReservedColumn { .. })
    ));
    let ok = ir(
        "",
        r#"<sbe:message name="M" id="1"><field name="Source" id="2" type="int64"/></sbe:message>"#,
    );
    let with_meta = |metadata: Vec<MetaColumn>| {
        SbePlan::compile_strict(
            &ok,
            &SbeMapping {
                metadata,
                ..SbeMapping::default()
            },
        )
    };
    // A metadata column shadowing an SBE field (case-insensitively).
    assert!(matches!(
        with_meta(vec![MetaColumn::new("source", MetaType::Utf8, false)]),
        Err(SbePlanError::ReservedColumn { .. })
    ));
    // Metadata names: identifiers, outside `_sbe_`, unique.
    for bad in [
        vec![MetaColumn::new("_sbe_x", MetaType::Int32, false)],
        vec![MetaColumn::new("a b", MetaType::Int32, false)],
        vec![
            MetaColumn::new("ts", MetaType::Int32, false),
            MetaColumn::new("TS", MetaType::Int32, false),
        ],
    ] {
        assert!(with_meta(bad.clone()).is_err(), "{bad:?}");
    }
    assert!(
        with_meta(vec![MetaColumn::new(
            "received",
            MetaType::TimestampMicros,
            false
        )])
        .is_ok()
    );
    let e = ir(
        r#"<type name="L" primitiveType="char" length="4" characterEncoding="ISO-8859-1"/>"#,
        r#"<sbe:message name="M" id="1"><field name="s" id="1" type="L"/></sbe:message>"#,
    );
    assert!(matches!(
        SbePlan::compile_strict(&e, &SbeMapping::default()),
        Err(SbePlanError::UnsupportedCharacterEncoding { .. })
    ));
}

/// Large schemas carry about 100 templates; the plan is indexed by templateId.
#[test]
fn hundred_templates_compile_fast() {
    let mut msgs = String::new();
    for i in 1..=100 {
        msgs.push_str(&format!(
            r#"<sbe:message name="T{i}" id="{i}">
                 <field name="a" id="1" type="uint64"/><field name="b" id="2" type="int32"/>
                 <field name="c" id="3" type="double"/><field name="d" id="4" type="char"/>
                 <group name="g" id="5"><field name="x" id="6" type="int64"/><field name="y" id="7" type="uint16"/>
                   <group name="h" id="8"><field name="z" id="9" type="uint8"/></group></group>
                 <data name="s" id="10" type="varStringEncoding"/>
               </sbe:message>"#
        ));
    }
    let start = Instant::now();
    let ir = ir("", &msgs);
    let parsed = start.elapsed();
    let p = plan(&ir, &SbeMapping::default());
    let total = start.elapsed();
    eprintln!("100 templates: parse {parsed:?}, parse+plan {total:?}");
    assert_eq!(p.templates.len(), 100);
    assert_eq!(p.template(42).map(|t| t.name.as_str()), Some("T42"));
    assert!(total.as_secs() < 5, "{total:?}");
}

/// sbe-tool maps an enum's nullValue to `NULL_VAL` whatever its presence, and an
/// optional named encoding type makes the enum optional: both map to nullable columns.
#[test]
fn enums_are_nullable_like_sbe_tool_null_val() {
    let ir = ir(
        r#"<type name="u8_t" primitiveType="uint8" presence="optional" nullValue="255"/>
           <enum name="Opt" encodingType="u8_t"><validValue name="A">1</validValue></enum>
           <enum name="Req" encodingType="uint8"><validValue name="B">2</validValue></enum>"#,
        r#"<sbe:message name="M" id="1"><field name="o" id="1" type="Opt"/><field name="r" id="2" type="Req"/></sbe:message>"#,
    );
    let sbe_otf::ir::TypeIr::Enum(e) = &ir.types["Opt"] else {
        panic!()
    };
    assert_eq!(e.encoding_presence, sbe_otf::ir::Presence::Optional);
    let p = plan(&ir, &SbeMapping::default());
    let t = p.template(1).expect("template");
    for op in &t.root.ops {
        assert_eq!(op.presence, OpPresence::Optional(NullCheck::Bits(255)));
        assert!(op.nullable);
    }
    let s = p.arrow_schema(1).expect("schema");
    assert!(s.field_with_name("o").expect("o").is_nullable());
    assert!(s.field_with_name("r").expect("r").is_nullable());
}

/// An optional array is a non-null list of nullable items; an optional `char`
/// array stays a nullable string.
#[test]
fn optional_arrays_have_nullable_items() {
    let ir = ir(
        r#"<type name="Arr" primitiveType="int32" length="3" presence="optional"/>
           <type name="Txt" primitiveType="char" length="4" presence="optional"/>"#,
        r#"<sbe:message name="M" id="1"><field name="a" id="1" type="Arr"/><field name="t" id="2" type="Txt"/></sbe:message>"#,
    );
    let p = plan(&ir, &SbeMapping::default());
    let t = p.template(1).expect("template");
    assert_eq!(
        t.root.ops[0].presence,
        OpPresence::Optional(NullCheck::Bits(0x8000_0000))
    );
    assert!(!t.root.ops[0].nullable);
    assert!(t.root.ops[1].nullable);
    let s = p.arrow_schema(1).expect("schema");
    let a = s.field_with_name("a").expect("a");
    assert!(!a.is_nullable());
    let DataType::List(item) = a.data_type() else {
        panic!()
    };
    assert!(item.is_nullable());
    assert!(s.field_with_name("t").expect("t").is_nullable());
}

/// Composite members follow sbe-tool's version rule.
#[test]
fn composite_member_versions_follow_sbe_tool() {
    let ir = ir(
        r#"<enum name="E" encodingType="uint8"><validValue name="A">1</validValue></enum>
           <set name="S" encodingType="uint8"><choice name="x">0</choice><choice name="y" sinceVersion="1">1</choice></set>
           <composite name="C">
             <type name="t" primitiveType="int32" sinceVersion="1"/>
             <ref name="e" type="E" sinceVersion="1"/>
             <ref name="s" type="S"/>
           </composite>"#,
        r#"<sbe:message name="M" id="1"><field name="c" id="1" type="C"/></sbe:message>"#,
    );
    let p = plan(&ir, &SbeMapping::default());
    let ops = &p.template(1).expect("template").root.ops;
    // <type> member: max(field 0, composite 0) = 0, its own sinceVersion is ignored.
    assert_eq!((ops[0].since_version, ops[0].nullable), (0, false));
    // enum member through a versioned ref: max(field, member) = 1.
    assert_eq!((ops[1].since_version, ops[1].nullable), (1, true));
    let Conv::Set { bits } = &ops[2].conv else {
        panic!()
    };
    assert_eq!(
        bits[1],
        SetBit {
            bit: 1,
            since_version: 1
        }
    );
}

/// A group entry without members gets an entry-index column.
#[test]
fn empty_group_entries_get_an_index_column() {
    let ir = ir(
        "",
        r#"<sbe:message name="M" id="1"><group name="g" id="1"/></sbe:message>"#,
    );
    let p = plan(&ir, &SbeMapping::default());
    let t = p.template(1).expect("template");
    assert!(t.root.groups[0].block.entry_index_column);
    let s = p.arrow_schema(1).expect("schema");
    let DataType::List(item) = s.field_with_name("g").expect("g").data_type() else {
        panic!()
    };
    let DataType::Struct(f) = item.data_type() else {
        panic!()
    };
    assert_eq!(
        f.iter().map(|f| f.name().as_str()).collect::<Vec<_>>(),
        [GROUP_ENTRY_INDEX]
    );
}

/// Names differing only by case collide in case-insensitive query engines.
#[test]
fn refuses_case_only_collisions() {
    let r = ir(
        "",
        r#"<sbe:message name="M" id="1"><field name="Price" id="1" type="int64"/><field name="price" id="2" type="int64"/></sbe:message>"#,
    );
    assert!(matches!(
        SbePlan::compile_strict(&r, &SbeMapping::default()),
        Err(SbePlanError::CaseCollision { .. })
    ));
    let r = ir(
        r#"<composite name="C"><type name="a" primitiveType="uint8"/><type name="A" primitiveType="uint8"/></composite>"#,
        r#"<sbe:message name="M" id="1"><field name="c" id="1" type="C"/></sbe:message>"#,
    );
    assert!(matches!(
        SbePlan::compile_strict(&r, &SbeMapping::default()),
        Err(SbePlanError::CaseCollision { .. })
    ));
}

/// Dimension and length widths accepted as by sbe-tool.
#[test]
fn accepts_dimension_widths_like_sbe_tool() {
    let ir = ir(
        r#"<composite name="wide"><type name="blockLength" primitiveType="uint32"/><type name="numInGroup" primitiveType="uint32"/></composite>
           <composite name="signed"><type name="blockLength" primitiveType="uint16"/><type name="numInGroup" primitiveType="int16" minValue="0"/></composite>
           <composite name="v64"><type name="length" primitiveType="uint64"/><type name="varData" primitiveType="uint8" length="0"/></composite>"#,
        r#"<sbe:message name="M" id="1">
             <group name="a" id="1" dimensionType="wide"><field name="x" id="2" type="uint8"/></group>
             <group name="b" id="3" dimensionType="signed"><field name="y" id="4" type="uint8"/></group>
             <data name="d" id="5" type="v64"/>
           </sbe:message>"#,
    );
    let p = plan(&ir, &SbeMapping::default());
    let t = p.template(1).expect("template");
    assert_eq!(
        t.root.groups[0].dim.num_in_group.primitive,
        Primitive::Uint32
    );
    assert_eq!(
        t.root.groups[1].dim.num_in_group.primitive,
        Primitive::Int16
    );
    assert_eq!(t.root.var_data[0].len_prim, Primitive::Uint64);
}

/// Table and column names must be identifiers, refused otherwise.
#[test]
fn refuses_non_identifier_names() {
    for (msg, field) in [("1M", "a"), ("M", "a.b"), ("M", "x y"), ("M", "é")] {
        let r = ir(
            "",
            &format!(
                r#"<sbe:message name="{msg}" id="1"><field name="{field}" id="1" type="int8"/></sbe:message>"#
            ),
        );
        assert!(
            matches!(
                SbePlan::compile_strict(&r, &SbeMapping::default()),
                Err(SbePlanError::BadName { .. })
            ),
            "{msg} {field}"
        );
    }
    let r = ir(
        r#"<set name="S" encodingType="uint8"><choice name="bad-bit">0</choice></set>"#,
        r#"<sbe:message name="M" id="1"><field name="s" id="1" type="S"/></sbe:message>"#,
    );
    assert!(matches!(
        SbePlan::compile_strict(&r, &SbeMapping::default()),
        Err(SbePlanError::BadName { .. })
    ));
}

/// A zero-length array in a block takes no byte and maps to an empty value.
#[test]
fn zero_length_arrays_in_a_block() {
    let ir = ir(
        r#"<type name="None8" primitiveType="uint8" length="0"/>
           <type name="NoChar" primitiveType="char" length="0"/>"#,
        r#"<sbe:message name="M" id="1">
             <field name="a" id="1" type="None8"/><field name="c" id="2" type="NoChar"/>
             <field name="b" id="3" type="uint16"/>
           </sbe:message>"#,
    );
    let block = &ir.messages[&1].block;
    assert_eq!(
        block.fields.iter().map(|f| f.offset).collect::<Vec<_>>(),
        [0, 0, 0]
    );
    assert_eq!(block.block_length, 2);
    let p = plan(&ir, &SbeMapping::default());
    let t = p.template(1).expect("template");
    assert_eq!(
        (t.root.ops[0].len, t.root.ops[0].conv.clone()),
        (0, Conv::Array(Scalar::Int32))
    );
    assert_eq!(
        (t.root.ops[1].len, t.root.ops[1].conv.clone()),
        (0, Conv::Chars { utf8: false })
    );
    let s = p.arrow_schema(1).expect("schema");
    assert!(matches!(
        s.field_with_name("a").expect("a").data_type(),
        DataType::List(_)
    ));
    assert_eq!(
        s.field_with_name("c").expect("c").data_type(),
        &DataType::Utf8
    );
    // The encoder writes nothing for them.
    let enc = sbe_otf::SbeEncoder::new(std::sync::Arc::new(ir));
    let mut out = Vec::new();
    let v = sbe_otf::SbeValue::Composite(sbe_otf::SbeValue::map([
        ("a", sbe_otf::SbeValue::Array(vec![])),
        ("c", sbe_otf::SbeValue::Str(String::new())),
        ("b", sbe_otf::SbeValue::UInt(7)),
    ]));
    enc.encode(1, &v, &mut out).expect("encode");
    assert_eq!(out[8..], [7, 0]);
}

/// A direct signed primitive is refused for a set, as sbe-tool; a named
/// signed <type> is accepted.
#[test]
fn set_encoding_types_like_sbe_tool() {
    let xml = |types: &str| {
        format!(
            r#"<sbe:messageSchema xmlns:sbe="http://fixprotocol.io/2016/sbe" id="5" version="1">
                 <types>{STD_TYPES}{types}</types><sbe:message name="M" id="1"/></sbe:messageSchema>"#
        )
    };
    let direct = SbeIr::from_xml(&xml(
        r#"<set name="S" encodingType="int8"><choice name="a">0</choice></set>"#,
    ));
    assert!(matches!(
        direct.map_err(|e| e.kind),
        Err(crate::SbeIrErrorKind::BadSet(_))
    ));
    let named = SbeIr::from_xml(&xml(
        r#"<type name="i8" primitiveType="int8"/><set name="S" encodingType="i8"><choice name="a">0</choice></set>"#,
    ));
    assert!(named.is_ok());
}

/// One refused template does not take the others down.
#[test]
fn a_refused_template_is_isolated() {
    let r = ir(
        "",
        r#"<sbe:message name="Good" id="1"><field name="a" id="1" type="int8"/></sbe:message>
           <sbe:message name="Bad" id="2"><field name="a.b" id="1" type="int8"/></sbe:message>"#,
    );
    let p = SbePlan::compile(&r, &SbeMapping::default()).expect("schema-wide success");
    assert_eq!(p.templates.keys().copied().collect::<Vec<_>>(), [1]);
    let f = p.failed.get(&2).expect("template 2 refused");
    assert_eq!(f.name, "Bad");
    assert!(matches!(f.error, SbePlanError::BadName { .. }));
    assert!(matches!(
        SbePlan::compile_strict(&r, &SbeMapping::default()),
        Err(SbePlanError::BadName { .. })
    ));
}

#[test]
fn column_tree_follows_the_arrow_fields() {
    let r = ir(
        r#"<set name="S" encodingType="uint8"><choice name="x">0</choice><choice name="y">1</choice></set>
           <composite name="C"><type name="p" primitiveType="int32"/><ref name="s" type="S"/></composite>"#,
        r#"<sbe:message name="M" id="1">
             <field name="a" id="1" type="int8"/>
             <field name="c" id="2" type="C"/>
             <field name="s" id="3" type="S"/>
           </sbe:message>"#,
    );
    let p = plan(&r, &SbeMapping::default());
    let root = &p.template(1).expect("M").root;
    use ColumnNode::*;
    assert_eq!(
        root.columns,
        [
            Leaf(0),
            Struct {
                index: 0,
                children: vec![
                    Leaf(1),
                    Struct {
                        index: 1,
                        children: vec![Leaf(2), Leaf(3)]
                    }
                ]
            },
            Struct {
                index: 2,
                children: vec![Leaf(4), Leaf(5)]
            }
        ]
    );
}
