//! Schema corpus: loading, refusal of invalid schemas, and encoder checks.

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use sbe_otf::{ByteOrder, EncodeOptions, Envelope, SbeEncoder, SbeIr, SbeIrErrorKind, SbeValue};
use support::*;

#[test]
fn corpus_loads() {
    let templates = [1, 1, 1, 1, 6, 6, 3, 1, 2];
    for (rel, n) in CORPUS.into_iter().zip(templates) {
        assert_eq!(load(rel).messages.len(), n, "{rel}");
    }
}

#[test]
fn invalid_schemas_are_refused() {
    use SbeIrErrorKind as K;
    type Expect = fn(&K) -> bool;
    let cases: [(&str, Expect); 11] = [
        ("overlapping_offsets", |k| {
            matches!(
                k,
                K::Overlap {
                    offset: 4,
                    min: 8,
                    ..
                }
            )
        }),
        ("composite_overlap", |k| {
            matches!(
                k,
                K::Overlap {
                    offset: 2,
                    min: 4,
                    ..
                }
            )
        }),
        ("block_length_too_small", |k| {
            matches!(
                k,
                K::BlockLengthTooSmall {
                    declared: 6,
                    computed: 8
                }
            )
        }),
        ("field_after_group", |k| matches!(k, K::BadOrder(_))),
        ("group_after_data", |k| matches!(k, K::BadOrder(_))),
        ("circular_ref", |k| matches!(k, K::CircularRef(_))),
        ("duplicate_template_id", |k| {
            matches!(k, K::DuplicateTemplateId(1))
        }),
        ("since_version_above_schema", |k| {
            matches!(
                k,
                K::SinceVersionAboveSchema {
                    since: 9,
                    schema: 0
                }
            )
        }),
        ("header_without_template_id", |k| {
            matches!(k, K::BadHeader(_))
        }),
        ("xinclude", |k| matches!(k, K::UnsupportedElement(_))),
        ("dtd_entity", |k| matches!(k, K::Xml(_))),
    ];
    let files = std::fs::read_dir(schema_dir().join("invalid"))
        .expect("invalid dir")
        .count();
    assert_eq!(
        files,
        cases.len(),
        "every invalid schema has an expectation"
    );
    for (name, expected) in cases {
        match SbeIr::from_xml(&schema_xml(&format!("invalid/{name}.xml"))) {
            Ok(_) => panic!("{name}: accepted"),
            Err(e) => {
                assert!(expected(&e.kind), "{name}: unexpected error {e}");
                assert!(!e.to_string().is_empty());
            }
        }
    }
}

fn car(numbers: usize) -> SbeValue {
    SbeValue::Composite(SbeValue::map([
        ("serialNumber", SbeValue::UInt(1234)),
        ("modelYear", SbeValue::UInt(2013)),
        ("available", SbeValue::Str("T".into())),
        ("code", SbeValue::Str("A".into())),
        (
            "someNumbers",
            SbeValue::Array((0..numbers as u64).map(SbeValue::UInt).collect()),
        ),
        ("vehicleCode", SbeValue::Str("abcdef".into())),
        (
            "extras",
            SbeValue::Set(vec!["sunRoof".into(), "cruiseControl".into()]),
        ),
        (
            "engine",
            SbeValue::Composite(SbeValue::map([
                ("capacity", SbeValue::UInt(2000)),
                ("numCylinders", SbeValue::UInt(4)),
                ("manufacturerCode", SbeValue::Str("123".into())),
                ("efficiency", SbeValue::Int(35)),
                ("boosterEnabled", SbeValue::Str("T".into())),
                (
                    "booster",
                    SbeValue::Composite(SbeValue::map([
                        ("BoostType", SbeValue::Str("NITROUS".into())),
                        ("horsePower", SbeValue::UInt(200)),
                    ])),
                ),
            ])),
        ),
        (
            "fuelFigures",
            SbeValue::Group(vec![
                SbeValue::map([
                    ("speed", SbeValue::UInt(30)),
                    ("mpg", SbeValue::Float(35.9)),
                    ("usageDescription", SbeValue::Str("Urban Cycle".into())),
                ]),
                SbeValue::map([
                    ("speed", SbeValue::UInt(55)),
                    ("mpg", SbeValue::Float(49.0)),
                ]),
            ]),
        ),
        (
            "performanceFigures",
            SbeValue::Group(vec![SbeValue::map([
                ("octaneRating", SbeValue::UInt(95)),
                (
                    "acceleration",
                    SbeValue::Group(vec![
                        SbeValue::map([
                            ("mph", SbeValue::UInt(30)),
                            ("seconds", SbeValue::Float(4.0)),
                        ]),
                        SbeValue::map([
                            ("mph", SbeValue::UInt(60)),
                            ("seconds", SbeValue::Float(7.5)),
                        ]),
                    ]),
                ),
            ])]),
        ),
        ("manufacturer", SbeValue::Str("Honda".into())),
        ("model", SbeValue::Str("Civic VTi".into())),
        ("activationCode", SbeValue::Str("abcdef".into())),
    ]))
}

#[test]
fn encodes_the_car_example_in_both_byte_orders() {
    let le = SbeEncoder::new(Arc::new(load("sbe-tool/example-schema.xml")));
    let be = SbeEncoder::new(Arc::new(load("sbe-tool/example-bigendian-test-schema.xml")));
    let mut a = Vec::new();
    let mut b = Vec::new();
    le.encode(1, &car(5), &mut a).expect("little-endian car");
    be.encode(1, &car(5), &mut b).expect("big-endian car");
    // Baseline block: 8 + 2 + 1 + 1 + 4*5 + 6 + 1 + engine 10 = 49.
    assert_eq!(a[..8], [49, 0, 1, 0, 1, 0, 0, 0]);
    assert_eq!(b[..8], [0, 49, 0, 1, 0, 1, 0, 0]);
    assert_eq!(a[8..16], 1234u64.to_le_bytes());
    assert_eq!(b[8..16], 1234u64.to_be_bytes());
    assert_eq!(a.len(), b.len());
    // header + block, fuelFigures (dim 4, 2 x 6-byte entries, data 4+11 and 4+0),
    // performanceFigures (dim 4, 1 + acceleration dim 4 + 2 x 6), 3 data (4+5, 4+9, 4+6).
    assert_eq!(
        a.len(),
        (8 + 49) + (4 + 2 * 6 + 15 + 4) + (4 + 1 + 4 + 12) + (9 + 13 + 10)
    );
}

#[test]
fn custom_header_carries_the_layout_found_by_name() {
    let enc = SbeEncoder::new(Arc::new(load("custom_header_bigendian.xml")));
    let mut out = Vec::new();
    let v = SbeValue::Composite(SbeValue::map([
        ("status", SbeValue::Str("Failed".into())),
        ("count", SbeValue::Int(-2)),
        ("extended", SbeValue::Null),
        (
            "items",
            SbeValue::Group(vec![SbeValue::map([
                ("value", SbeValue::Int(7)),
                ("label", SbeValue::Str("x".into())),
            ])]),
        ),
        ("detail", SbeValue::Str("ok".into())),
    ]));
    enc.encode(2, &v, &mut out).expect("encode");
    #[rustfmt::skip]
    let want: Vec<u8> = vec![
        0, 2, 0, 51, 2, 0, 0, 14, 0, 0, 0, 0,   // templateId, schemaId, version (u8), flags, blockLength 14, sequence
        1, 244,                                 // status Failed = 500
        255, 255, 255, 255, 255, 255, 255, 254, // count -2
        255, 255, 255, 255,                     // extended: null uint32
        1, 0, 0, 4,                             // items: numInGroup 1, reserved, blockLength 4
        0, 0, 0, 7, 0, 1, b'x',                 // value, label
        0, 2, b'o', b'k',                       // detail
    ];
    assert_eq!(out, want);
}

fn quote(side: &str, i: u64) -> BTreeMap<String, SbeValue> {
    SbeValue::map([
        ("side", SbeValue::Str(side.into())),
        ("price", SbeValue::Int(10_000 + i as i64)),
        ("quantity", SbeValue::UInt(i * 10)),
    ])
}

/// Several templates, a group of 150 entries, u16 little-endian prefixes covering the whole
/// SBE message, header included.
#[test]
fn market_feed_envelope_with_150_entries() {
    let ir = Arc::new(load("market_feed_v2.xml"));
    let enc = SbeEncoder::new(ir.clone());
    let snapshot = SbeValue::Composite(SbeValue::map([
        ("sendTime", SbeValue::UInt(1)),
        ("instrumentId", SbeValue::UInt(77)),
        ("lastSeqNo", SbeValue::Null),
        (
            "entries",
            SbeValue::Group(
                (0..150)
                    .map(|i| quote(if i % 2 == 0 { "Buy" } else { "Sell" }, i))
                    .collect(),
            ),
        ),
    ]));
    let trade = SbeValue::Composite(SbeValue::map([
        ("tradeId", SbeValue::UInt(9)),
        ("flags", SbeValue::Set(vec!["Late".into(), "Block".into()])),
        ("features", SbeValue::SetRaw(1 << 63)),
        ("venue", SbeValue::Str("XEXA".into())),
    ]));
    let heartbeat = SbeValue::Composite(SbeValue::map([("sendTime", SbeValue::UInt(2))]));
    let msgs = [(1006, snapshot), (1003, trade), (1001, heartbeat)];
    let mut value = Vec::new();
    enc.encode_envelope(Envelope::U16_DEFAULT, &msgs, &mut value)
        .expect("envelope");

    let h = ir.header_layout;
    let parts: Vec<_> = Envelope::U16_DEFAULT
        .split(&value, h.size)
        .collect::<Result<_, _>>()
        .expect("split");
    let ids: Vec<u64> = parts
        .iter()
        .map(|(_, m)| {
            ByteOrder::LittleEndian
                .read_uint(m, h.template_id.offset as usize, 2)
                .expect("id")
        })
        .collect();
    assert_eq!(ids, [1006, 1003, 1001]);
    let first_prefix = u16::from_le_bytes([value[0], value[1]]) as usize;
    assert_eq!(first_prefix, parts[0].1.len());
    // Snapshot: header 8 + block 20 + dim 2 + 150 × 17 + dim 3 (empty tradesSummary).
    assert_eq!(parts[0].1.len(), 8 + 20 + 2 + 150 * 17 + 3);
    let entries = &ir.messages[&1006].block.groups[0];
    assert_eq!(
        entries.dimension.num_in_group.primitive,
        sbe_otf::Primitive::Uint8
    );
}

/// A v2 encoder acting as version 4 writes exactly what a v1 (version 4) encoder writes.
#[test]
fn older_acting_version_matches_the_older_schema() {
    let v1 = SbeEncoder::new(Arc::new(load("market_feed_v1.xml")));
    let v2 = SbeEncoder::new(Arc::new(load("market_feed_v2.xml")));
    let status = |legs: bool| {
        let mut m = SbeValue::map([
            ("sendTime", SbeValue::UInt(5)),
            ("instrumentId", SbeValue::UInt(3)),
            ("phase", SbeValue::Str("Auction".into())),
            ("reason", SbeValue::Str("volatility".into())),
        ]);
        if legs {
            m.insert("halted".into(), SbeValue::Str("Y".into()));
            m.insert("legs".into(), SbeValue::Group(vec![]));
        }
        SbeValue::Composite(m)
    };
    let mut a = Vec::new();
    let mut b = Vec::new();
    v1.encode(1004, &status(false), &mut a).expect("v1");
    let opts = EncodeOptions {
        acting_version: Some(4),
        ..EncodeOptions::default()
    };
    v2.encode_with(1004, &status(true), &opts, &mut b)
        .expect("v2 as v4");
    assert_eq!(a, b);
    let mut c = Vec::new();
    v2.encode(1004, &status(true), &mut c).expect("v2");
    assert_eq!(
        c.len(),
        a.len() + 1 + 3,
        "halted char + empty legs dimension"
    );
}
