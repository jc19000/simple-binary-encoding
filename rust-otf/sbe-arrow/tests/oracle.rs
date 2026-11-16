//! Field-by-field decoding of messages written by an independent hand-made SBE
//! writer (`writer`), little- and big-endian, nulls, groups, varData, versions
//! (older and newer producers, padding), and confrontation of the crate encoder with that
//! writer (byte equality).

mod support;
mod writer;

use arrow_array::RecordBatch;
use sbe_arrow::{
    ByteOrder, EncodeOptions, Envelope, LengthCovers, SbeColumnar, SbeEncoder, SbeMapping,
    SbeValue, Uint64As,
};
use serde_json::{Value, json};
use support::{cell, column, row_json};
use writer::*;

fn decode_all(rel: &str, mapping: SbeMapping, values: &[Vec<u8>]) -> (SbeColumnar, Vec<u32>) {
    let mut d = SbeColumnar::new(plan_of(rel, mapping), 4);
    let mut n = Vec::new();
    for (i, v) in values.iter().enumerate() {
        n.push(
            d.push(&meta(i as i64), v)
                .unwrap_or_else(|e| panic!("{rel} value {i}: {e}")),
        );
    }
    (d, n)
}

fn batch(d: &mut SbeColumnar, t: u16) -> RecordBatch {
    d.finish(t).expect("arrow").expect("rows")
}

fn rows(b: &RecordBatch) -> Vec<Value> {
    (0..b.num_rows()).map(|i| row_json(b, i)).collect()
}

fn only(w: W) -> Vec<u8> {
    w.b
}

// ------------------------------------------------------------------ market_feed_v1 (LE)

fn trades() -> [Trade; 3] {
    [
        Trade {
            send: 1_700_000_000_000_000_123,
            instr: 4_294_967_294,
            trade_id: u64::MAX - 1,
            price: -9_223_372_036_854_775_807,
            qty: u64::MAX,
            aggressor: 2,
            flags: 1 | 1 << 7 | 1 << 3,
            venue: *b"AB\0\0",
            ..Trade::default()
        },
        Trade {
            send: 0,
            instr: u32::MAX,
            trade_id: 0,
            price: i64::MIN,
            qty: 0,
            aggressor: 255,
            flags: 0,
            venue: *b"XPAR",
            ..Trade::default()
        },
        Trade {
            aggressor: 9,
            flags: 2,
            venue: *b"\0BCD",
            ..Trade::default()
        },
    ]
}

#[test]
fn feed_trade_fields_nulls_enums_sets_chars() {
    let values: Vec<Vec<u8>> = trades()
        .iter()
        .map(|t| {
            let mut w = W::le();
            feed_trade(&mut w, 4, None, 0, t);
            only(w)
        })
        .collect();
    assert_eq!(values[0].len(), 8 + 43);
    let (mut d, _) = decode_all("market_feed_v1.xml", mapping(), &values);
    let c = d.counters();
    assert_eq!(c.messages, 3);
    assert_eq!(c.unknown_enum, 1, "aggressor 9 has no name");
    assert_eq!(c.unknown_set_bits, 1, "bit 3 of flags has no choice");
    let b = batch(&mut d, 1003);
    let flags = |o, c, l| json!({"OffBook": o, "Cancelled": c, "Late": l});
    assert_eq!(
        rows(&b),
        vec![
            json!({"_sbe_template_id": 1003, "_sbe_schema_version": 4, "_sbe_block_length": 43,
                "sendTime": "1700000000000000123", "instrumentId": 4_294_967_294_i64,
                "tradeId": "18446744073709551614", "price": -9_223_372_036_854_775_807_i64,
                "quantity": null, "aggressor": "Sell", "flags": flags(true, false, true),
                "venue": "AB"}),
            json!({"_sbe_template_id": 1003, "_sbe_schema_version": 4, "_sbe_block_length": 43,
                "sendTime": null, "instrumentId": null, "tradeId": "0", "price": null,
                "quantity": "0", "aggressor": null, "flags": flags(false, false, false),
                "venue": "XPAR"}),
            json!({"_sbe_template_id": 1003, "_sbe_schema_version": 4, "_sbe_block_length": 43,
                "sendTime": "1", "instrumentId": 2, "tradeId": "3", "price": 4,
                "quantity": "5", "aggressor": "9", "flags": flags(false, true, false),
                "venue": ""}),
        ]
    );
    // Metadata of every row.
    assert_eq!(cell(column(&b, "offset"), 2), json!(2));
    assert_eq!(cell(column(&b, "key"), 1), Value::Null);
    assert!(b.column_by_name("_sbe_envelope_index").is_none());
}

#[test]
fn feed_uint64_as_long_reinterprets() {
    let mut w = W::le();
    feed_trade(&mut w, 4, None, 0, &trades()[0]);
    let mapping = SbeMapping {
        uint64: Uint64As::Long,
        ..mapping()
    };
    let (mut d, _) = decode_all("market_feed_v1.xml", mapping, &[w.b]);
    let b = batch(&mut d, 1003);
    assert_eq!(cell(column(&b, "tradeId"), 0), json!(-2));
    assert_eq!(cell(column(&b, "quantity"), 0), Value::Null);
    assert_eq!(
        cell(column(&b, "sendTime"), 0),
        json!(1_700_000_000_000_000_123_i64)
    );
}

fn levels() -> Vec<Level> {
    vec![
        Level {
            kind: b'N',
            side: 1,
            level: 0,
            price: -5,
            qty: 10,
            order_count: 3,
        },
        Level {
            kind: b'D',
            side: 2,
            level: 255,
            price: i64::MIN,
            qty: u64::MAX,
            order_count: u32::MAX,
        },
        Level {
            kind: b'X',
            side: 3,
            level: 254,
            price: 1,
            qty: 2,
            order_count: 0,
        },
    ]
}

fn level_json(l: &Level, with_count: Option<bool>) -> Value {
    let kind = match l.kind {
        b'N' => json!("New"),
        b'C' => json!("Change"),
        b'D' => json!("Delete"),
        other => json!(other.to_string()),
    };
    let side = match l.side {
        1 => json!("Buy"),
        2 => json!("Sell"),
        3 if with_count.is_some() => json!("Cross"),
        255 => Value::Null,
        other => json!(other.to_string()),
    };
    let mut v = json!({
        "kind": kind, "side": side,
        "level": if l.level == 255 { Value::Null } else { json!(l.level) },
        "price": if l.price == i64::MIN { Value::Null } else { json!(l.price) },
        "quantity": if l.qty == u64::MAX { Value::Null } else { json!(l.qty.to_string()) },
    });
    if let Some(present) = with_count {
        v["orderCount"] = if present && l.order_count != u32::MAX {
            json!(l.order_count)
        } else {
            Value::Null
        };
    }
    v
}

#[test]
fn feed_book_update_group_and_since_version() {
    let lv = levels();
    let mut values = Vec::new();
    // v4 (schema version) and v3 producers; the v3 one pads its root with non-zero bytes
    // where exchangeTime (sinceVersion 4) would be: they must not be read.
    let mut w = W::le();
    feed_book(&mut w, 4, None, None, 0, (9, 8, 7, 2, 6), &lv);
    values.push(w.b);
    let mut w = W::le();
    feed_book(&mut w, 3, Some(29), None, 0x11, (9, 8, 7, 255, 6), &lv[..1]);
    values.push(w.b);
    let mut w = W::le();
    feed_book(&mut w, 3, None, None, 0, (0, 1, 2, 3, 4), &[]);
    values.push(w.b);
    let (mut d, _) = decode_all("market_feed_v1.xml", mapping(), &values);
    assert_eq!(d.counters().unknown_enum, 2, "kind X, side 3");
    let b = batch(&mut d, 1002);
    let lj: Vec<Value> = lv.iter().map(|l| level_json(l, None)).collect();
    assert_eq!(
        rows(&b),
        vec![
            json!({"_sbe_template_id": 1002, "_sbe_schema_version": 4, "_sbe_block_length": 29,
                "sendTime": "9", "instrumentId": 8, "seqNo": "7", "phase": "Continuous",
                "exchangeTime": "6", "levels": lj}),
            json!({"_sbe_template_id": 1002, "_sbe_schema_version": 3, "_sbe_block_length": 29,
                "sendTime": "9", "instrumentId": 8, "seqNo": "7", "phase": null,
                "exchangeTime": null, "levels": [lj[0].clone()]}),
            json!({"_sbe_template_id": 1002, "_sbe_schema_version": 3, "_sbe_block_length": 21,
                "sendTime": null, "instrumentId": 1, "seqNo": "2", "phase": "Auction",
                "exchangeTime": null, "levels": []}),
        ]
    );
}

/// Producer older than the schema (v2 schema = version 7): fields, groups and data added
/// after the acting version are null, their bytes are not expected.
#[test]
fn older_producer_against_newer_schema() {
    let lv = levels();
    let mut values = Vec::new();
    let mut w = W::le();
    feed_status(&mut w, 4, (1, 2, 2, b"HALT"), 0, &[]);
    values.push(w.b);
    let mut w = W::le();
    feed_trade(&mut w, 5, None, 0, &trades()[2]);
    values.push(w.b);
    let mut w = W::le();
    feed_book(&mut w, 4, None, None, 0, (9, 8, 7, 1, 6), &lv[..2]);
    values.push(w.b);
    let mut w = W::le();
    feed_snapshot(&mut w, 5, &[(1, 2, 3)], &[]);
    values.push(w.b);
    let mut w = W::le();
    feed_statistics(&mut w, 3, 42);
    values.push(w.b);
    let (mut d, _) = decode_all("market_feed_v2.xml", mapping(), &values);
    assert_eq!(d.counters().newer_version, 0);
    let s = batch(&mut d, 1004);
    assert_eq!(
        rows(&s)[0],
        json!({"_sbe_template_id": 1004, "_sbe_schema_version": 4, "_sbe_block_length": 25,
            "sendTime": "1", "instrumentId": 2, "phase": "Continuous", "reason": "HALT",
            "halted": null, "legs": null})
    );
    let t = batch(&mut d, 1003);
    let r = &rows(&t)[0];
    assert_eq!(r["priceScale"], Value::Null);
    assert_eq!(r["features"], Value::Null);
    assert_eq!(r["venue"], json!(""));
    assert_eq!(r["_sbe_block_length"], json!(43));
    let bk = batch(&mut d, 1002);
    let lj: Vec<Value> = lv[..2].iter().map(|l| level_json(l, Some(false))).collect();
    assert_eq!(rows(&bk)[0]["levels"], json!(lj));
    let sn = batch(&mut d, 1006);
    assert_eq!(rows(&sn)[0]["tradesSummary"], Value::Null);
    assert_eq!(
        rows(&sn)[0]["entries"],
        json!([{"side": "Buy", "price": 2, "quantity": "3"}])
    );
    let st = batch(&mut d, 1005);
    assert_eq!(rows(&st)[0]["turnover"], Value::Null);
    assert_eq!(rows(&st)[0]["volume"], json!("42"));
}

/// Producer newer than the schema (v7 messages, v1 schema = version 4): longer root and
/// group blocks are skipped, groups appended in later versions are trailing bytes.
#[test]
fn newer_producer_against_older_schema() {
    let lv = levels();
    let tr = Trade {
        price_scale: -3,
        features: u64::MAX,
        ..trades()[0].clone()
    };
    let mut values = Vec::new();
    let mut w = W::le();
    feed_trade(&mut w, 7, None, 0, &tr);
    values.push(w.b);
    let mut w = W::le();
    feed_book(&mut w, 7, None, None, 0, (9, 8, 7, 2, 6), &lv);
    values.push(w.b);
    let mut w = W::le();
    feed_status(
        &mut w,
        7,
        (1, 2, 3, b"ABCDEFGHIJKL"),
        b'Y',
        &[(1, -1, 2), (3, 4, 1)],
    );
    values.push(w.b);
    let mut w = W::le();
    feed_snapshot(&mut w, 7, &[(2, -2, 3)], &[(5, 1 << 12), (6, 1)]);
    values.push(w.b);
    // Same version as the schema, padded blocks (root and entries): accepted.
    let mut w = W::le();
    feed_book(&mut w, 4, Some(40), Some(25), 0xEE, (9, 8, 7, 2, 6), &lv);
    values.push(w.b);

    // Reference: the same message contents written at version 4.
    let mut refs = Vec::new();
    let mut w = W::le();
    feed_trade(&mut w, 4, None, 0, &tr);
    refs.push(w.b);
    let mut w = W::le();
    feed_book(&mut w, 4, None, None, 0, (9, 8, 7, 2, 6), &lv);
    refs.push(w.b);
    let mut w = W::le();
    feed_status(&mut w, 4, (1, 2, 3, b"ABCDEFGHIJKL"), 0, &[]);
    refs.push(w.b);
    let mut w = W::le();
    feed_snapshot(&mut w, 4, &[(2, -2, 3)], &[]);
    refs.push(w.b);
    let mut w = W::le();
    feed_book(&mut w, 4, None, None, 0, (9, 8, 7, 2, 6), &lv);
    refs.push(w.b);

    let (mut d, _) = decode_all("market_feed_v1.xml", mapping(), &values);
    let (mut r, _) = decode_all("market_feed_v1.xml", mapping(), &refs);
    let c = d.counters();
    assert_eq!(c.newer_version, 4);
    assert_eq!(c.skipped_trailing, 2, "legs and tradesSummary");
    for t in [1003u16, 1002, 1004, 1006] {
        let mut got = rows(&batch(&mut d, t));
        let mut want = rows(&batch(&mut r, t));
        for (g, w) in got.iter_mut().zip(want.iter_mut()) {
            // Only the header differs.
            for k in ["_sbe_schema_version", "_sbe_block_length"] {
                g.as_object_mut().unwrap().remove(k);
                w.as_object_mut().unwrap().remove(k);
            }
        }
        assert_eq!(got, want, "template {t}");
    }
}

/// A `blockLength` that cuts a field present at the acting version is rejected; one that
/// stops at a field boundary before fields of later versions is not.
#[test]
fn short_block_versus_older_block() {
    let plan = plan_of("market_feed_v1.xml", mapping());
    let mut d = SbeColumnar::new(plan, 4);
    let mut w = W::le();
    feed_trade(&mut w, 4, Some(41), 0, &Trade::default());
    let e = d.push(&meta(0), &w.b).unwrap_err();
    assert_eq!(e.kind(), "short_block", "{e}");
    let mut w = W::le();
    feed_trade(&mut w, 2, Some(41), 0x33, &Trade::default());
    d.push(&meta(1), &w.b)
        .expect("v2 block of 41 bytes: venue absent");
    let b = batch(&mut d, 1003);
    assert_eq!(cell(column(&b, "venue"), 0), Value::Null);
    assert_eq!(cell(column(&b, "_sbe_block_length"), 0), json!(41));
}

// ------------------------------------------------------------- big-endian, custom header

#[test]
fn big_endian_custom_header_groups_and_data() {
    let mut values = Vec::new();
    let mut w = W::be();
    be_report(
        &mut w,
        2,
        500,
        -5,
        7,
        &[(-2, "é".as_bytes()), (0x0102_0304, b"")],
        b"ok",
    );
    values.push(w.b);
    let mut w = W::be();
    be_report(&mut w, 1, 0, i64::MAX, 0, &[], b"detail");
    values.push(w.b);
    let mut w = W::be();
    be_report(&mut w, 0, 0xFFFF, 1, 0, &[(1, b"x")], b"");
    values.push(w.b);
    let mut w = W::be();
    be_report(&mut w, 2, 1, 1, u32::MAX, &[], b"");
    values.push(w.b);
    let mut w = W::be();
    be_ping(&mut w, 2, 0x8000_0001);
    values.push(w.b);
    let (mut d, _) = decode_all("custom_header_bigendian.xml", mapping(), &values);
    assert_eq!(d.counters().unknown_enum, 1);
    let b = batch(&mut d, 2);
    assert_eq!(
        rows(&b),
        vec![
            json!({"_sbe_template_id": 2, "_sbe_schema_version": 2, "_sbe_block_length": 14,
                "status": "Failed", "count": -5, "extended": 7,
                "items": [{"value": -2, "label": "é"}, {"value": 0x0102_0304, "label": ""}],
                "detail": "ok"}),
            json!({"_sbe_template_id": 2, "_sbe_schema_version": 1, "_sbe_block_length": 10,
                "status": "Ok", "count": i64::MAX, "extended": null, "items": [],
                "detail": "detail"}),
            json!({"_sbe_template_id": 2, "_sbe_schema_version": 0, "_sbe_block_length": 10,
                "status": null, "count": 1, "extended": null,
                "items": [{"value": 1, "label": "x"}], "detail": null}),
            json!({"_sbe_template_id": 2, "_sbe_schema_version": 2, "_sbe_block_length": 14,
                "status": "1", "count": 1, "extended": null, "items": [], "detail": ""}),
        ]
    );
    let p = batch(&mut d, 1);
    assert_eq!(cell(column(&p, "nonce"), 0), json!(0x8000_0001_u32));
}

// ------------------------------------------------------- nested groups and varData (LE)

fn sample_basket() -> Basket {
    Basket {
        basket_id: u64::MAX,
        created: -1,
        orders: vec![
            Order {
                order_id: 1,
                qty: -1,
                fills: vec![(10, 1.5, b"XP".to_vec()), (20, -0.25, vec![])],
                tags: vec![7, 65535],
                client_ref: "réf".as_bytes().to_vec(),
                payload: vec![0, 255, 1],
            },
            Order {
                order_id: 2,
                qty: i32::MIN,
                ..Order::default()
            },
        ],
        notes: vec![(3, b"hello".to_vec()), (0, vec![])],
        owner: b"own".to_vec(),
        signature: vec![0xDE, 0xAD],
        comment: b"c".to_vec(),
    }
}

fn basket_json(version: u16) -> Value {
    json!({"_sbe_template_id": 1, "_sbe_schema_version": version, "_sbe_block_length": 16,
        "basketId": "18446744073709551615", "createdNs": -1,
        "orders": [
            {"orderId": "1", "qty": -1,
             "fills": [{"fillQty": 10, "fillPx": 1.5, "fillVenue": "XP"},
                       {"fillQty": 20, "fillPx": -0.25, "fillVenue": ""}],
             "tags": [{"tag": 7}, {"tag": 65535}], "clientRef": "réf", "payload": "00ff01"},
            {"orderId": "2", "qty": i32::MIN, "fills": [], "tags": [], "clientRef": "",
             "payload": ""}],
        "notes": [{"severity": 3, "text": "hello"}, {"severity": 0, "text": ""}],
        "owner": "own", "signature": "dead",
        "comment": if version >= 1 { json!("c") } else { Value::Null }})
}

#[test]
fn nested_groups_vardata_and_padded_entries() {
    let bk = sample_basket();
    let mut values = Vec::new();
    for (v, pad) in [(1, 0), (1, 0xAB), (0, 0)] {
        let mut w = W::le();
        basket(&mut w, v, pad, &bk);
        values.push(w.b);
    }
    let (mut d, _) = decode_all("nested_groups_vardata.xml", mapping(), &values);
    let b = batch(&mut d, 1);
    assert_eq!(
        rows(&b),
        vec![basket_json(1), basket_json(1), basket_json(0)]
    );
}

#[test]
fn nested_vardata_rejects_bad_text() {
    let plan = plan_of("nested_groups_vardata.xml", mapping());
    let mut d = SbeColumnar::new(plan, 4);
    // UTF-8 field with an invalid sequence.
    let mut bk = sample_basket();
    bk.orders[0].client_ref = vec![0xC3, 0x28];
    let mut w = W::le();
    basket(&mut w, 1, 0, &bk);
    assert_eq!(d.push(&meta(0), &w.b).unwrap_err().kind(), "bad_utf8");
    // US-ASCII data with a byte ≥ 0x80.
    let mut bk = sample_basket();
    bk.notes[0].1 = "é".as_bytes().to_vec();
    let mut w = W::le();
    basket(&mut w, 1, 0, &bk);
    assert_eq!(d.push(&meta(1), &w.b).unwrap_err().kind(), "bad_utf8");
    // Binary data accepts anything.
    let mut bk = sample_basket();
    bk.signature = (0..=255).collect();
    let mut w = W::le();
    basket(&mut w, 1, 0, &bk);
    d.push(&meta(2), &w.b).expect("binary");
    assert_eq!(state(&d).rows, vec![(1, 1)]);
}

#[test]
fn ascii_char_array_rejects_high_bytes() {
    let mut d = SbeColumnar::new(plan_of("market_feed_v1.xml", mapping()), 4);
    let mut w = W::le();
    feed_status(&mut w, 4, (1, 2, 3, &[b'A', 0xE9]), 0, &[]);
    assert_eq!(d.push(&meta(0), &w.b).unwrap_err().kind(), "bad_utf8");
}

// ------------------------------------------------------------------- envelopes and keys

#[test]
fn envelope_index_and_metadata_key() {
    let mut value = Vec::new();
    for (i, t) in trades().iter().enumerate() {
        let mut w = W::le();
        feed_trade(&mut w, 4, None, 0, t);
        frame_u16le(&mut value, &w.b);
        if i == 0 {
            let mut w = W::le();
            feed_heartbeat(&mut w, 4, 77);
            frame_u16le(&mut value, &w.b);
        }
    }
    let plan = plan_of(
        "market_feed_v1.xml",
        SbeMapping {
            envelope: Envelope::U16_DEFAULT,
            ..mapping()
        },
    );
    let mut d = SbeColumnar::new(plan, 4);
    let keys: [Option<&[u8]>; 3] = [None, Some(b""), Some(&[0, 0xFF, 0x80])];
    for (o, key) in keys.iter().enumerate() {
        let m = [
            sbe_arrow::MetaValue::Int64(o as i64),
            key.map_or(sbe_arrow::MetaValue::Null, sbe_arrow::MetaValue::Binary),
        ];
        assert_eq!(d.push(&m, &value).expect("push"), 4);
    }
    let t = batch(&mut d, 1003);
    let h = batch(&mut d, 1001);
    let idx: Vec<Value> = (0..t.num_rows())
        .map(|i| cell(column(&t, "_sbe_envelope_index"), i))
        .collect();
    assert_eq!(idx, [0, 2, 3, 0, 2, 3, 0, 2, 3].map(|x| json!(x)).to_vec());
    assert_eq!(
        cell(column(&h, "_sbe_envelope_index"), 2),
        json!(1),
        "heartbeat is message 1"
    );
    let key: Vec<Value> = (0..3).map(|i| cell(column(&h, "key"), i)).collect();
    assert_eq!(key, vec![Value::Null, json!(""), json!("00ff80")]);
    let offsets: Vec<Value> = (0..9).map(|i| cell(column(&t, "offset"), i)).collect();
    assert_eq!(
        offsets,
        [0, 0, 0, 1, 1, 1, 2, 2, 2].map(|x| json!(x)).to_vec()
    );
}

#[test]
fn envelope_variants_big_endian_and_body_length() {
    let mut a = W::le();
    feed_heartbeat(&mut a, 4, 1);
    let mut b = W::le();
    feed_trade(&mut b, 4, None, 0, &Trade::default());
    for (order, covers) in [
        (ByteOrder::BigEndian, LengthCovers::Message),
        (ByteOrder::LittleEndian, LengthCovers::Body),
        (ByteOrder::BigEndian, LengthCovers::Body),
    ] {
        let mut value = Vec::new();
        for m in [&a.b, &b.b] {
            let len = match covers {
                LengthCovers::Message => m.len(),
                LengthCovers::Body => m.len() - 8,
            } as u16;
            value.extend_from_slice(&match order {
                ByteOrder::BigEndian => len.to_be_bytes(),
                ByteOrder::LittleEndian => len.to_le_bytes(),
            });
            value.extend_from_slice(m);
        }
        let plan = plan_of(
            "market_feed_v1.xml",
            SbeMapping {
                envelope: Envelope::U16LengthPrefixed {
                    byte_order: order,
                    covers,
                },
                ..mapping()
            },
        );
        let mut d = SbeColumnar::new(plan, 4);
        assert_eq!(
            d.push(&meta(0), &value).expect("push"),
            2,
            "{order:?} {covers:?}"
        );
        // Third message, corrupted: reject position must point inside the value.
        let mut bad = value.clone();
        bad.extend_from_slice(&[0x40, 0x00]);
        bad.extend_from_slice(&a.b);
        let e = d.push(&meta(1), &bad).unwrap_err().rej();
        assert_eq!(e.envelope_index, 2, "{order:?} {covers:?}: {e}");
        assert!(e.position <= bad.len() && e.message_offset <= e.position);
    }
}

// -------------------------------------------- crate encoder against the hand-made writer

fn trade_value(t: &Trade) -> SbeValue {
    SbeValue::Composite(SbeValue::map([
        ("sendTime", SbeValue::UInt(t.send)),
        ("instrumentId", SbeValue::UInt(u64::from(t.instr))),
        ("tradeId", SbeValue::UInt(t.trade_id)),
        ("price", SbeValue::Int(t.price)),
        ("quantity", SbeValue::UInt(t.qty)),
        ("aggressor", SbeValue::EnumRaw(u64::from(t.aggressor))),
        ("flags", SbeValue::SetRaw(u64::from(t.flags))),
        ("venue", SbeValue::Bytes(t.venue.to_vec())),
        ("priceScale", SbeValue::Int(i64::from(t.price_scale))),
        ("features", SbeValue::SetRaw(t.features)),
    ]))
}

#[test]
fn crate_encoder_matches_hand_writer() {
    // Trade at every version of the v2 schema.
    let ir = ir_of("market_feed_v2.xml");
    let enc = SbeEncoder::new(ir.clone());
    for t in trades() {
        for v in 0..=7u16 {
            let mut mine = W::le();
            feed_trade(&mut mine, v, None, 0, &t);
            let mut theirs = Vec::new();
            let opts = EncodeOptions {
                acting_version: Some(v),
                ..EncodeOptions::default()
            };
            let mut val = trade_value(&t);
            if let SbeValue::Composite(m) = &mut val {
                if v < 3 {
                    m.remove("venue");
                }
                if v < 6 {
                    m.remove("priceScale");
                }
                if v < 7 {
                    m.remove("features");
                }
            }
            enc.encode_with(1003, &val, &opts, &mut theirs)
                .expect("encode");
            assert_eq!(theirs, mine.b, "Trade v{v}");
        }
    }
    // BookUpdate with groups at v4 and v7.
    for v in [4u16, 7] {
        let lv = levels();
        let mut mine = W::le();
        feed_book(&mut mine, v, None, None, 0, (9, 8, 7, 2, 6), &lv);
        let entries: Vec<_> = lv
            .iter()
            .map(|l| {
                let mut m = SbeValue::map([
                    ("kind", SbeValue::EnumRaw(u64::from(l.kind))),
                    ("side", SbeValue::EnumRaw(u64::from(l.side))),
                    ("level", SbeValue::UInt(u64::from(l.level))),
                    ("price", SbeValue::Int(l.price)),
                    ("quantity", SbeValue::UInt(l.qty)),
                ]);
                if v >= 5 {
                    m.insert(
                        "orderCount".into(),
                        SbeValue::UInt(u64::from(l.order_count)),
                    );
                }
                m
            })
            .collect();
        let val = SbeValue::Composite(SbeValue::map([
            ("sendTime", SbeValue::UInt(9)),
            ("instrumentId", SbeValue::UInt(8)),
            ("seqNo", SbeValue::UInt(7)),
            ("phase", SbeValue::EnumRaw(2)),
            ("exchangeTime", SbeValue::UInt(6)),
            ("levels", SbeValue::Group(entries)),
        ]));
        let mut theirs = Vec::new();
        let opts = EncodeOptions {
            acting_version: Some(v),
            ..EncodeOptions::default()
        };
        enc.encode_with(1002, &val, &opts, &mut theirs)
            .expect("encode");
        assert_eq!(theirs, mine.b, "BookUpdate v{v}");
    }
    // Big-endian custom header.
    let ir = ir_of("custom_header_bigendian.xml");
    let enc = SbeEncoder::new(ir);
    let mut mine = W::be();
    be_report(&mut mine, 2, 500, -5, 7, &[(-2, "é".as_bytes())], b"ok");
    let val = SbeValue::Composite(SbeValue::map([
        ("status", SbeValue::Str("Failed".into())),
        ("count", SbeValue::Int(-5)),
        ("extended", SbeValue::UInt(7)),
        (
            "items",
            SbeValue::Group(vec![SbeValue::map([
                ("value", SbeValue::Int(-2)),
                ("label", SbeValue::Str("é".into())),
            ])]),
        ),
        ("detail", SbeValue::Str("ok".into())),
    ]));
    let mut theirs = Vec::new();
    enc.encode(2, &val, &mut theirs).expect("encode");
    // Header bytes the crate encoder does not know (flags, sequence) are zero there.
    let mut mine = mine.b;
    mine[5] = 0;
    mine[8..12].fill(0);
    assert_eq!(theirs, mine, "Report v2 big-endian");
    // Nested groups and data.
    let ir = ir_of("nested_groups_vardata.xml");
    let enc = SbeEncoder::new(ir);
    let bk = sample_basket();
    let mut mine = W::le();
    basket(&mut mine, 1, 0, &bk);
    let order = |o: &Order| {
        SbeValue::map([
            ("orderId", SbeValue::UInt(o.order_id)),
            ("qty", SbeValue::Int(i64::from(o.qty))),
            (
                "fills",
                SbeValue::Group(
                    o.fills
                        .iter()
                        .map(|(q, px, v)| {
                            SbeValue::map([
                                ("fillQty", SbeValue::Int(i64::from(*q))),
                                ("fillPx", SbeValue::Float(*px)),
                                ("fillVenue", SbeValue::Bytes(v.clone())),
                            ])
                        })
                        .collect(),
                ),
            ),
            (
                "tags",
                SbeValue::Group(
                    o.tags
                        .iter()
                        .map(|t| SbeValue::map([("tag", SbeValue::UInt(u64::from(*t)))]))
                        .collect(),
                ),
            ),
            ("clientRef", SbeValue::Bytes(o.client_ref.clone())),
            ("payload", SbeValue::Bytes(o.payload.clone())),
        ])
    };
    let val = SbeValue::Composite(SbeValue::map([
        ("basketId", SbeValue::UInt(bk.basket_id)),
        ("createdNs", SbeValue::Int(bk.created)),
        (
            "orders",
            SbeValue::Group(bk.orders.iter().map(order).collect()),
        ),
        (
            "notes",
            SbeValue::Group(
                bk.notes
                    .iter()
                    .map(|(s, t)| {
                        SbeValue::map([
                            ("severity", SbeValue::UInt(u64::from(*s))),
                            ("text", SbeValue::Bytes(t.clone())),
                        ])
                    })
                    .collect(),
            ),
        ),
        ("owner", SbeValue::Bytes(bk.owner.clone())),
        ("signature", SbeValue::Bytes(bk.signature.clone())),
        ("comment", SbeValue::Bytes(bk.comment.clone())),
    ]));
    let mut theirs = Vec::new();
    enc.encode(1, &val, &mut theirs).expect("encode");
    assert_eq!(theirs, mine.b, "Basket");
}
