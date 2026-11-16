use std::sync::Arc;

use crate::encoder::{EncodeOptions, SbeEncoder, SbeValue};
use crate::ir::*;
use crate::otf::*;
use crate::{Envelope, PrimValue, SbeDecodeError, SbeIr};

const XML: &str = r#"<sbe:messageSchema xmlns:sbe="http://fixprotocol.io/2016/sbe" id="7" version="2">
  <types>
    <composite name="messageHeader">
      <type name="blockLength" primitiveType="uint16"/><type name="templateId" primitiveType="uint16"/>
      <type name="schemaId" primitiveType="uint16"/><type name="version" primitiveType="uint16"/>
    </composite>
    <composite name="groupSizeEncoding">
      <type name="blockLength" primitiveType="uint16"/><type name="numInGroup" primitiveType="uint16"/>
    </composite>
    <composite name="varString">
      <type name="length" primitiveType="uint8"/><type name="varData" primitiveType="uint8" length="0" characterEncoding="UTF-8"/>
    </composite>
    <enum name="Side" encodingType="uint8"><validValue name="Buy">1</validValue><validValue name="Sell">2</validValue></enum>
    <set name="Flags" encodingType="uint8"><choice name="a">0</choice><choice name="b" sinceVersion="2">1</choice></set>
    <composite name="Price">
      <type name="mantissa" primitiveType="int64"/>
      <type name="exponent" primitiveType="int8" presence="constant">-4</type>
    </composite>
    <type name="Sym" primitiveType="char" length="4"/>
    <type name="Opt" primitiveType="int32" presence="optional"/>
    <type name="Arr" primitiveType="uint16" length="3" presence="optional"/>
  </types>
  <sbe:message name="Order" id="1">
    <field name="id" id="1" type="uint32"/>
    <field name="side" id="2" type="Side"/>
    <field name="flags" id="3" type="Flags"/>
    <field name="price" id="4" type="Price"/>
    <field name="sym" id="5" type="Sym"/>
    <field name="qty" id="6" type="Opt"/>
    <field name="arr" id="7" type="Arr"/>
    <field name="late" id="8" type="uint8" sinceVersion="1"/>
    <group name="fills" id="9">
      <field name="n" id="10" type="uint16"/>
      <data name="note" id="11" type="varString"/>
    </group>
    <group name="later" id="12" sinceVersion="2"><field name="x" id="13" type="uint8"/></group>
    <data name="text" id="14" type="varString"/>
  </sbe:message>
</sbe:messageSchema>"#;

fn ir() -> Arc<SbeIr> {
    Arc::new(SbeIr::from_xml(XML).expect("schema"))
}

fn order() -> SbeValue {
    SbeValue::Composite(SbeValue::map([
        ("id", SbeValue::UInt(9)),
        ("side", SbeValue::Str("Sell".into())),
        ("flags", SbeValue::Set(vec!["a".into(), "b".into()])),
        (
            "price",
            SbeValue::Composite(SbeValue::map([("mantissa", SbeValue::Int(-15))])),
        ),
        ("sym", SbeValue::Str("AB".into())),
        ("qty", SbeValue::Null),
        (
            "arr",
            SbeValue::Array(vec![SbeValue::UInt(1), SbeValue::Null, SbeValue::UInt(3)]),
        ),
        ("late", SbeValue::UInt(5)),
        (
            "fills",
            SbeValue::Group(vec![
                SbeValue::map([
                    ("n", SbeValue::UInt(1)),
                    ("note", SbeValue::Str("x".into())),
                ]),
                SbeValue::map([("n", SbeValue::UInt(2))]),
            ]),
        ),
        (
            "later",
            SbeValue::Group(vec![SbeValue::map([("x", SbeValue::UInt(4))])]),
        ),
        ("text", SbeValue::Str("hello".into())),
    ]))
}

fn encode(ir: &Arc<SbeIr>, v: &SbeValue, acting: Option<u16>) -> Vec<u8> {
    let mut out = Vec::new();
    SbeEncoder::new(ir.clone())
        .encode_with(
            1,
            v,
            &EncodeOptions {
                acting_version: acting,
                ..EncodeOptions::default()
            },
            &mut out,
        )
        .expect("encode");
    out
}

/// Records every event as a line of text. Values are labelled by type name: the field name
/// comes with `begin_field`.
#[derive(Default)]
struct Trace(Vec<String>);

fn prim(v: PrimValue) -> String {
    match v {
        PrimValue::Int(i) => i.to_string(),
        PrimValue::UInt(u) => u.to_string(),
        PrimValue::Float(f) => f.to_string(),
    }
}

impl<'a> OtfVisitor<'a> for Trace {
    fn begin_message(&mut self, msg: &'a MessageIr, h: &MessageHeader) {
        self.0.push(format!(
            "msg {} v{} bl{}",
            msg.name, h.version, h.block_length
        ));
    }
    fn end_message(&mut self, msg: &'a MessageIr, _h: &MessageHeader) {
        self.0.push(format!("end {}", msg.name));
    }
    fn begin_field(&mut self, f: &'a FieldIr) {
        self.0.push(format!("field {}", f.name));
    }
    fn encoding(&mut self, ty: &'a EncodedType, value: Value<'a>) {
        let s = match value {
            Value::Absent => "absent".to_owned(),
            Value::Null => "null".to_owned(),
            Value::Constant(ConstValue::Prim(p)) => format!("const {}", prim(*p)),
            Value::Constant(k) => format!("const {k:?}"),
            Value::Scalar(p) => prim(p),
            Value::Chars(b) => format!("{:?}", String::from_utf8_lossy(trim_nul(b))),
            Value::Array(a) => format!("{:?}", a.iter().map(|x| x.map(prim)).collect::<Vec<_>>()),
        };
        self.0.push(format!("  {} = {s}", ty.meta.name));
    }
    fn enum_value(&mut self, ty: &'a EnumType, value: EnumValue<'a>) {
        self.0.push(format!("  enum {} = {value:?}", ty.meta.name));
    }
    fn bit_set(&mut self, ty: &'a SetType, value: SetValue<'a>) {
        let s = match value {
            SetValue::Absent => "absent".to_owned(),
            SetValue::Bits(b) => format!(
                "{:?} unknown={}",
                b.choices()
                    .map(|(c, on)| format!("{}={on}", c.name))
                    .collect::<Vec<_>>(),
                b.has_unknown_bits()
            ),
        };
        self.0.push(format!("  set {} = {s}", ty.meta.name));
    }
    fn begin_composite(&mut self, ty: &'a CompositeType, present: bool) {
        self.0.push(format!("  ( {} {present}", ty.meta.name));
    }
    fn end_composite(&mut self, ty: &'a CompositeType) {
        self.0.push(format!("  ) {}", ty.meta.name));
    }
    fn begin_group(&mut self, g: &'a GroupIr, count: Option<u64>) {
        self.0.push(format!("group {} {count:?}", g.name));
    }
    fn begin_group_entry(&mut self, g: &'a GroupIr, i: u64) {
        self.0.push(format!("entry {} {i}", g.name));
    }
    fn end_group(&mut self, g: &'a GroupIr) {
        self.0.push(format!("end group {}", g.name));
    }
    fn var_data(&mut self, d: &'a DataIr, value: Option<&'a [u8]>) {
        self.0.push(format!(
            "data {} = {:?}",
            d.name,
            value.map(String::from_utf8_lossy)
        ));
    }
}

fn trace(dec: &OtfDecoder, msg: &[u8]) -> Result<Vec<String>, SbeDecodeError> {
    let mut t = Trace::default();
    dec.decode(msg, &mut t)?;
    Ok(t.0)
}

#[test]
fn events_follow_the_wire_order() {
    let ir = ir();
    let dec = OtfDecoder::new(ir.clone());
    let got = trace(&dec, &encode(&ir, &order(), None)).expect("decode");
    let want = [
        "msg Order v2 bl29",
        "field id",
        "  uint32 = 9",
        "field side",
        "  enum Side = Value { raw: 2, name: Some(\"Sell\") }",
        "field flags",
        "  set Flags = [\"a=true\", \"b=true\"] unknown=false",
        "field price",
        "  ( Price true",
        "  mantissa = -15",
        "  exponent = const -4",
        "  ) Price",
        "field sym",
        "  Sym = \"AB\"",
        "field qty",
        "  Opt = null",
        "field arr",
        "  Arr = [Some(\"1\"), None, Some(\"3\")]",
        "field late",
        "  uint8 = 5",
        "group fills Some(2)",
        "entry fills 0",
        "field n",
        "  uint16 = 1",
        "data note = Some(\"x\")",
        "entry fills 1",
        "field n",
        "  uint16 = 2",
        "data note = Some(\"\")",
        "end group fills",
        "group later Some(1)",
        "entry later 0",
        "field x",
        "  uint8 = 4",
        "end group later",
        "data text = Some(\"hello\")",
        "end Order",
    ];
    assert_eq!(got, want);
}

#[test]
fn older_producer_elements_are_absent() {
    let ir = ir();
    let dec = OtfDecoder::new(ir.clone());
    let got = trace(&dec, &encode(&ir, &order(), Some(0))).expect("decode");
    assert!(got.contains(&"  uint8 = absent".to_owned()), "{got:#?}");
    assert!(got.contains(&"group later None".to_owned()), "{got:#?}");
    // Choice `b` is newer than version 0: never set.
    assert!(
        got.contains(&"  set Flags = [\"a=true\", \"b=false\"] unknown=false".to_owned()),
        "{got:#?}"
    );
}

#[test]
fn newer_producer_is_tolerated_or_rejected() {
    let ir = ir();
    let mut msg = encode(&ir, &order(), None);
    // Version 3 with 2 unknown trailing bytes.
    msg[6] = 3;
    msg.extend([0xAA, 0xBB]);
    let dec = OtfDecoder::new(ir.clone());
    assert!(trace(&dec, &msg).is_ok());
    let strict = OtfDecoder::new(ir.clone()).with_newer_version(NewerVersion::Reject);
    assert_eq!(
        trace(&strict, &msg),
        Err(SbeDecodeError::BadVersion { got: 3 })
    );
    msg[6] = 2;
    assert_eq!(
        trace(&dec, &msg),
        Err(SbeDecodeError::TrailingBytes { at: msg.len() - 2 })
    );
}

#[test]
fn malformed_messages_are_errors() {
    let ir = ir();
    let dec = OtfDecoder::new(ir.clone());
    let good = encode(&ir, &order(), None);
    for cut in 0..good.len() {
        assert!(trace(&dec, &good[..cut]).is_err(), "cut at {cut}");
    }
    let mut bad = good.clone();
    bad[2] = 9;
    assert_eq!(trace(&dec, &bad), Err(SbeDecodeError::UnknownTemplate(9)));
    let mut bad = good.clone();
    bad[4] = 8;
    assert_eq!(
        trace(&dec, &bad),
        Err(SbeDecodeError::SchemaMismatch { got: 8 })
    );
    // Root block shorter than the fields of version 2.
    let mut bad = good.clone();
    bad[0] = 10;
    assert!(matches!(
        trace(&dec, &bad),
        Err(SbeDecodeError::ShortBlock { at: 8, .. })
    ));
    // `fills` announces 60 000 entries of 3 bytes.
    let mut bad = good.clone();
    bad[8 + 29 + 2..8 + 29 + 4].copy_from_slice(&60_000u16.to_le_bytes());
    assert_eq!(
        trace(&dec, &bad),
        Err(SbeDecodeError::BadLength { at: 8 + 29 })
    );
}

#[test]
fn empty_entries_are_bounded() {
    let ir = ir();
    let limited = OtfDecoder::new(ir.clone()).with_limits(OtfLimits {
        max_group_entries: 1,
    });
    let msg = encode(&ir, &order(), None);
    assert_eq!(
        trace(&limited, &msg),
        Err(SbeDecodeError::TooManyEntries {
            at: 8 + 29,
            count: 2
        })
    );
}

#[test]
fn envelope_decodes_every_message() {
    let ir = ir();
    let dec = OtfDecoder::new(ir.clone());
    let mut value = Vec::new();
    SbeEncoder::new(ir.clone())
        .encode_envelope(
            Envelope::U16_DEFAULT,
            &[(1, order()), (1, order())],
            &mut value,
        )
        .expect("encode");
    let mut t = Trace::default();
    assert_eq!(
        dec.decode_envelope(Envelope::U16_DEFAULT, &value, &mut t),
        Ok(2)
    );
    assert_eq!(t.0.iter().filter(|l| l.starts_with("msg ")).count(), 2);
    let half = value.len() / 2;
    value.truncate(half + 3);
    let err = dec
        .decode_envelope(Envelope::U16_DEFAULT, &value, &mut Trace::default())
        .expect_err("truncated");
    assert_eq!((err.envelope_index, err.message_offset), (1, half));
}
