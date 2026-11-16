use std::sync::Arc;

use crate::SbeIr;
use crate::encoder::*;
use crate::envelope::{Envelope, LengthCovers};
use crate::primitive::ByteOrder;

fn ir(byte_order: &str) -> Arc<SbeIr> {
    let xml = format!(
        r#"<sbe:messageSchema xmlns:sbe="http://fixprotocol.io/2016/sbe" id="3" version="2" byteOrder="{byte_order}">
  <types>
    <composite name="messageHeader">
      <type name="blockLength" primitiveType="uint16"/><type name="templateId" primitiveType="uint16"/>
      <type name="schemaId" primitiveType="uint16"/><type name="version" primitiveType="uint16"/>
    </composite>
    <composite name="groupSizeEncoding">
      <type name="blockLength" primitiveType="uint8"/><type name="numInGroup" primitiveType="uint8"/>
    </composite>
    <composite name="varAscii">
      <type name="length" primitiveType="uint8"/><type name="varData" primitiveType="char" length="0"/>
    </composite>
    <enum name="Side" encodingType="char"><validValue name="BUY">B</validValue></enum>
    <set name="F" encodingType="uint8"><choice name="x">1</choice></set>
    <type name="Q" primitiveType="int32" presence="optional"/>
    <type name="Pair" primitiveType="uint16" length="2"/>
  </types>
  <sbe:message name="M" id="10">
    <field name="a" id="1" type="uint16"/>
    <field name="side" id="2" type="Side"/>
    <field name="f" id="3" type="F"/>
    <field name="q" id="4" type="Q" sinceVersion="1"/>
    <field name="p" id="5" type="Pair" sinceVersion="2"/>
    <group name="g" id="6"><field name="v" id="7" type="int8"/></group>
    <group name="h" id="8" sinceVersion="2"><field name="w" id="9" type="uint8"/></group>
    <data name="s" id="10" type="varAscii"/>
  </sbe:message>
</sbe:messageSchema>"#
    );
    Arc::new(SbeIr::from_xml(&xml).expect("schema"))
}

fn msg(entries: usize) -> SbeValue {
    SbeValue::Composite(SbeValue::map([
        ("a", SbeValue::UInt(0x0102)),
        ("side", SbeValue::Str("BUY".into())),
        ("f", SbeValue::Set(vec!["x".into()])),
        ("q", SbeValue::Null),
        (
            "p",
            SbeValue::Array(vec![SbeValue::UInt(1), SbeValue::UInt(2)]),
        ),
        (
            "g",
            SbeValue::Group(
                (0..entries)
                    .map(|i| SbeValue::map([("v", SbeValue::Int(-(i as i64 % 100)))]))
                    .collect(),
            ),
        ),
        (
            "h",
            SbeValue::Group(vec![SbeValue::map([("w", SbeValue::UInt(9))])]),
        ),
        ("s", SbeValue::Str("hi".into())),
    ]))
}

#[test]
fn encodes_header_block_groups_and_data() {
    let enc = SbeEncoder::new(ir("littleEndian"));
    let mut out = Vec::new();
    enc.encode(10, &msg(2), &mut out).expect("encode");
    #[rustfmt::skip]
    let want: Vec<u8> = vec![
        12, 0, 10, 0, 3, 0, 2, 0, // header: blockLength 12, template 10, schema 3, version 2
        2, 1, b'B', 0b10,         // a, side, f
        0, 0, 0, 0x80,            // q null (i32::MIN)
        1, 0, 2, 0,               // p
        1, 2, 0, 0xFF,            // g: blockLength 1, 2 entries
        1, 1, 9,                  // h: 1 entry
        2, b'h', b'i',            // s
    ];
    assert_eq!(out, want);
}

#[test]
fn big_endian_older_version_and_padding() {
    let enc = SbeEncoder::new(ir("bigEndian"));
    let mut out = Vec::new();
    let opts = EncodeOptions {
        acting_version: Some(0),
        extra_root_bytes: 2,
        extra_group_bytes: 1,
    };
    enc.encode_with(10, &msg(1), &opts, &mut out)
        .expect("encode");
    #[rustfmt::skip]
    let want: Vec<u8> = vec![
        0, 6, 0, 10, 0, 3, 0, 0, // blockLength 4 (v0) + 2 extra, version 0
        1, 2, b'B', 0b10, 0, 0,  // a (big-endian), side, f, padding
        2, 1, 0, 0,              // g: entry length 1 + 1 extra, one entry
        2, b'h', b'i',           // no h (sinceVersion 2); s
    ];
    assert_eq!(out, want);
}

#[test]
fn hundred_fifty_entries_fit_a_uint8_count() {
    let enc = SbeEncoder::new(ir("littleEndian"));
    let mut out = Vec::new();
    enc.encode(10, &msg(150), &mut out).expect("150 entries");
    assert_eq!(out[20..22], [1, 150]);
    assert_eq!(out.len(), 8 + 12 + 2 + 150 + 3 + 3);
    let e = enc.encode(10, &msg(256), &mut Vec::new());
    assert!(matches!(
        e,
        Err(SbeEncodeError::TooManyEntries { count: 256, .. })
    ));
}

#[test]
fn refuses_bad_values() {
    let enc = SbeEncoder::new(ir("littleEndian"));
    let with = |k: &str, v: SbeValue| {
        let SbeValue::Composite(mut m) = msg(0) else {
            unreachable!()
        };
        m.insert(k.to_owned(), v);
        enc.encode(10, &SbeValue::Composite(m), &mut Vec::new())
    };
    assert!(matches!(
        with("a", SbeValue::Null),
        Err(SbeEncodeError::NullOnRequired(_))
    ));
    assert!(matches!(
        with("a", SbeValue::Int(70_000)),
        Err(SbeEncodeError::OutOfRange { .. })
    ));
    assert!(matches!(
        with("side", SbeValue::Str("X".into())),
        Err(SbeEncodeError::UnknownEnumName { .. })
    ));
    assert!(matches!(
        with("f", SbeValue::Set(vec!["y".into()])),
        Err(SbeEncodeError::UnknownChoice { .. })
    ));
    assert!(matches!(
        with("zz", SbeValue::Null),
        Err(SbeEncodeError::UnknownMember(_))
    ));
    assert!(matches!(
        with("s", SbeValue::Str("é".into())),
        Err(SbeEncodeError::TypeMismatch { .. })
    ));
    assert!(matches!(
        with("s", SbeValue::Bytes(vec![0; 256])),
        Err(SbeEncodeError::TooLong { .. })
    ));
    assert!(matches!(
        with("p", SbeValue::Array(vec![SbeValue::UInt(1)])),
        Err(SbeEncodeError::TooLong { .. })
    ));
    assert!(with("side", SbeValue::EnumRaw(u64::from(b'Z'))).is_ok());
    assert_eq!(
        enc.encode(99, &msg(0), &mut Vec::new()),
        Err(SbeEncodeError::UnknownTemplate(99))
    );
    assert_eq!(
        enc.encode(10, &SbeValue::Null, &mut Vec::new()),
        Err(SbeEncodeError::NotAMessage)
    );
}

#[test]
fn envelopes_round_trip_through_the_splitter() {
    let enc = SbeEncoder::new(ir("littleEndian"));
    for covers in [LengthCovers::Message, LengthCovers::Body] {
        let env = Envelope::U16LengthPrefixed {
            byte_order: ByteOrder::LittleEndian,
            covers,
        };
        let msgs: Vec<(u16, SbeValue)> = (0..3).map(|i| (10, msg(i))).collect();
        let mut out = Vec::new();
        enc.encode_envelope(env, &msgs, &mut out).expect("envelope");
        let parts: Vec<_> = env.split(&out, 8).collect::<Result<_, _>>().expect("split");
        assert_eq!(parts.len(), 3);
        for (i, (idx, bytes)) in parts.into_iter().enumerate() {
            let mut one = Vec::new();
            enc.encode(10, &msgs[i].1, &mut one).expect("encode");
            assert_eq!((idx as usize, bytes), (i, one.as_slice()));
        }
    }
}
