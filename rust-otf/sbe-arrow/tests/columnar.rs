//! Columnar decoder: round trips against the IR-driven encoder and the on-the-fly decoder,
//! envelopes, metadata columns, explicit and atomic rejects, counters.

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::types::{Int32Type, Int64Type};
use arrow_array::{Array, RecordBatch};
use proptest::prelude::*;
use sbe_arrow::{
    DecodeLimits, EncodeOptions, Envelope, MetaColumn, MetaType, MetaValue, NewerVersion,
    PushError, SbeColumnar, SbeDecodeError, SbeEncoder, SbeIr, SbeMapping, SbePlan, SbeValue,
};
use sbe_otf::OtfDecoder;
use serde_json::Value;
use support::*;

/// Metadata of every table of this file: a source offset and an optional key.
fn metadata() -> Vec<MetaColumn> {
    vec![
        MetaColumn::new("offset", MetaType::Int64, false),
        MetaColumn::new("key", MetaType::Binary, true),
    ]
}

fn meta(offset: i64) -> [MetaValue<'static>; 2] {
    [MetaValue::Int64(offset), MetaValue::Null]
}

fn mapping() -> SbeMapping {
    SbeMapping {
        metadata: metadata(),
        ..SbeMapping::default()
    }
}

fn plan(ir: &SbeIr, envelope: Envelope) -> Arc<SbePlan> {
    Arc::new(
        SbePlan::compile_strict(
            ir,
            &SbeMapping {
                envelope,
                ..mapping()
            },
        )
        .expect("plan"),
    )
}

fn batch(dec: &mut SbeColumnar, template: u16) -> RecordBatch {
    dec.finish(template).expect("arrow").expect("rows")
}

/// Acting versions to exercise for a template: every version from the template's, plus one
/// newer than the schema when the header can carry it.
fn versions(ir: &SbeIr, template: u16) -> Vec<u16> {
    let since = ir.messages[&template].since_version;
    let mut v: Vec<u16> = (since..=ir.version).collect();
    let newer = u64::from(ir.version) + 1;
    if newer <= ir.header_layout.version.primitive.mask() >> 1 {
        v.push(newer as u16);
    }
    v
}

fn round_trip_one(rel: &str, ir: &Arc<SbeIr>, seed: u64) {
    let enc = SbeEncoder::new(ir.clone());
    let plan = plan(ir, Envelope::Single);
    let mut dec = SbeColumnar::new(plan, 16);
    let mut rng = Rng(seed);
    for &template in ir.messages.keys() {
        for acting in versions(ir, template) {
            let v = gen_message(ir, template, &mut rng);
            let newer = acting > ir.version;
            let opts = EncodeOptions {
                acting_version: Some(acting),
                extra_root_bytes: if newer { 3 } else { 0 },
                extra_group_bytes: if newer { 2 } else { 0 },
            };
            let mut bytes = Vec::new();
            enc.encode_with(template, &v, &opts, &mut bytes)
                .unwrap_or_else(|e| panic!("{rel} {template} v{acting}: encode {e:?}"));
            let n = dec
                .push(&meta(1), &bytes)
                .unwrap_or_else(|e| panic!("{rel} {template} v{acting} seed {seed}: {e}\n{v:?}"));
            assert_eq!(n, 1);
            let b = batch(&mut dec, template);
            let want = expect_row(ir, template, &v, acting, header_block_length(ir, &bytes));
            assert_eq!(
                row_json(&b, 0),
                want,
                "{rel} template {template} acting {acting} seed {seed}\n{v:?}"
            );
            // Both decoders of the workspace agree.
            let mut otf = OtfJson::default();
            OtfDecoder::new(ir.clone())
                .decode(&bytes, &mut otf)
                .expect("otf decode");
            assert_eq!(
                otf.rows,
                [want],
                "{rel} template {template} acting {acting}"
            );
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// decode(encode(v)) == v on the whole corpus, at every acting version and one newer
    /// version with padded blocks.
    #[test]
    fn corpus_round_trips_at_every_version(seed in any::<u64>()) {
        for rel in CORPUS {
            let ir = Arc::new(load(rel));
            round_trip_one(rel, &ir, seed);
        }
    }

    /// Multi-message envelopes: 1 to 5 messages per buffer, rows routed per template with
    /// their envelope index.
    #[test]
    fn envelopes_round_trip(seed in any::<u64>()) {
        let ir = Arc::new(load("market_feed_v2.xml"));
        let enc = SbeEncoder::new(ir.clone());
        let mut dec = SbeColumnar::new(plan(&ir, Envelope::U16_DEFAULT), 64);
        let mut rng = Rng(seed);
        let ids: Vec<u16> = ir.messages.keys().copied().collect();
        let mut want: BTreeMap<u16, Vec<(i64, i64, Value)>> = BTreeMap::new();
        for offset in 0..8i64 {
            let n = 1 + rng.below(5) as usize;
            let msgs: Vec<(u16, SbeValue)> = (0..n)
                .map(|_| {
                    let t = ids[rng.below(ids.len() as u64) as usize];
                    (t, gen_message(&ir, t, &mut rng))
                })
                .collect();
            let mut value = Vec::new();
            enc.encode_envelope(Envelope::U16_DEFAULT, &msgs, &mut value).expect("encode");
            prop_assert_eq!(dec.push(&meta(offset), &value).expect("push"), n as u32);
            for (i, (t, v)) in msgs.iter().enumerate() {
                let mut one = Vec::new();
                enc.encode(*t, v, &mut one).expect("encode");
                let row = expect_row(&ir, *t, v, ir.version, header_block_length(&ir, &one));
                want.entry(*t).or_default().push((offset, i as i64, row));
            }
        }
        for (t, rows) in want {
            let b = batch(&mut dec, t);
            prop_assert_eq!(b.num_rows(), rows.len());
            let offs = column(&b, "offset").as_primitive::<Int64Type>();
            let idx = column(&b, "_sbe_envelope_index").as_primitive::<Int32Type>();
            for (r, (offset, i, json)) in rows.into_iter().enumerate() {
                prop_assert_eq!(offs.value(r), offset);
                prop_assert_eq!(i64::from(idx.value(r)), i);
                prop_assert_eq!(row_json(&b, r), json);
            }
        }
        prop_assert_eq!(dec.pending().count(), 0);
    }
}

/// A message of version v decoded with the schema of version w.
#[test]
fn messages_cross_schema_versions() {
    // sbe-tool's example-schema/example-extension-schema pair is not wire compatible
    // (`someNumbers` changes length), hence not used here.
    for (old, new) in [("market_feed_v1.xml", "market_feed_v2.xml")] {
        let old_ir = Arc::new(load(old));
        let new_ir = Arc::new(load(new));
        let old_enc = SbeEncoder::new(old_ir.clone());
        let new_enc = SbeEncoder::new(new_ir.clone());
        let mut old_dec = SbeColumnar::new(plan(&old_ir, Envelope::Single), 4);
        let mut new_dec = SbeColumnar::new(plan(&new_ir, Envelope::Single), 4);
        let mut rng = Rng(42);
        for _ in 0..50 {
            for &t in old_ir.messages.keys() {
                // Older producer, newer schema: fields after v are null.
                let v = gen_message(&old_ir, t, &mut rng);
                let mut bytes = Vec::new();
                old_enc.encode(t, &v, &mut bytes).expect("encode old");
                new_dec
                    .push(&meta(0), &bytes)
                    .expect("old message, new schema");
                let bl = header_block_length(&old_ir, &bytes);
                assert_eq!(
                    row_json(&batch(&mut new_dec, t), 0),
                    expect_row(&new_ir, t, &v, old_ir.version, bl),
                    "{old} → {new}, template {t}"
                );
                // Newer producer, older schema: the known fields, as decoded at v.
                let v = gen_message(&new_ir, t, &mut rng);
                let mut bytes = Vec::new();
                new_enc.encode(t, &v, &mut bytes).expect("encode new");
                old_dec
                    .push(&meta(0), &bytes)
                    .expect("new message, old schema");
                let bl = header_block_length(&new_ir, &bytes);
                assert_eq!(
                    row_json(&batch(&mut old_dec, t), 0),
                    expect_row(
                        &old_ir,
                        t,
                        &enums_to_raw(&new_ir, t, &v),
                        new_ir.version,
                        bl
                    ),
                    "{new} → {old}, template {t}"
                );
            }
        }
        assert!(old_dec.counters().newer_version > 0);
    }
}

#[test]
fn metadata_columns_are_copied() {
    let ir = Arc::new(load("market_feed_v2.xml"));
    let enc = SbeEncoder::new(ir.clone());
    let all = SbeMapping {
        metadata: vec![
            MetaColumn::new("ok", MetaType::Boolean, false),
            MetaColumn::new("part", MetaType::Int32, false),
            MetaColumn::new("offset", MetaType::Int64, false),
            MetaColumn::new("received", MetaType::TimestampMicros, false),
            MetaColumn::new("source", MetaType::Utf8, true),
            MetaColumn::new("key", MetaType::Binary, true),
        ],
        ..SbeMapping::default()
    };
    let plan = Arc::new(SbePlan::compile_strict(&ir, &all).expect("plan"));
    let mut dec = SbeColumnar::new(plan, 4);
    let mut bytes = Vec::new();
    let hb = SbeValue::Composite(SbeValue::map([("sendTime", SbeValue::UInt(5))]));
    enc.encode(1001, &hb, &mut bytes).expect("encode");
    let m = [
        MetaValue::Boolean(true),
        MetaValue::Int32(9),
        MetaValue::Int64(123),
        MetaValue::TimestampMicros(1_000_000),
        MetaValue::Utf8("feed-a"),
        MetaValue::Binary(&[0, 1, 2]),
    ];
    dec.push(&m, &bytes).expect("push");
    let m2 = [
        MetaValue::Boolean(false),
        MetaValue::Int32(-1),
        MetaValue::Int64(124),
        MetaValue::TimestampMicros(0),
        MetaValue::Null,
        MetaValue::Null,
    ];
    dec.push(&m2, &bytes).expect("push");
    // Caller errors: wrong count, wrong type, null in a non-nullable column.
    assert_eq!(
        dec.push(&m[..5], &bytes),
        Err(PushError::Metadata { column: 5 })
    );
    let mut bad = m;
    bad[1] = MetaValue::Int64(9);
    assert_eq!(
        dec.push(&bad, &bytes),
        Err(PushError::Metadata { column: 1 })
    );
    bad[1] = MetaValue::Null;
    assert_eq!(
        dec.push(&bad, &bytes),
        Err(PushError::Metadata { column: 1 })
    );
    assert_eq!(dec.counters().rejected, 0);
    let b = batch(&mut dec, 1001);
    assert_eq!(b.num_rows(), 2);
    let row0 = |name: &str| cell(column(&b, name), 0);
    let row1 = |name: &str| cell(column(&b, name), 1);
    assert_eq!(row0("ok"), true);
    assert_eq!(row1("ok"), false);
    assert_eq!(row0("part"), 9);
    assert_eq!(row0("offset"), 123);
    assert_eq!(row0("received"), 1_000_000);
    assert_eq!(row0("source"), "feed-a");
    assert_eq!(row1("source"), Value::Null);
    assert_eq!(row0("key"), "000102");
    assert_eq!(row1("key"), Value::Null);
    assert!(b.column_by_name("_sbe_envelope_index").is_none());
    assert_eq!(row0("sendTime"), "5");
    assert_eq!(b.schema(), dec.plan().arrow_schema(1001).expect("schema"));
}

fn heartbeat(ir: &Arc<SbeIr>) -> Vec<u8> {
    let mut out = Vec::new();
    SbeEncoder::new(ir.clone())
        .encode(
            1001,
            &SbeValue::Composite(SbeValue::map([("sendTime", SbeValue::UInt(5))])),
            &mut out,
        )
        .expect("encode");
    out
}

/// Rejects carry reason, position and raw bytes; the buffer is all-or-nothing.
#[test]
fn rejects_are_explicit_and_atomic() {
    let ir = Arc::new(load("market_feed_v2.xml"));
    let hb = heartbeat(&ir);
    let mut dec = SbeColumnar::new(plan(&ir, Envelope::U16_DEFAULT), 4);
    let frame = |m: &[u8]| {
        let mut v = (m.len() as u16).to_le_bytes().to_vec();
        v.extend_from_slice(m);
        v
    };
    dec.push(&meta(0), &frame(&hb)).expect("valid");

    // A valid message, then a truncated frame: nothing of the value is kept.
    let mut v = frame(&hb);
    v.extend_from_slice(&[20, 0, 1, 2]);
    let r = dec.push(&meta(1), &v).expect_reject("truncated envelope");
    assert_eq!(r.kind(), "bad_envelope");
    assert_eq!((r.envelope_index, r.position), (1, hb.len() + 2));
    assert_eq!(r.raw, [20, 0, 1, 2]);
    assert_eq!(dec.rows(1001), 1);

    // Second message of the value with an unknown template.
    let mut bad = hb.clone();
    bad[2..4].copy_from_slice(&999u16.to_le_bytes());
    let mut v = frame(&hb);
    v.extend(frame(&bad));
    let r = dec.push(&meta(2), &v).expect_reject("unknown template");
    assert_eq!(r.error, SbeDecodeError::UnknownTemplate(999));
    assert_eq!(
        (r.envelope_index, r.message_offset, r.position),
        (1, hb.len() + 4, hb.len() + 4)
    );
    assert_eq!(r.raw, bad);
    assert_eq!(dec.rows(1001), 1);

    let cases: Vec<(Vec<u8>, &str, usize)> = vec![
        (hb[..5].to_vec(), "bad_envelope", 0),
        (
            {
                let mut m = hb.clone();
                m[4] = 99;
                m
            },
            "schema_mismatch",
            0,
        ),
        (
            {
                let mut m = hb.clone();
                m[0] = 4; // blockLength 4 < sendTime (8 bytes) present at v7 
                m
            },
            "short_block",
            8,
        ),
        (
            {
                let mut m = hb.clone();
                m[6] = 0; // the same at version 0
                m[0] = 4;
                m
            },
            "short_block",
            8,
        ),
        (
            {
                let mut m = hb.clone();
                m.push(0);
                m
            },
            "trailing_bytes",
            16,
        ),
        (
            {
                let mut m = hb.clone();
                m.truncate(12);
                m
            },
            "truncated",
            8,
        ),
    ];
    for (msg, kind, at) in cases {
        let r = dec.push(&meta(3), &frame(&msg)).expect_reject(kind);
        if kind != "bad_envelope" {
            assert_eq!((r.kind(), r.position), (kind, at + 2), "{r}");
            assert_eq!(r.raw, msg);
        }
        assert_eq!(dec.rows(1001), 1, "{kind}");
    }
    let r = dec.push(&meta(4), &[]).expect_reject("empty");
    assert_eq!(
        r.error,
        SbeDecodeError::Envelope(sbe_arrow::EnvelopeError::Empty)
    );
    let c = dec.counters();
    assert_eq!((c.messages, c.rejected), (1, 9));
    let b = batch(&mut dec, 1001);
    assert_eq!(b.num_rows(), 1);
    assert_eq!(cell(column(&b, "offset"), 0), 0);
}

#[test]
fn version_and_utf8_rejects() {
    let ir = Arc::new(load("market_feed_v2.xml"));
    let enc = SbeEncoder::new(ir.clone());
    let mut dec = SbeColumnar::new(plan(&ir, Envelope::Single), 4);
    // Statistics exists since version 3.
    let mut m = Vec::new();
    let opts = EncodeOptions {
        acting_version: Some(3),
        ..EncodeOptions::default()
    };
    let stats = SbeValue::Composite(SbeValue::map([("sendTime", SbeValue::UInt(1))]));
    enc.encode_with(1005, &stats, &opts, &mut m)
        .expect("encode");
    dec.push(&meta(0), &m).expect("v3");
    m[6] = 2;
    let r = dec.push(&meta(1), &m).expect_reject("v2");
    assert_eq!(
        r.error,
        SbeDecodeError::VersionBelowTemplate {
            version: 2,
            since: 3
        }
    );
    // Non-ASCII byte in an ASCII char array (Trade.venue, char4).
    let trade = SbeValue::Composite(SbeValue::map([(
        "venue",
        SbeValue::Bytes(vec![b'X', 0xE9]),
    )]));
    let mut t = Vec::new();
    enc.encode(1003, &trade, &mut t).expect("encode");
    let r = dec.push(&meta(2), &t).expect_reject("bad ascii");
    assert_eq!(r.kind(), "bad_utf8");
}

/// A template refused by the plan only rejects its own messages.
#[test]
fn refused_template_rejects_its_messages_only() {
    let xml = r#"<sbe:messageSchema xmlns:sbe="http://fixprotocol.io/2016/sbe" id="9" version="0">
      <types>
        <composite name="messageHeader">
          <type name="blockLength" primitiveType="uint16"/><type name="templateId" primitiveType="uint16"/>
          <type name="schemaId" primitiveType="uint16"/><type name="version" primitiveType="uint16"/>
        </composite>
        <composite name="groupSizeEncoding">
          <type name="blockLength" primitiveType="uint16"/><type name="numInGroup" primitiveType="uint16"/>
        </composite>
      </types>
      <sbe:message name="Good" id="1"><field name="a" id="1" type="int32"/></sbe:message>
      <sbe:message name="Bad" id="2"><field name="b" id="1" type="int32"/><field name="B" id="2" type="int8"/></sbe:message>
    </sbe:messageSchema>"#;
    let ir = Arc::new(SbeIr::from_xml(xml).expect("ir"));
    let p = Arc::new(SbePlan::compile(&ir, &mapping()).expect("plan"));
    assert!(p.failed.contains_key(&2));
    let mut dec = SbeColumnar::new(p, 4);
    let enc = SbeEncoder::new(ir);
    let mut good = Vec::new();
    enc.encode(
        1,
        &SbeValue::Composite(SbeValue::map([("a", SbeValue::Int(-4))])),
        &mut good,
    )
    .expect("encode");
    let mut bad = Vec::new();
    enc.encode(
        2,
        &SbeValue::Composite(SbeValue::map([
            ("b", SbeValue::Int(1)),
            ("B", SbeValue::Int(2)),
        ])),
        &mut bad,
    )
    .expect("encode");
    dec.push(&meta(0), &good).expect("good template");
    let r = dec.push(&meta(1), &bad).expect_reject("refused template");
    assert_eq!(r.error, SbeDecodeError::TemplateUnavailable(2));
    assert_eq!(r.kind(), "plan_error");
    assert_eq!(cell(column(&batch(&mut dec, 1), "a"), 0), -4);
}

#[test]
fn per_message_limits_bound_the_output() {
    let ir = Arc::new(load("market_feed_v2.xml"));
    let enc = SbeEncoder::new(ir.clone());
    let snapshot = |n: usize| {
        let e: Vec<_> = (0..n)
            .map(|i| SbeValue::map([("price", SbeValue::Int(i as i64))]))
            .collect();
        let mut out = Vec::new();
        enc.encode(
            1006,
            &SbeValue::Composite(SbeValue::map([("entries", SbeValue::Group(e))])),
            &mut out,
        )
        .expect("encode");
        out
    };
    let limits = DecodeLimits {
        max_entries_per_value: 10,
        ..DecodeLimits::default()
    };
    let mut dec = SbeColumnar::with_limits(plan(&ir, Envelope::Single), 4, limits);
    dec.push(&meta(0), &snapshot(10)).expect("10 entries");
    let r = dec
        .push(&meta(1), &snapshot(11))
        .expect_reject("11 entries");
    assert_eq!(r.kind(), "too_many_entries");
    let limits = DecodeLimits {
        max_row_bytes_per_value: 300,
        ..DecodeLimits::default()
    };
    let mut dec = SbeColumnar::with_limits(plan(&ir, Envelope::Single), 4, limits);
    dec.push(&meta(0), &snapshot(1)).expect("1 entry");
    let r = dec
        .push(&meta(1), &snapshot(150))
        .expect_reject("150 entries");
    assert_eq!(r.kind(), "row_budget");
    // A count announcing more entries than the bytes left is refused before any row.
    let mut m = snapshot(2);
    m[8 + 20 + 1] = 200;
    let r = dec.push(&meta(2), &m).expect_reject("bad count");
    assert_eq!((r.kind(), r.position), ("bad_length", 28));
    assert_eq!(dec.rows(1006), 1);
}

#[test]
fn counters_track_unknown_values() {
    let ir = Arc::new(load("market_feed_v2.xml"));
    let enc = SbeEncoder::new(ir.clone());
    let mut dec = SbeColumnar::new(plan(&ir, Envelope::Single), 4);
    let trade = SbeValue::Composite(SbeValue::map([
        ("venue", SbeValue::Str("XPAR".into())),
        ("aggressor", SbeValue::EnumRaw(17)),
        ("flags", SbeValue::SetRaw(1 << 9 | 1)),
    ]));
    let mut t = Vec::new();
    enc.encode(1003, &trade, &mut t).expect("encode");
    dec.push(&meta(0), &t).expect("push");
    let c = dec.counters();
    assert_eq!((c.unknown_enum, c.unknown_set_bits), (1, 1));
    let b = batch(&mut dec, 1003);
    assert_eq!(cell(column(&b, "aggressor"), 0), "17");
    assert_eq!(
        cell(column(&b, "flags"), 0),
        serde_json::json!({"OffBook": true, "Cancelled": false, "Late": false, "Block": false})
    );
}

/// Hand-computed bytes of `custom_header_bigendian.xml` (the encoder test vector, read
/// back): header found by name, big-endian, u8 version, dimension with numInGroup first.
#[test]
fn decodes_the_hand_computed_custom_header_vector() {
    let ir = Arc::new(load("custom_header_bigendian.xml"));
    let mut dec = SbeColumnar::new(plan(&ir, Envelope::Single), 4);
    #[rustfmt::skip]
    let bytes: Vec<u8> = vec![
        0, 2, 0, 51, 2, 0, 0, 14, 0, 0, 0, 0,
        1, 244,
        255, 255, 255, 255, 255, 255, 255, 254,
        255, 255, 255, 255,
        1, 0, 0, 4,
        0, 0, 0, 7, 0, 1, b'x',
        0, 2, b'o', b'k',
    ];
    dec.push(&meta(0), &bytes).expect("push");
    let b = batch(&mut dec, 2);
    let row = row_json(&b, 0);
    assert_eq!(row["status"], "Failed");
    assert_eq!(row["count"], -2);
    assert_eq!(row["extended"], Value::Null);
    assert_eq!(
        row["items"],
        serde_json::json!([{"value": 7, "label": "x"}])
    );
    assert_eq!(row["detail"], "ok");
    assert_eq!(row["_sbe_block_length"], 14);
    assert_eq!(row["_sbe_schema_version"], 2);
}

/// Rows accumulate across pushes and `finish` empties the table; capacity is reused.
#[test]
fn finish_resets_and_reuses() {
    let ir = Arc::new(load("market_feed_v2.xml"));
    let hb = heartbeat(&ir);
    let mut dec = SbeColumnar::new(plan(&ir, Envelope::Single), 2);
    let empty = dec.buffered_bytes();
    for round in 0..3 {
        for i in 0..5 {
            dec.push(&meta(i), &hb).expect("push");
        }
        assert_eq!(dec.pending().collect::<Vec<_>>(), [1001]);
        let all = dec.finish_all().expect("finish");
        assert_eq!(all.len(), 1, "round {round}");
        assert_eq!(all[0].1.num_rows(), 5);
        assert_eq!(dec.rows(1001), 0);
        assert!(dec.finish(1001).expect("arrow").is_none());
        assert_eq!(dec.buffered_bytes(), empty);
    }
    assert!(dec.finish(4242).expect("unknown").is_none());
    let b = all_null_check(&mut dec, &hb);
    assert_eq!(b.column(0).null_count(), 0);
}

fn all_null_check(dec: &mut SbeColumnar, hb: &[u8]) -> RecordBatch {
    dec.push(&meta(0), hb).expect("push");
    batch(dec, 1001)
}

/// Mapping options and null/constant conventions: `uint64` as long, timestamp hints,
/// NaN nulls, nullable array items, constants, `char` with an explicit `nullValue`.
#[test]
fn mapping_options_and_null_conventions() {
    let xml = r#"<sbe:messageSchema xmlns:sbe="http://fixprotocol.io/2016/sbe" id="8" version="0">
      <types>
        <composite name="messageHeader">
          <type name="blockLength" primitiveType="uint16"/><type name="templateId" primitiveType="uint16"/>
          <type name="schemaId" primitiveType="uint16"/><type name="version" primitiveType="uint16"/>
        </composite>
        <composite name="groupSizeEncoding">
          <type name="blockLength" primitiveType="uint16"/><type name="numInGroup" primitiveType="uint16"/>
        </composite>
        <type name="Ts" primitiveType="int64" semanticType="UTCTimestamp"/>
        <type name="TsU" primitiveType="uint64" semanticType="UTCTimestamp" presence="optional"/>
        <type name="OF" primitiveType="float" presence="optional"/>
        <type name="OD" primitiveType="double" presence="optional"/>
        <type name="Arr" primitiveType="int16" length="3" presence="optional"/>
        <type name="K" primitiveType="uint32" presence="constant">42</type>
        <type name="KS" primitiveType="char" length="3" presence="constant">ABC</type>
        <type name="C1" primitiveType="char" presence="optional" nullValue="?"/>
      </types>
      <sbe:message name="M" id="1">
        <field name="ts" id="1" type="Ts"/><field name="tsu" id="2" type="TsU"/>
        <field name="big" id="3" type="uint64"/><field name="of" id="4" type="OF"/>
        <field name="od" id="5" type="OD"/><field name="arr" id="6" type="Arr"/>
        <field name="k" id="7" type="K"/><field name="ks" id="8" type="KS"/>
        <field name="c1" id="9" type="C1"/>
      </sbe:message>
    </sbe:messageSchema>"#;
    let ir = Arc::new(SbeIr::from_xml(xml).expect("ir"));
    let mapping = |unit| SbeMapping {
        uint64: sbe_arrow::Uint64As::Long,
        timestamp_hints: [("UTCTimestamp".to_owned(), unit)].into(),
        ..mapping()
    };
    let ns = arrow_schema::TimeUnit::Nanosecond;
    let plan = Arc::new(SbePlan::compile_strict(&ir, &mapping(ns)).expect("plan"));
    let mut dec = SbeColumnar::new(plan, 4);
    let enc = SbeEncoder::new(ir.clone());
    let msg = |c1: &str, ts: i64| {
        let mut out = Vec::new();
        enc.encode(
            1,
            &SbeValue::Composite(SbeValue::map([
                ("ts", SbeValue::Int(ts)),
                ("tsu", SbeValue::Null),
                ("big", SbeValue::UInt(u64::MAX - 1)),
                ("of", SbeValue::Null),
                ("od", SbeValue::Float(2.5)),
                (
                    "arr",
                    SbeValue::Array(vec![SbeValue::Int(1), SbeValue::Null, SbeValue::Int(-3)]),
                ),
                ("c1", SbeValue::Str(c1.into())),
            ])),
            &mut out,
        )
        .expect("encode");
        out
    };
    dec.push(&meta(0), &msg("?", 1_700_000_000_123_456_789))
        .expect("push");
    dec.push(&meta(1), &msg("x", -1_500)).expect("push");
    let b = batch(&mut dec, 1);
    let row = |r| row_json(&b, r);
    assert_eq!(
        row(0),
        serde_json::json!({
            "_sbe_template_id": 1, "_sbe_schema_version": 0, "_sbe_block_length": 43,
            "ts": 1_700_000_000_123_456i64, "tsu": null, "big": -2, "of": null, "od": 2.5,
            "arr": [1, null, -3], "k": 42, "ks": "ABC", "c1": null
        })
    );
    // Nanoseconds floor to the microsecond below.
    assert_eq!(
        (row(1)["ts"].clone(), row(1)["c1"].clone()),
        (Value::from(-2), Value::from("x"))
    );
    assert!(matches!(
        b.schema().field_with_name("ts").expect("ts").data_type(),
        arrow_schema::DataType::Timestamp(arrow_schema::TimeUnit::Microsecond, Some(_))
    ));

    let s = arrow_schema::TimeUnit::Second;
    let plan = Arc::new(SbePlan::compile_strict(&ir, &mapping(s)).expect("plan"));
    let mut dec = SbeColumnar::new(plan, 4);
    dec.push(&meta(0), &msg("x", 1_700_000_000))
        .expect("seconds");
    let r = dec
        .push(&meta(1), &msg("x", i64::MAX / 2))
        .expect_reject("overflow");
    assert_eq!(r.error, SbeDecodeError::TimestampOverflow { at: 8 });
    assert_eq!(
        cell(column(&batch(&mut dec, 1), "ts"), 0),
        1_700_000_000_000_000i64
    );
}

/// Probe schema: version 1, a root without fields and a group whose only field
/// exists since version 1, so a version-0 entry takes no byte on the wire.
const PROBE: &str = r#"<sbe:messageSchema xmlns:sbe="http://fixprotocol.io/2016/sbe" id="1" version="1">
  <types>
    <composite name="messageHeader">
      <type name="blockLength" primitiveType="uint16"/><type name="templateId" primitiveType="uint16"/>
      <type name="schemaId" primitiveType="uint16"/><type name="version" primitiveType="uint16"/>
    </composite>
    <composite name="groupSizeEncoding">
      <type name="blockLength" primitiveType="uint16"/><type name="numInGroup" primitiveType="uint16"/>
    </composite>
    <composite name="blob">
      <type name="length" primitiveType="uint16"/><type name="varData" primitiveType="uint8" length="0"/>
    </composite>
  </types>
  <sbe:message name="M" id="1">
    <group name="g" id="2"><field name="x" id="3" type="uint32" sinceVersion="1"/></group>
    <data name="d" id="4" type="blob"/>
  </sbe:message>
</sbe:messageSchema>"#;

/// `[u16 len][header bl=0 tid=1 sid=1 ver][dim bl=0 num][data len=d.len()][d]`.
fn probe_frame(version: u16, entries: u16, d: &[u8]) -> Vec<u8> {
    let mut m = Vec::new();
    for x in [0u16, 1, 1, version, 0, entries, d.len() as u16] {
        m.extend_from_slice(&x.to_le_bytes());
    }
    m.extend_from_slice(d);
    let mut f = (m.len() as u16).to_le_bytes().to_vec();
    f.extend(m);
    f
}

fn probe_decoder(limits: DecodeLimits) -> SbeColumnar {
    let ir = SbeIr::from_xml(PROBE).expect("probe schema");
    SbeColumnar::with_limits(plan(&ir, Envelope::U16_DEFAULT), 4, limits)
}

/// Limits apply to the whole buffer.
#[test]
fn per_value_limits_bound_the_output() {
    // 1 000 frames of 65 535 zero-byte entries in 16 000 bytes.
    let mut dec = probe_decoder(DecodeLimits::default());
    dec.push(&meta(0), &probe_frame(0, 1, b"")).expect("warm");
    let before = dec.buffered_bytes();
    let value: Vec<u8> = (0..1_000)
        .flat_map(|_| probe_frame(0, 65_535, b""))
        .collect();
    assert_eq!(value.len(), 16_000);
    let r = dec.push(&meta(1), &value).expect_reject("empty entries");
    assert_eq!((r.kind(), r.envelope_index), ("too_many_entries", 1));
    assert_eq!(dec.buffered_bytes(), before);
    // Exactly the limit is accepted, one entry more is not (empty entries count).
    let limits = DecodeLimits {
        max_entries_per_value: 10,
        ..DecodeLimits::default()
    };
    let mut dec = probe_decoder(limits);
    let ten: Vec<u8> = [probe_frame(0, 4, b""), probe_frame(0, 6, b"")].concat();
    assert_eq!(dec.push(&meta(0), &ten).expect("10 entries"), 2);
    let eleven: Vec<u8> = [ten.clone(), probe_frame(0, 1, b"")].concat();
    let r = dec.push(&meta(1), &eleven).expect_reject("11 entries");
    assert_eq!(r.kind(), "too_many_entries");

    // 0.5 MiB of metadata copied on each of 2 000 minimal messages: 1 GB without the
    // budget, rejected once the 64 MiB are spent.
    let big = vec![b'h'; 512 << 10];
    let m = [MetaValue::Int64(2), MetaValue::Binary(&big)];
    let mut dec = probe_decoder(DecodeLimits::default());
    let before = dec.buffered_bytes();
    let value: Vec<u8> = (0..2_000).flat_map(|_| probe_frame(0, 0, b"")).collect();
    let r = dec.push(&m, &value).expect_reject("metadata");
    assert_eq!(r.kind(), "row_budget");
    assert!(
        r.envelope_index > 100 && r.envelope_index < 140,
        "{}",
        r.envelope_index
    );
    assert_eq!(dec.buffered_bytes(), before);
    // The copied data count too.
    let limits = DecodeLimits {
        max_row_bytes_per_value: 1 << 10,
        ..DecodeLimits::default()
    };
    let mut dec = probe_decoder(limits);
    let r = dec
        .push(&meta(3), &probe_frame(1, 0, &[7; 2000]))
        .expect_reject("data");
    assert_eq!(r.kind(), "row_budget");
    // Limits are capped at i32::MAX.
    let mut dec = probe_decoder(DecodeLimits {
        max_entries_per_value: u64::MAX,
        max_row_bytes_per_value: u64::MAX,
    });
    dec.push(&meta(4), &probe_frame(0, 3, b""))
        .expect("capped limits");
}

/// A full batch is not a reject; the retry after `finish`
/// succeeds; a value too large for an empty batch is a final `too_large`.
#[test]
fn full_batch_then_retry() {
    let mut dec = probe_decoder(DecodeLimits::default());
    dec.set_max_column_bytes(100);
    let v = probe_frame(1, 0, &[1; 60]);
    dec.push(&meta(0), &v).expect("first fits");
    let counters = dec.counters();
    let before = dec.buffered_bytes();
    assert_eq!(dec.push(&meta(1), &v), Err(PushError::Full { template: 1 }));
    assert_eq!(dec.counters(), counters, "a full batch is not counted");
    assert_eq!(dec.buffered_bytes(), before);
    let b = dec.finish_all().expect("arrow");
    assert_eq!(b[0].1.num_rows(), 1);
    assert_eq!(dec.push(&meta(1), &v).expect("retry"), 1);
    assert_eq!(cell(column(&batch(&mut dec, 1), "offset"), 0), 1);
    // Too large for an empty batch: final, counted, never `Full`.
    let r = dec
        .push(&meta(2), &probe_frame(1, 0, &[1; 150]))
        .expect_reject("too large");
    assert_eq!(r.error, SbeDecodeError::TooLarge { template: 1 });
    assert_eq!(dec.counters().rejected, 1);
    // Envelope of two messages on an empty table: the second overflows, still final.
    let two = [probe_frame(1, 0, &[1; 60]), probe_frame(1, 0, &[1; 60])].concat();
    let r = dec.push(&meta(3), &two).expect_reject("too large envelope");
    assert_eq!((r.kind(), r.envelope_index), ("too_large", 1));
    assert_eq!(dec.rows(1), 0);
}

/// `NewerVersion::Reject` refuses messages newer than the schema.
#[test]
fn newer_version_policy() {
    let ir = Arc::new(load("market_feed_v1.xml"));
    let v2 = Arc::new(load("market_feed_v2.xml"));
    let hb = heartbeat(&v2);
    let tolerate = Arc::new(SbePlan::compile_strict(&ir, &mapping()).expect("plan"));
    let reject = Arc::new(
        SbePlan::compile_strict(
            &ir,
            &SbeMapping {
                newer_version: NewerVersion::Reject,
                ..mapping()
            },
        )
        .expect("plan"),
    );
    SbeColumnar::new(tolerate, 4)
        .push(&meta(0), &hb)
        .expect("tolerated");
    let r = SbeColumnar::new(reject.clone(), 4)
        .push(&meta(0), &hb)
        .expect_reject("newer");
    assert_eq!(r.error, SbeDecodeError::BadVersion { got: 7 });
    let mut own = Vec::new();
    SbeEncoder::new(ir.clone())
        .encode(
            1001,
            &SbeValue::Composite(SbeValue::map([("sendTime", SbeValue::UInt(1))])),
            &mut own,
        )
        .expect("encode");
    SbeColumnar::new(reject, 4)
        .push(&meta(0), &own)
        .expect("same version");
}

/// The reject reasons are frozen; `Full`, `Metadata` and `Internal` have none.
#[test]
fn reject_reasons_are_frozen() {
    use SbeDecodeError::*;
    let all = [
        Envelope(sbe_arrow::EnvelopeError::Empty),
        Truncated { at: 0 },
        BadLength { at: 0 },
        SchemaMismatch { got: 0 },
        UnknownTemplate(0),
        TemplateUnavailable(0),
        BadVersion { got: 0 },
        VersionBelowTemplate {
            version: 0,
            since: 0,
        },
        ShortBlock {
            at: 0,
            block_length: 0,
            needed: 0,
        },
        BadUtf8 { at: 0 },
        TimestampOverflow { at: 0 },
        TrailingBytes { at: 0 },
        TooManyEntries { at: 0, count: 0 },
        RowBudget { at: 0 },
        TooLarge { template: 0 },
    ];
    // Exhaustive: a new variant fails to compile here until it is added above.
    for e in &all {
        match e {
            Envelope(_)
            | Truncated { .. }
            | BadLength { .. }
            | SchemaMismatch { .. }
            | UnknownTemplate(_)
            | TemplateUnavailable(_)
            | BadVersion { .. }
            | VersionBelowTemplate { .. }
            | ShortBlock { .. }
            | BadUtf8 { .. }
            | TimestampOverflow { .. }
            | TrailingBytes { .. }
            | TooManyEntries { .. }
            | RowBudget { .. }
            | TooLarge { .. } => {}
        }
    }
    let kinds: Vec<&str> = all.iter().map(SbeDecodeError::kind).collect();
    assert_eq!(
        kinds,
        [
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
        ]
    );
    assert!(PushError::Full { template: 1 }.reject().is_none());
    assert!(PushError::Metadata { column: 0 }.reject().is_none());
}

/// The capacity of an exceptional batch is given back by `finish`.
#[test]
fn peak_capacity_is_released() {
    let mut dec = probe_decoder(DecodeLimits::default());
    let small = probe_frame(1, 0, &[1; 8]);
    dec.push(&meta(0), &small).expect("small");
    dec.finish_all().expect("finish");
    let steady = dec.reserved_bytes();
    for i in 0..4 {
        dec.push(&meta(i), &probe_frame(1, 0, &[2; 60_000]))
            .expect("big");
    }
    dec.finish_all().expect("finish");
    let after_peak = dec.reserved_bytes();
    dec.push(&meta(9), &small).expect("small");
    dec.finish_all().expect("finish");
    assert!(
        dec.reserved_bytes() < after_peak,
        "{} !< {after_peak}",
        dec.reserved_bytes()
    );
    assert!(
        dec.reserved_bytes() <= steady + (64 << 10),
        "{} vs {steady}",
        dec.reserved_bytes()
    );
    assert!(dec.buffered_bytes() <= dec.reserved_bytes());
}

/// Tester finding (T4.3b): an absurd capacity hint is capped instead of aborting.
#[test]
fn oversized_capacity_hint_is_capped() {
    let ir = load("market_feed_v1.xml");
    let mut dec = SbeColumnar::new(plan(&ir, Envelope::Single), usize::MAX / 2);
    assert!(dec.reserved_bytes() > 0);
    dec.push(&meta(0), &heartbeat(&Arc::new(load("market_feed_v1.xml"))))
        .expect("push");
}

/// Two templates, each a blob, in u16 envelopes (`Full` contract tests).
fn blobs_decoder(cap: usize) -> SbeColumnar {
    let ir = SbeIr::from_xml(
        r#"<sbe:messageSchema xmlns:sbe="http://fixprotocol.io/2016/sbe" id="3" version="0">
  <types>
    <composite name="messageHeader">
      <type name="blockLength" primitiveType="uint16"/><type name="templateId" primitiveType="uint16"/>
      <type name="schemaId" primitiveType="uint16"/><type name="version" primitiveType="uint16"/>
    </composite>
    <composite name="blob">
      <type name="length" primitiveType="uint16"/><type name="varData" primitiveType="uint8" length="0"/>
    </composite>
  </types>
  <sbe:message name="A" id="1"><data name="d" id="1" type="blob"/></sbe:message>
  <sbe:message name="B" id="2"><data name="d" id="1" type="blob"/></sbe:message>
</sbe:messageSchema>"#,
    )
    .expect("blobs");
    let mut dec = SbeColumnar::new(plan(&ir, Envelope::U16_DEFAULT), 4);
    dec.set_max_column_bytes(cap);
    dec
}

fn blobs_value(msgs: &[(u16, usize)]) -> Vec<u8> {
    let mut v = Vec::new();
    for &(t, n) in msgs {
        let mut m = Vec::new();
        for x in [0u16, t, 3, 0, n as u16] {
            m.extend_from_slice(&x.to_le_bytes());
        }
        m.extend(std::iter::repeat_n(7u8, n));
        v.extend_from_slice(&(m.len() as u16).to_le_bytes());
        v.extend(m);
    }
    v
}

/// the `finish_all` contract: two nearly full tables, one `Full`, then success;
/// a value overflowing an empty table alone is `too_large` at once, whatever the other
/// tables hold.
#[test]
fn full_contract_with_finish_all() {
    let mut dec = blobs_decoder(10_000);
    dec.push(&meta(0), &blobs_value(&[(1, 9_000), (2, 9_000)]))
        .expect("fill both");
    let v = blobs_value(&[(1, 2_000), (2, 2_000)]);
    assert!(matches!(
        dec.push(&meta(1), &v),
        Err(PushError::Full { .. })
    ));
    assert_eq!(dec.finish_all().expect("arrow").len(), 2);
    assert_eq!(dec.push(&meta(1), &v).expect("retry"), 2);

    let mut dec = blobs_decoder(1_000);
    dec.push(&meta(0), &blobs_value(&[(2, 10)]))
        .expect("B has a row");
    let r = dec
        .push(&meta(1), &blobs_value(&[(2, 10), (1, 1_001)]))
        .expect_reject("A overflows alone");
    assert_eq!(r.error, SbeDecodeError::TooLarge { template: 1 });
    assert_eq!(dec.rows(2), 1, "B keeps its row");
}

proptest! {
    /// `Full → finish_all → retry` takes at most two attempts on random envelopes and
    /// column caps; every value ends accepted or rejected `too_large`.
    #[test]
    fn full_retry_loop_terminates(seed in any::<u64>()) {
        let mut rng = Rng(seed);
        let cap = 1 + rng.below(5_000) as usize;
        let mut dec = blobs_decoder(cap);
        let (mut rows, mut rejected) = (0u64, 0u64);
        for o in 0..40 {
            let msgs: Vec<(u16, usize)> = (0..1 + rng.below(4))
                .map(|_| (1 + rng.below(2) as u16, rng.below(cap as u64 * 3 / 2) as usize))
                .collect();
            let v = blobs_value(&msgs);
            let mut tries = 0;
            loop {
                tries += 1;
                prop_assert!(tries <= 2, "value {o}: Full twice (cap {cap})");
                match dec.push(&meta(o), &v) {
                    Ok(k) => {
                        rows += u64::from(k);
                        break;
                    }
                    Err(PushError::Full { .. }) => {
                        dec.finish_all().expect("arrow");
                    }
                    Err(PushError::Reject(r)) => {
                        prop_assert_eq!(r.kind(), "too_large");
                        rejected += 1;
                        break;
                    }
                    Err(e) => panic!("{e}"),
                }
            }
        }
        let c = dec.counters();
        prop_assert_eq!((c.messages, c.rejected), (rows, rejected));
    }
}

/// `raw` is a bounded excerpt of the offending message.
#[test]
fn reject_raw_is_a_bounded_excerpt() {
    let mut dec = probe_decoder(DecodeLimits::default());
    let mut v = probe_frame(1, 0, &[9; 6_000]);
    // One byte past the message, inside its frame: trailing bytes at the schema version.
    v.push(0);
    let n = (v.len() - 2) as u16;
    v[..2].copy_from_slice(&n.to_le_bytes());
    let r = dec.push(&meta(0), &v).expect_reject("trailing");
    assert_eq!(r.kind(), "trailing_bytes");
    assert_eq!(r.raw.len(), sbe_arrow::RAW_EXCERPT_BYTES);
    assert_eq!(r.raw[..], v[2..2 + sbe_arrow::RAW_EXCERPT_BYTES]);
}
