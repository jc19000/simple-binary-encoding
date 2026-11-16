use crate::error::SbeIrErrorKind as K;
use crate::ir::*;
use crate::primitive::{ByteOrder, PrimValue, Primitive};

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
        <type name="length" primitiveType="uint32" maxValue="1073741824"/>
        <type name="varData" primitiveType="uint8" length="0" characterEncoding="UTF-8"/>
    </composite>
    <composite name="varDataEncoding">
        <type name="length" primitiveType="uint16"/>
        <type name="varData" primitiveType="uint8" length="0"/>
    </composite>"#;

fn schema_with(attrs: &str, types: &str, messages: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<sbe:messageSchema xmlns:sbe="http://fixprotocol.io/2016/sbe" package="t" id="7" version="2" {attrs}>
  <types>{STD_TYPES}{types}</types>
  {messages}
</sbe:messageSchema>"#
    )
}

fn schema(types: &str, messages: &str) -> String {
    schema_with("", types, messages)
}

fn load(types: &str, messages: &str) -> SbeIr {
    match SbeIr::from_xml(&schema(types, messages)) {
        Ok(ir) => ir,
        Err(e) => panic!("schema refused: {e}"),
    }
}

fn refuse(types: &str, messages: &str) -> K {
    match SbeIr::from_xml(&schema(types, messages)) {
        Ok(_) => panic!("schema accepted"),
        Err(e) => {
            assert!(
                e.pos.is_some() || matches!(e.kind, K::Xml(_)),
                "no position: {e}"
            );
            e.kind
        }
    }
}

#[test]
fn lays_out_fields_groups_and_data() {
    let ir = load(
        r#"<type name="Px" primitiveType="int64" presence="optional"/>"#,
        r#"<sbe:message name="M" id="3">
             <field name="a" id="1" type="uint8"/>
             <field name="b" id="2" type="Px"/>
             <field name="c" id="3" type="char" sinceVersion="1"/>
             <group name="g" id="4">
               <field name="x" id="5" type="uint32"/>
               <group name="h" id="6"><field name="y" id="7" type="int16"/></group>
             </group>
             <data name="d" id="8" type="varStringEncoding"/>
             <data name="e" id="9" type="varDataEncoding" sinceVersion="2"/>
           </sbe:message>"#,
    );
    assert_eq!(
        (ir.id, ir.version, ir.byte_order),
        (7, 2, ByteOrder::LittleEndian)
    );
    assert_eq!(ir.header_layout.size, 8);
    assert_eq!(ir.header_layout.template_id.offset, 2);
    let m = &ir.messages[&3];
    let offs: Vec<_> = m
        .block
        .fields
        .iter()
        .map(|f| (f.offset, f.encoded_length))
        .collect();
    assert_eq!(offs, [(0, 1), (1, 8), (9, 1)]);
    assert_eq!(m.block.block_length, 10);
    assert_eq!(m.block.fields[1].presence, Presence::Optional);
    assert_eq!(m.block.fields[2].since_version, 1);
    let g = &m.block.groups[0];
    assert_eq!(g.block.block_length, 4);
    assert_eq!(g.dimension.encoded_length, 4);
    assert_eq!(g.dimension.num_in_group.offset, 2);
    assert_eq!(g.block.groups[0].block.block_length, 2);
    let d = &m.block.data;
    assert_eq!(d[0].length.primitive, Primitive::Uint32);
    assert_eq!(d[0].data_offset, 4);
    assert_eq!(d[0].max_length, Some(1_073_741_824));
    assert_eq!(d[0].character_encoding.as_deref(), Some("UTF-8"));
    assert_eq!(d[1].character_encoding, None);
    assert_eq!(d[1].since_version, 2);
}

#[test]
fn explicit_offsets_and_block_length() {
    let ir = load(
        "",
        r#"<sbe:message name="M" id="1" blockLength="32">
             <field name="a" id="1" type="uint8"/>
             <field name="b" id="2" type="uint32" offset="4"/>
             <field name="c" id="3" type="uint16" offset="8"/>
           </sbe:message>"#,
    );
    let b = &ir.messages[&1].block;
    assert_eq!(
        b.fields.iter().map(|f| f.offset).collect::<Vec<_>>(),
        [0, 4, 8]
    );
    assert_eq!(b.block_length, 32);
    assert_eq!(b.block_length_attr, Some(32));

    let k = refuse(
        "",
        r#"<sbe:message name="M" id="1">
             <field name="a" id="1" type="uint32"/>
             <field name="b" id="2" type="uint32" offset="2"/>
           </sbe:message>"#,
    );
    assert_eq!(
        k,
        K::Overlap {
            name: "b".into(),
            offset: 2,
            min: 4
        }
    );

    let k = refuse(
        "",
        r#"<sbe:message name="M" id="1" blockLength="3"><field name="a" id="1" type="uint32"/></sbe:message>"#,
    );
    assert_eq!(
        k,
        K::BlockLengthTooSmall {
            declared: 3,
            computed: 4
        }
    );
}

#[test]
fn composite_offsets_refs_and_constants() {
    let ir = load(
        r#"<type name="Pct" primitiveType="int8"/>
           <enum name="Flag" encodingType="uint8"><validValue name="F">0</validValue><validValue name="T">1</validValue></enum>
           <composite name="Engine">
             <type name="capacity" primitiveType="uint16"/>
             <type name="maxRpm" primitiveType="uint16" presence="constant">9000</type>
             <type name="fuel" primitiveType="char" presence="constant">Petrol</type>
             <ref name="eff" type="Pct" offset="4"/>
             <ref name="on" type="Flag"/>
           </composite>"#,
        r#"<sbe:message name="M" id="1">
             <field name="engine" id="1" type="Engine"/>
             <field name="k" id="2" type="Flag" presence="constant" valueRef="Flag.T"/>
             <field name="n" id="3" type="uint8"/>
           </sbe:message>"#,
    );
    let TypeIr::Composite(c) = &ir.types["Engine"] else {
        panic!()
    };
    let offs: Vec<_> = c
        .members
        .iter()
        .map(|m| (m.ty.meta().name.as_str(), m.offset))
        .collect();
    assert_eq!(
        offs,
        [
            ("capacity", 0),
            ("maxRpm", 2),
            ("fuel", 2),
            ("eff", 4),
            ("on", 5)
        ]
    );
    assert_eq!(c.encoded_length, 6);
    let TypeIr::Encoded(fuel) = &c.members[2].ty else {
        panic!()
    };
    assert_eq!(fuel.constant, Some(ConstValue::Chars(b"Petrol".to_vec())));
    assert_eq!(fuel.length, 6);
    assert_eq!(c.members[4].ty.meta().declared_name, "Flag");
    let b = &ir.messages[&1].block;
    assert_eq!(
        b.fields[1].constant,
        Some(ConstValue::Enum {
            value_name: "T".into(),
            raw: PrimValue::UInt(1)
        })
    );
    assert_eq!(b.fields[1].encoded_length, 0);
    assert_eq!(b.fields[2].offset, 6);
}

#[test]
fn custom_header_and_big_endian() {
    let xml = schema_with(
        r#"headerType="hdr" byteOrder="bigEndian""#,
        r#"<composite name="hdr">
             <type name="templateId" primitiveType="uint16"/>
             <type name="extra" primitiveType="uint32"/>
             <type name="version" primitiveType="uint8"/>
             <type name="schemaId" primitiveType="uint16"/>
             <type name="blockLength" primitiveType="uint16"/>
           </composite>"#,
        r#"<sbe:message name="M" id="1"><field name="a" id="1" type="int32"/></sbe:message>"#,
    );
    let ir = SbeIr::from_xml(&xml).expect("valid");
    assert_eq!(ir.byte_order, ByteOrder::BigEndian);
    assert_eq!(ir.header_type, "hdr");
    let h = ir.header_layout;
    assert_eq!(
        (
            h.size,
            h.template_id.offset,
            h.version.offset,
            h.schema_id.offset,
            h.block_length.offset
        ),
        (11, 0, 6, 7, 9)
    );
    assert_eq!(h.version.primitive, Primitive::Uint8);
}

#[test]
fn refuses_bad_headers() {
    let missing = schema_with(
        r#"headerType="hdr""#,
        r#"<composite name="hdr"><type name="blockLength" primitiveType="uint16"/><type name="templateId" primitiveType="uint16"/><type name="version" primitiveType="uint16"/></composite>"#,
        r#"<sbe:message name="M" id="1"/>"#,
    );
    assert!(matches!(
        SbeIr::from_xml(&missing).map_err(|e| e.kind),
        Err(K::BadHeader(_))
    ));
    let signed = schema_with(
        r#"headerType="hdr""#,
        r#"<composite name="hdr"><type name="blockLength" primitiveType="int16"/><type name="templateId" primitiveType="int16"/><type name="schemaId" primitiveType="uint16"/><type name="version" primitiveType="uint16"/></composite>"#,
        r#"<sbe:message name="M" id="1"/>"#,
    );
    // sbe-tool requires an unsigned blockLength; other header types only warn.
    assert!(matches!(
        SbeIr::from_xml(&signed).map_err(|e| e.kind),
        Err(K::BadHeader(_))
    ));
    let absent = schema_with(
        r#"headerType="nope""#,
        "",
        r#"<sbe:message name="M" id="1"/>"#,
    );
    assert_eq!(
        SbeIr::from_xml(&absent).map_err(|e| e.kind),
        Err(K::UnknownType("nope".into()))
    );
}

#[test]
fn refuses_member_order_violations() {
    let k = refuse(
        "",
        r#"<sbe:message name="M" id="1">
             <group name="g" id="1"><field name="x" id="2" type="uint8"/></group>
             <field name="a" id="3" type="uint8"/>
           </sbe:message>"#,
    );
    assert!(matches!(k, K::BadOrder(_)));
    let k = refuse(
        "",
        r#"<sbe:message name="M" id="1">
             <data name="d" id="1" type="varDataEncoding"/>
             <group name="g" id="2"><field name="x" id="3" type="uint8"/></group>
           </sbe:message>"#,
    );
    assert!(matches!(k, K::BadOrder(_)));
    let k = refuse(
        "",
        r#"<sbe:message name="M" id="1">
             <group name="g" id="1"><data name="d" id="2" type="varDataEncoding"/><field name="x" id="3" type="uint8"/></group>
           </sbe:message>"#,
    );
    assert!(matches!(k, K::BadOrder(_)));
}

#[test]
fn refuses_duplicates() {
    let m = |body: &str| format!(r#"<sbe:message name="M" id="1">{body}</sbe:message>"#);
    assert!(matches!(
        refuse(
            "",
            &m(r#"<field name="a" id="1" type="uint8"/><field name="a" id="2" type="uint8"/>"#)
        ),
        K::DuplicateName(_)
    ));
    assert!(matches!(
        refuse(
            "",
            &m(r#"<field name="a" id="1" type="uint8"/><field name="b" id="1" type="uint8"/>"#)
        ),
        K::DuplicateId(_)
    ));
    assert_eq!(
        refuse(
            "",
            r#"<sbe:message name="M" id="1"/><sbe:message name="N" id="1"/>"#
        ),
        K::DuplicateTemplateId(1)
    );
    assert!(matches!(
        refuse(
            "",
            r#"<sbe:message name="M" id="1"/><sbe:message name="M" id="2"/>"#
        ),
        K::DuplicateMessageName(_)
    ));
    // sbe-tool only warns; a composite registration wins over a <type> (findTypes order).
    let ir = load(
        r#"<type name="messageHeader" primitiveType="uint8"/>"#,
        &m(""),
    );
    assert_eq!(ir.header_layout.size, 8);
}

#[test]
fn refuses_unknown_and_circular_types() {
    let m = r#"<sbe:message name="M" id="1"><field name="a" id="1" type="Nope"/></sbe:message>"#;
    assert_eq!(refuse("", m), K::UnknownType("Nope".into()));
    let k = refuse(
        r#"<composite name="A"><type name="x" primitiveType="uint8"/><ref name="b" type="B"/></composite>
           <composite name="B"><ref name="a" type="A"/></composite>"#,
        r#"<sbe:message name="M" id="1"/>"#,
    );
    assert!(matches!(k, K::CircularRef(_)));
}

#[test]
fn refuses_bad_enums_sets_and_constants() {
    let m = r#"<sbe:message name="M" id="1"/>"#;
    // Duplicate values only warn in sbe-tool.
    load(
        r#"<enum name="E" encodingType="uint8"><validValue name="A">1</validValue><validValue name="B">1</validValue></enum>"#,
        m,
    );
    let k = refuse(
        r#"<enum name="E" encodingType="uint8"><validValue name="A">255</validValue></enum>"#,
        m,
    );
    assert!(matches!(k, K::BadEnum(_)));
    let k = refuse(
        r#"<enum name="E" encodingType="char"><validValue name="A">AB</validValue></enum>"#,
        m,
    );
    assert!(matches!(k, K::BadEnum(_)));
    let k = refuse(
        r#"<enum name="E" encodingType="double"><validValue name="A">1</validValue></enum>"#,
        m,
    );
    assert!(matches!(k, K::BadEnum(_)));
    let k = refuse(
        r#"<set name="S" encodingType="uint8"><choice name="a">8</choice></set>"#,
        m,
    );
    assert!(matches!(k, K::BadSet(_)));
    let k = refuse(
        r#"<set name="S" encodingType="float"><choice name="a">0</choice></set>"#,
        m,
    );
    assert!(matches!(k, K::BadSet(_)));
    let k = refuse(
        r#"<type name="C" primitiveType="uint8" presence="constant"/>"#,
        m,
    );
    assert!(matches!(k, K::BadConstant(_)));
    let k = refuse(
        r#"<enum name="E" encodingType="uint8"><validValue name="A">1</validValue></enum>"#,
        r#"<sbe:message name="M" id="1"><field name="a" id="1" type="E" presence="constant"/></sbe:message>"#,
    );
    assert!(matches!(k, K::BadConstant(_)));
    let k = refuse(
        r#"<enum name="E" encodingType="uint8"><validValue name="A">1</validValue></enum>"#,
        r#"<sbe:message name="M" id="1"><field name="a" id="1" type="E" presence="constant" valueRef="E.Z"/></sbe:message>"#,
    );
    assert!(matches!(k, K::BadConstant(_)));
}

#[test]
fn enum_and_set_on_named_encoding_types() {
    let ir = load(
        r#"<type name="u8n" primitiveType="uint8" nullValue="0"/>
           <enum name="E" encodingType="u8n"><validValue name="A">1</validValue></enum>
           <set name="S" encodingType="uint16"><choice name="a">0</choice><choice name="z">15</choice></set>"#,
        r#"<sbe:message name="M" id="1"><field name="e" id="1" type="E" presence="optional"/><field name="s" id="2" type="S"/></sbe:message>"#,
    );
    let TypeIr::Enum(e) = &ir.types["E"] else {
        panic!()
    };
    assert_eq!(
        (e.encoding, e.null_value),
        (Primitive::Uint8, PrimValue::UInt(0))
    );
    assert_eq!(ir.messages[&1].block.fields[1].offset, 1);
    assert_eq!(ir.messages[&1].block.block_length, 3);
}

#[test]
fn refuses_bad_dimensions_and_data_encodings() {
    let k = refuse(
        r#"<composite name="dim"><type name="blockLength" primitiveType="uint16"/><type name="numInGroup" primitiveType="int16"/></composite>"#,
        r#"<sbe:message name="M" id="1"><group name="g" id="1" dimensionType="dim"/></sbe:message>"#,
    );
    assert!(matches!(k, K::BadDimension(_)));
    let k = refuse(
        r#"<composite name="dim"><type name="blockLength" primitiveType="uint16"/></composite>"#,
        r#"<sbe:message name="M" id="1"><group name="g" id="1" dimensionType="dim"/></sbe:message>"#,
    );
    assert!(matches!(k, K::BadDimension(_)));
    let k = refuse(
        r#"<composite name="v"><type name="length" primitiveType="uint16"/></composite>"#,
        r#"<sbe:message name="M" id="1"><data name="d" id="1" type="v"/></sbe:message>"#,
    );
    assert!(matches!(k, K::BadDataEncoding(_)));
    let k = refuse(
        r#"<composite name="v"><type name="length" primitiveType="int32"/><type name="varData" primitiveType="uint8" length="0"/></composite>"#,
        r#"<sbe:message name="M" id="1"><data name="d" id="1" type="v"/></sbe:message>"#,
    );
    assert!(matches!(k, K::BadDataEncoding(_)));
    let k = refuse(
        "",
        r#"<sbe:message name="M" id="1"><data name="d" id="1" type="uint8"/></sbe:message>"#,
    );
    assert_eq!(k, K::UnknownType("uint8".into()));
}

#[test]
fn refuses_versions_names_and_zero_length_fields() {
    let k = refuse(
        "",
        r#"<sbe:message name="M" id="1"><field name="a" id="1" type="uint8" sinceVersion="3"/></sbe:message>"#,
    );
    assert_eq!(
        k,
        K::SinceVersionAboveSchema {
            since: 3,
            schema: 2
        }
    );
    let k = refuse("", r#"<sbe:message name="" id="1"/>"#);
    assert_eq!(k, K::InvalidName(String::new()));
    // sbe-tool only warns on names that are not identifiers.
    let ir = load("", r#"<sbe:message name="1M" id="1"/>"#);
    assert_eq!(ir.messages[&1].name, "1M");
    // sbe-tool accepts a zero-length array in a fixed block.
    let ir = load(
        "",
        r#"<sbe:message name="M" id="1"><field name="a" id="1" type="varDataEncoding"/></sbe:message>"#,
    );
    assert_eq!(ir.messages[&1].block.block_length, 2);
    let k = refuse("", r#"<sbe:message name="M" id="70000"/>"#);
    assert!(matches!(k, K::InvalidAttribute { attr: "id", .. }));
    let k = refuse(
        "",
        r#"<sbe:message name="M" id="1"><field name="a" id="1" type="uint8" presence="sometimes"/></sbe:message>"#,
    );
    assert!(matches!(
        k,
        K::InvalidAttribute {
            attr: "presence",
            ..
        }
    ));
}

#[test]
fn refuses_dtd_xinclude_and_foreign_roots() {
    let dtd =
        r#"<?xml version="1.0"?><!DOCTYPE x [<!ENTITY e "boom">]><messageSchema version="0"/>"#;
    assert!(matches!(
        SbeIr::from_xml(dtd).map_err(|e| e.kind),
        Err(K::Xml(_))
    ));
    let xi = r#"<sbe:messageSchema xmlns:sbe="http://fixprotocol.io/2016/sbe" xmlns:xi="http://www.w3.org/2001/XInclude" id="1" version="0"><xi:include href="common-types.xml"/></sbe:messageSchema>"#;
    match SbeIr::from_xml(xi).map_err(|e| e.kind) {
        Err(K::UnsupportedElement(m)) => assert!(m.contains("XInclude"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        SbeIr::from_xml("<schema/>").map_err(|e| e.kind),
        Err(K::NotAMessageSchema(_))
    ));
    assert_eq!(
        SbeIr::from_xml(r#"<messageSchema version="0"/>"#).map_err(|e| e.kind),
        Err(K::MissingAttribute("id"))
    );
    let none = schema("", "");
    assert_eq!(
        SbeIr::from_xml(&none).map_err(|e| e.kind),
        Err(K::NoMessage)
    );
    let bo = schema_with(
        r#"byteOrder="middleEndian""#,
        "",
        r#"<sbe:message name="M" id="1"/>"#,
    );
    assert!(matches!(
        SbeIr::from_xml(&bo).map_err(|e| e.kind),
        Err(K::InvalidAttribute {
            attr: "byteOrder",
            ..
        })
    ));
}

/// A block or id its header/dimension field cannot carry is refused at load.
#[test]
fn block_lengths_must_fit_their_size_fields() {
    let narrow = r#"
    <composite name="hdr8">
        <type name="blockLength" primitiveType="uint8"/>
        <type name="templateId" primitiveType="uint16"/>
        <type name="schemaId" primitiveType="uint16"/>
        <type name="version" primitiveType="uint16"/>
    </composite>
    <composite name="dim8">
        <type name="blockLength" primitiveType="uint8"/>
        <type name="numInGroup" primitiveType="uint8"/>
    </composite>
    <type name="Big" primitiveType="char" length="300"/>
    <type name="Fits" primitiveType="char" length="255"/>"#;
    let kind = |attrs: &str, msg: &str| match SbeIr::from_xml(&schema_with(attrs, narrow, msg)) {
        Ok(_) => None,
        Err(e) => Some(e.kind),
    };
    let root = r#"<sbe:message name="M" id="1"><field name="b" id="1" type="Big"/></sbe:message>"#;
    assert!(matches!(
        kind(r#"headerType="hdr8""#, root),
        Some(K::BadHeader(_))
    ));
    assert_eq!(kind("", root), None);
    let fits = r#"<sbe:message name="M" id="1"><field name="b" id="1" type="Fits"/></sbe:message>"#;
    assert_eq!(kind(r#"headerType="hdr8""#, fits), None);
    let group = r#"<sbe:message name="M" id="1">
        <group name="g" id="2" dimensionType="dim8"><field name="b" id="1" type="Big"/></group>
      </sbe:message>"#;
    assert!(matches!(kind("", group), Some(K::BadDimension(_))));
    let signed = r#"
    <composite name="hdrS">
        <type name="blockLength" primitiveType="uint16"/>
        <type name="templateId" primitiveType="int8"/>
        <type name="schemaId" primitiveType="uint16"/>
        <type name="version" primitiveType="uint16"/>
    </composite>"#;
    let r = SbeIr::from_xml(&schema_with(
        r#"headerType="hdrS""#,
        signed,
        r#"<sbe:message name="M" id="200"/>"#,
    ));
    assert!(matches!(r.map_err(|e| e.kind), Err(K::BadHeader(_))));
}
