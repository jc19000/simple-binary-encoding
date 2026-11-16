//! Rejection reasons and atomicity of an input buffer.
//! - every stable `error_kind` is produced by a minimal case (no panic);
//! - an envelope whose 3rd message is corrupted yields no row in any table and exactly one
//!   reject, whatever the corruption; the decoder state equals that of a decoder that never
//!   saw the value.

mod support;
mod writer;

use std::collections::BTreeSet;
use std::sync::Arc;

use arrow_schema::TimeUnit;
use sbe_arrow::{
    DecodeLimits, Envelope, MetaValue, PushError, SbeColumnar, SbeCounters, SbeIr, SbeMapping,
    SbePlan, SbeReject,
};
use writer::*;

const STD_HEADER: &str = r#"<composite name="messageHeader">
  <type name="blockLength" primitiveType="uint16"/><type name="templateId" primitiveType="uint16"/>
  <type name="schemaId" primitiveType="uint16"/><type name="version" primitiveType="uint16"/>
</composite>"#;

fn mini(id: u16, version: u16, types: &str, messages: &str) -> Arc<SbeIr> {
    let xml = format!(
        r#"<sbe:messageSchema xmlns:sbe="http://fixprotocol.io/2016/sbe" id="{id}" version="{version}">
<types>{types}</types>{messages}</sbe:messageSchema>"#
    );
    Arc::new(SbeIr::from_xml(&xml).unwrap_or_else(|e| panic!("{e}")))
}

fn feed(envelope: Envelope) -> SbeColumnar {
    SbeColumnar::new(
        plan_of(
            "market_feed_v1.xml",
            SbeMapping {
                envelope,
                ..mapping()
            },
        ),
        4,
    )
}

fn heartbeat(v: u16) -> Vec<u8> {
    let mut w = W::le();
    feed_heartbeat(&mut w, v, 5);
    w.b
}

/// Pushes `value`, asserts a reject of `kind` that left the decoder untouched.
fn reject(d: &mut SbeColumnar, value: &[u8], kind: &str) -> SbeReject {
    let before = state(d);
    let e = d
        .push(&meta(0), value)
        .expect_err(&format!("{kind}: accepted"))
        .rej();
    assert_eq!(e.kind(), kind, "{e} / {:?}", e.error);
    let after = state(d);
    assert_eq!(after.rows, before.rows, "{kind}");
    assert_eq!(after.bytes, before.bytes, "{kind}");
    assert_eq!(after.counters.rejected, before.counters.rejected + 1);
    assert_eq!(after.counters.messages, before.counters.messages);
    assert!(
        e.position <= value.len().max(1),
        "{kind}: position {}",
        e.position
    );
    e
}

#[test]
fn every_stable_kind_has_a_minimal_case() {
    let mut seen = BTreeSet::new();
    let mut note = |e: SbeReject| {
        seen.insert(e.kind());
    };

    // bad_envelope: empty value, then a prefix announcing more than the value.
    let mut d = feed(Envelope::U16_DEFAULT);
    note(reject(&mut d, &[], "bad_envelope"));
    note(reject(&mut d, &[9], "bad_envelope"));
    let mut v = Vec::new();
    frame_u16le(&mut v, &heartbeat(4));
    v[0] += 1;
    note(reject(&mut d, &v, "bad_envelope"));
    note(reject(&mut d, &[3, 0, 1, 2, 3], "bad_envelope"));

    let mut d = feed(Envelope::Single);
    // truncated: shorter than the header, then shorter than the block.
    note(reject(&mut d, &[0; 5], "truncated"));
    let hb = heartbeat(4);
    note(reject(&mut d, &hb[..hb.len() - 1], "truncated"));
    // bad_length: 200 entries of 19 bytes announced, none written.
    let mut w = W::le();
    feed_book(&mut w, 4, None, None, 0, (1, 2, 3, 0, 4), &[]);
    let n = w.marks.iter().find(|m| m.kind == K::DimCount).unwrap().at;
    w.b[n] = 200;
    note(reject(&mut d, &w.b, "bad_length"));
    // schema_mismatch / unknown_template.
    let mut m = hb.clone();
    m[4] = 22;
    note(reject(&mut d, &m, "schema_mismatch"));
    let mut m = hb.clone();
    m[2..4].copy_from_slice(&9999u16.to_le_bytes());
    note(reject(&mut d, &m, "unknown_template"));
    // version_below_template: Statistics (sinceVersion 3) at version 2.
    let mut w = W::le();
    feed_statistics(&mut w, 2, 1);
    note(reject(&mut d, &w.b, "version_below_template"));
    // short_block: Trade v4 cut inside venue.
    let mut w = W::le();
    feed_trade(&mut w, 4, Some(41), 0, &Trade::default());
    note(reject(&mut d, &w.b, "short_block"));
    // bad_utf8: ASCII char array with a high byte.
    let mut w = W::le();
    feed_status(&mut w, 4, (1, 2, 3, &[0x80]), 0, &[]);
    note(reject(&mut d, &w.b, "bad_utf8"));
    // trailing_bytes: one byte after a complete message of the schema version.
    let mut m = hb.clone();
    m.push(0);
    note(reject(&mut d, &m, "trailing_bytes"));

    // too_many_entries / row_budget: tight limits.
    let plan = plan_of("market_feed_v1.xml", mapping());
    let mut w = W::le();
    let lv: Vec<Level> = (0..5)
        .map(|i| Level {
            kind: b'N',
            side: 1,
            level: i,
            price: 0,
            qty: 0,
            order_count: 0,
        })
        .collect();
    feed_book(&mut w, 4, None, None, 0, (1, 2, 3, 0, 4), &lv);
    let mut d = SbeColumnar::with_limits(
        plan.clone(),
        4,
        DecodeLimits {
            max_entries_per_value: 4,
            ..DecodeLimits::default()
        },
    );
    note(reject(&mut d, &w.b, "too_many_entries"));
    let mut d = SbeColumnar::with_limits(
        plan,
        4,
        DecodeLimits {
            max_row_bytes_per_value: 64,
            ..DecodeLimits::default()
        },
    );
    note(reject(&mut d, &w.b, "row_budget"));

    // plan_error: a template refused by the plan compiler (reserved column name).
    let ir = mini(
        5,
        0,
        STD_HEADER,
        r#"<sbe:message name="Good" id="1"><field name="a" id="1" type="uint8"/></sbe:message>
           <sbe:message name="Bad" id="2"><field name="offset" id="1" type="uint8"/></sbe:message>"#,
    );
    let plan = Arc::new(SbePlan::compile(&ir, &mapping()).expect("lenient plan"));
    assert!(plan.failed.contains_key(&2));
    let mut d = SbeColumnar::new(plan, 4);
    let mut w = W::le();
    w.std_header(1, 2, 5, 0);
    w.u8(1);
    note(reject(&mut d, &w.b, "plan_error"));
    let mut w = W::le();
    w.std_header(1, 1, 5, 0);
    w.u8(1);
    d.push(&meta(1), &w.b)
        .expect("other template still decoded");

    // bad_version: header version on 32 bits.
    let ir = mini(
        6,
        0,
        r#"<composite name="messageHeader">
  <type name="blockLength" primitiveType="uint16"/><type name="templateId" primitiveType="uint16"/>
  <type name="schemaId" primitiveType="uint16"/><type name="version" primitiveType="uint32"/>
</composite>"#,
        r#"<sbe:message name="M" id="1"><field name="a" id="1" type="uint8"/></sbe:message>"#,
    );
    let mut d = SbeColumnar::new(
        Arc::new(SbePlan::compile_strict(&ir, &mapping()).expect("plan")),
        4,
    );
    let mut w = W::le();
    w.u16(1);
    w.u16(1);
    w.u16(6);
    w.u32(70_000);
    w.u8(1);
    note(reject(&mut d, &w.b, "bad_version"));

    // timestamp_overflow: seconds hint, i64::MAX seconds.
    let ir = mini(
        7,
        0,
        STD_HEADER,
        r#"<sbe:message name="M" id="1"><field name="ts" id="1" type="int64" semanticType="UTCTimestamp"/></sbe:message>"#,
    );
    let mut mapping = mapping();
    mapping
        .timestamp_hints
        .insert("UTCTimestamp".into(), TimeUnit::Second);
    let mut d = SbeColumnar::new(
        Arc::new(SbePlan::compile_strict(&ir, &mapping).expect("plan")),
        4,
    );
    let mut w = W::le();
    w.std_header(8, 1, 7, 0);
    w.i64(i64::MAX);
    note(reject(&mut d, &w.b, "timestamp_overflow"));
    let mut w = W::le();
    w.std_header(8, 1, 7, 0);
    w.i64(-1);
    d.push(&meta(1), &w.b).expect("1969-12-31T23:59:59Z");

    // too_large: a value that cannot fit even in an empty batch (lowered column cap).
    let mut d = SbeColumnar::new(blob_plan(Envelope::Single), 4);
    d.set_max_column_bytes(1000);
    note(reject(&mut d, &blob_msg(1, 1001), "too_large"));

    let missing: Vec<_> = STABLE_KINDS.iter().filter(|k| !seen.contains(*k)).collect();
    assert!(missing.is_empty(), "kinds without a case: {missing:?}");
}

// --------------------------------------------------------------------------- atomicity

fn good_value() -> Vec<u8> {
    let mut v = Vec::new();
    let mut w = W::le();
    feed_trade(&mut w, 4, None, 0, &Trade::default());
    frame_u16le(&mut v, &w.b);
    let mut w = W::le();
    feed_book(
        &mut w,
        4,
        None,
        None,
        0,
        (1, 2, 3, 0, 4),
        &[Level {
            kind: b'C',
            side: 2,
            level: 1,
            price: 3,
            qty: 4,
            order_count: 0,
        }],
    );
    frame_u16le(&mut v, &w.b);
    v
}

/// Third message corruptions: (name, expected kind, value builder).
fn corruptions() -> Vec<(&'static str, &'static str, Vec<u8>, usize)> {
    let mut out = Vec::new();
    let base = good_value();
    let third_at = base.len();
    let mut w = W::le();
    feed_book(
        &mut w,
        4,
        None,
        None,
        0,
        (1, 2, 3, 0, 4),
        &[Level {
            kind: b'N',
            side: 1,
            level: 1,
            price: 1,
            qty: 1,
            order_count: 0,
        }],
    );
    let third = w.b;
    let mut add = |name, kind, f: &dyn Fn(&mut Vec<u8>)| {
        let mut m = third.clone();
        f(&mut m);
        let mut v = base.clone();
        frame_u16le(&mut v, &m);
        out.push((name, kind, v, third_at));
    };
    add("unknown template", "unknown_template", &|m| m[2] = 0x77);
    add("schema id", "schema_mismatch", &|m| m[4] = 0);
    add("group count", "bad_length", &|m| m[8 + 29 + 1] = 9);
    add("truncated entry", "bad_length", &|m| {
        m.pop();
    });
    add("trailing byte", "trailing_bytes", &|m| m.push(1));
    add("short root", "short_block", &|m| m[0] = 22);
    // Envelope-level corruptions of the third frame.
    let mut v = base.clone();
    frame_u16le(&mut v, &third);
    v.truncate(v.len() - 3);
    out.push(("frame cut", "bad_envelope", v, third_at));
    let mut v = base.clone();
    v.push(0x10);
    out.push(("lone prefix byte", "bad_envelope", v, third_at));
    let mut v = base.clone();
    v.extend_from_slice(&[4, 0, 1, 2, 3, 4]);
    out.push(("frame below header", "bad_envelope", v, third_at));
    out
}

#[test]
fn third_message_corrupted_rejects_the_whole_value() {
    let warm = good_value();
    for (name, kind, value, third_at) in corruptions() {
        let mut d = feed(Envelope::U16_DEFAULT);
        let mut reference = feed(Envelope::U16_DEFAULT);
        for o in 0..2 {
            assert_eq!(d.push(&meta(o), &warm).expect("warm"), 2);
            reference.push(&meta(o), &warm).expect("warm");
        }
        let before = state(&d);
        let e = d.push(&meta(2), &value).expect_err(name).rej();
        assert_eq!(e.kind(), kind, "{name}: {e}");
        assert_eq!(e.envelope_index, 2, "{name}: {e}");
        if kind == "bad_envelope" {
            assert_eq!(e.message_offset, third_at, "{name}: {e}");
        } else {
            assert_eq!(e.message_offset, third_at + 2, "{name}: {e}");
            assert_eq!(e.raw, value[third_at + 2..], "{name}");
        }
        assert!(e.position >= e.message_offset && e.position <= value.len());
        let after = state(&d);
        assert_eq!(after.rows, before.rows, "{name}: rows left in a table");
        assert_eq!(after.bytes, before.bytes, "{name}");
        assert_eq!(
            after.counters,
            sbe_arrow::SbeCounters {
                rejected: before.counters.rejected + 1,
                ..before.counters
            },
            "{name}"
        );
        // Still usable, and identical to a decoder that never saw the value.
        d.push(&meta(3), &warm).expect("after reject");
        reference.push(&meta(3), &warm).expect("reference");
        assert_eq!(
            d.finish_all().expect("arrow"),
            reference.finish_all().expect("arrow"),
            "{name}"
        );
    }
}

/// Atomicity across tables when the decoder starts empty: no table gets a row.
#[test]
fn third_message_corrupted_on_fresh_decoder_leaves_no_table() {
    for (name, _, value, _) in corruptions() {
        let mut d = feed(Envelope::U16_DEFAULT);
        assert!(d.push(&meta(0), &value).is_err(), "{name}");
        assert_eq!(d.pending().count(), 0, "{name}");
        assert_eq!(
            d.buffered_bytes(),
            feed(Envelope::U16_DEFAULT).buffered_bytes()
        );
        assert!(d.finish_all().expect("arrow").is_empty(), "{name}");
    }
}

/// Two templates, each with a u32-length binary `data` (schema id 8).
fn blob_plan(envelope: Envelope) -> Arc<SbePlan> {
    let ir = mini(
        8,
        0,
        &format!(
            r#"{STD_HEADER}<composite name="blob32"><type name="length" primitiveType="uint32" maxValue="2147483647"/><type name="varData" primitiveType="uint8" length="0"/></composite>"#
        ),
        r#"<sbe:message name="A" id="1"><field name="a" id="1" type="uint8"/><data name="d" id="2" type="blob32"/></sbe:message>
           <sbe:message name="B" id="2"><field name="b" id="1" type="uint8"/><data name="d" id="2" type="blob32"/></sbe:message>"#,
    );
    Arc::new(
        SbePlan::compile_strict(
            &ir,
            &SbeMapping {
                envelope,
                ..mapping()
            },
        )
        .expect("plan"),
    )
}

fn blob_msg(template: u16, n: usize) -> Vec<u8> {
    let mut w = W::le();
    w.std_header(1, template, 8, 0);
    w.u8(9);
    w.mark(K::VarLength, n as u64, 4);
    w.b.resize(w.b.len() + n, 0x5A);
    w.b
}

fn envelope_of(msgs: &[Vec<u8>]) -> Vec<u8> {
    let mut v = Vec::new();
    for m in msgs {
        frame_u16le(&mut v, m);
    }
    v
}

/// `Full` is not a reject (no `rejected`, no row, no byte, counters
/// unchanged), `finish` then a retry of the same value succeeds; the earlier rows leave in
/// the previous batch, in order.
#[test]
fn full_is_not_a_reject_and_retry_succeeds() {
    let mut d = SbeColumnar::new(blob_plan(Envelope::Single), 4);
    d.set_max_column_bytes(10_000);
    let v = blob_msg(1, 3_000);
    let mut accepted = 0i64;
    let template = loop {
        let before = state(&d);
        match d.push(&meta(accepted), &v) {
            Ok(1) => accepted += 1,
            Ok(n) => panic!("{n} rows"),
            Err(PushError::Full { template }) => {
                assert_eq!(state(&d), before, "Full changed the decoder");
                assert_eq!(d.counters().rejected, 0);
                break template;
            }
            Err(e) => panic!("{e}"),
        }
        assert!(accepted < 10, "no Full");
    };
    assert_eq!((template, accepted), (1, 3));
    let all = d.finish_all().expect("arrow");
    assert_eq!(all.len(), 1);
    assert_eq!((all[0].0, all[0].1.num_rows()), (template, 3));
    assert_eq!(d.push(&meta(accepted), &v).expect("retry"), 1);
    let b = d.finish(1).expect("arrow").expect("rows");
    let off = b
        .column_by_name("offset")
        .unwrap()
        .as_any()
        .downcast_ref::<arrow_array::Int64Array>()
        .unwrap()
        .value(0);
    assert_eq!(off, 3, "the retried value opens the next batch");
    assert_eq!(d.counters().rejected, 0);
    assert_eq!(d.counters().messages, 4);
}

/// Full in a multi-message value: the messages already decoded from it are removed from
/// every table, nothing counted.
#[test]
fn full_in_the_middle_of_an_envelope_is_atomic() {
    let mut d = SbeColumnar::new(blob_plan(Envelope::U16_DEFAULT), 4);
    let mut reference = SbeColumnar::new(blob_plan(Envelope::U16_DEFAULT), 4);
    d.set_max_column_bytes(10_000);
    reference.set_max_column_bytes(10_000);
    let warm = envelope_of(&[blob_msg(1, 9_000)]);
    d.push(&meta(0), &warm).expect("warm");
    reference.push(&meta(0), &warm).expect("warm");
    // B row first (fits), then A (does not fit with the pending 9 000 bytes).
    let v = envelope_of(&[blob_msg(2, 100), blob_msg(1, 2_000), blob_msg(2, 100)]);
    let before = state(&d);
    match d.push(&meta(1), &v) {
        Err(PushError::Full { template: 1 }) => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(state(&d), before);
    assert_eq!(d.finish_all().unwrap(), reference.finish_all().unwrap());
    assert_eq!(d.push(&meta(1), &v).expect("retry"), 3);
}

/// Adversarial: a value touching two nearly full tables. After `Full` and `finish_all`
/// (the caller contract), the retry must not return `Full` again.
#[test]
fn retry_after_full_never_returns_full_again_with_two_full_tables() {
    let mut d = SbeColumnar::new(blob_plan(Envelope::U16_DEFAULT), 4);
    d.set_max_column_bytes(10_000);
    d.push(
        &meta(0),
        &envelope_of(&[blob_msg(1, 9_000), blob_msg(2, 9_000)]),
    )
    .expect("fill both");
    let v = envelope_of(&[blob_msg(1, 2_000), blob_msg(2, 2_000)]);
    let mut fulls = Vec::new();
    let mut outcome = None;
    for _ in 0..3 {
        match d.push(&meta(1), &v) {
            Err(PushError::Full { template }) => {
                fulls.push(template);
                let emitted = d.finish_all().expect("arrow");
                assert_eq!(emitted.len(), 2, "both tables had rows");
            }
            other => {
                outcome = Some(other.map_err(|e| e.to_string()));
                break;
            }
        }
    }
    assert_eq!(outcome, Some(Ok(2)), "fulls: {fulls:?}");
    assert!(
        fulls.len() == 1,
        "{} `Full` for the same value ({fulls:?})",
        fulls.len()
    );
}

/// The caller loop `Full → finish_all → retry` always ends in at most two attempts, on
/// random values, envelopes and column caps; every outcome is accepted or a final
/// `too_large`; `Full` only names a table that had rows; every accepted value leaves in
/// exactly one batch per table it touched, in offset order.
#[test]
fn full_finish_retry_loop_always_terminates() {
    let mut rng = support::Rng(0xF011);
    for case in 0..300 {
        let multi = rng.chance(50);
        let env = if multi {
            Envelope::U16_DEFAULT
        } else {
            Envelope::Single
        };
        let mut d = SbeColumnar::new(blob_plan(env), 4);
        let cap = 1 + rng.below(5_000) as usize;
        d.set_max_column_bytes(cap);
        let mut rows = 0u64;
        let mut rejected = 0u64;
        let mut emitted_rows = 0usize;
        let mut last_offset = [-1i64; 3];
        let mut drain = |batches: Vec<(u16, arrow_array::RecordBatch)>| {
            for (t, b) in batches {
                let offs = b
                    .column_by_name("offset")
                    .unwrap()
                    .as_any()
                    .downcast_ref::<arrow_array::Int64Array>()
                    .unwrap()
                    .clone();
                for &o in offs.values() {
                    assert!(
                        o >= last_offset[t as usize],
                        "case {case}: order of table {t}"
                    );
                    last_offset[t as usize] = o;
                }
                emitted_rows += b.num_rows();
            }
        };
        for o in 0..40 {
            let n = if multi { 1 + rng.below(4) } else { 1 };
            let msgs: Vec<Vec<u8>> = (0..n)
                .map(|_| {
                    blob_msg(
                        1 + rng.below(2) as u16,
                        rng.below(cap as u64 * 3 / 2) as usize,
                    )
                })
                .collect();
            let v = if multi {
                envelope_of(&msgs)
            } else {
                msgs[0].clone()
            };
            let mut tries = 0;
            loop {
                tries += 1;
                assert!(tries <= 2, "case {case} value {o}: Full twice (cap {cap})");
                match d.push(&meta(o), &v) {
                    Ok(k) => {
                        rows += u64::from(k);
                        break;
                    }
                    Err(PushError::Full { template }) => {
                        assert!(d.rows(template) > 0, "case {case}: Full on an empty table");
                        drain(d.finish_all().expect("arrow"));
                    }
                    Err(PushError::Reject(r)) => {
                        assert_eq!(r.kind(), "too_large", "case {case}: {r}");
                        rejected += 1;
                        break;
                    }
                    Err(e) => panic!("{e}"),
                }
            }
        }
        drain(d.finish_all().expect("arrow"));
        let c = d.counters();
        assert_eq!((c.messages, c.rejected), (rows, rejected), "case {case}");
        assert_eq!(emitted_rows as u64, rows, "case {case}");
    }
}

/// `capacity` is a batch-size hint from configuration: capped, never an abort.
#[test]
fn oversized_capacity_hint_does_not_panic() {
    let p = plan_of("market_feed_v1.xml", mapping());
    let r = std::panic::catch_unwind(|| SbeColumnar::new(p, usize::MAX / 2).buffered_bytes());
    assert!(r.is_ok(), "SbeColumnar::new panicked");
}

/// The real 2 GiB Arrow limit, without the injectable cap. Heavy (≈ 2.5 GiB of RAM):
/// `cargo test --release -p sbe-arrow --test t43b_rejects -- --ignored real_column_limit`.
#[test]
#[ignore = "heavy: ~2.5 GiB of RAM"]
fn real_column_limit_gives_full_then_retry() {
    let chunk = 300usize << 20;
    let v = blob_msg(1, chunk);
    let mut d = SbeColumnar::with_limits(
        blob_plan(Envelope::Single),
        4,
        DecodeLimits {
            max_row_bytes_per_value: u64::MAX,
            ..DecodeLimits::default()
        },
    );
    let mut accepted = 0i64;
    loop {
        let before = state(&d);
        match d.push(&meta(accepted), &v) {
            Ok(_) => accepted += 1,
            Err(PushError::Full { template: 1 }) => {
                assert_eq!(state(&d), before);
                break;
            }
            Err(e) => panic!("{e}"),
        }
        assert!(accepted < 16, "no Full");
    }
    assert_eq!(accepted as usize, (i32::MAX as usize) / chunk);
    assert_eq!(d.finish(1).unwrap().unwrap().num_rows(), accepted as usize);
    d.push(&meta(accepted), &v).expect("retry");
    assert_eq!(
        d.counters(),
        SbeCounters {
            messages: accepted as u64 + 1,
            ..SbeCounters::default()
        }
    );
}

/// Caller loop livelock probe: the value overflows table A on its own, A is empty, but
/// it also touches table B which holds rows. A loop that finishes the named template and
/// retries must still end (Full naming a table with rows, or `too_large`).
#[test]
fn full_naming_an_empty_table_would_livelock_the_caller() {
    let mut d = SbeColumnar::new(blob_plan(Envelope::U16_DEFAULT), 4);
    d.set_max_column_bytes(1_000);
    d.push(&meta(0), &envelope_of(&[blob_msg(2, 10)]))
        .expect("B has a row");
    let v = envelope_of(&[blob_msg(2, 10), blob_msg(1, 1_001)]);
    let mut seen = Vec::new();
    for _ in 0..4 {
        match d.push(&meta(1), &v) {
            Err(PushError::Full { template }) => {
                let emitted = d.finish(template).expect("arrow");
                seen.push((template, emitted.map(|b| b.num_rows())));
            }
            Err(PushError::Reject(r)) => {
                seen.push((u16::MAX, None));
                assert_eq!(r.kind(), "too_large");
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    assert!(
        seen.len() <= 2
            && seen
                .iter()
                .all(|(t, rows)| *t == u16::MAX || rows.is_some()),
        "Full on a table without rows: {seen:?}"
    );
}

/// A rejected value rolls its rows back but keeps the capacity its columns grew to; no row
/// is pending, so `finish` / `finish_all` never visit that table and never give it back
/// (the release of `finish` only covers accepted batches). One poisoned buffer would pin up
/// to twice the buffer budget for the decoder's lifetime.
#[test]
fn rejected_value_does_not_pin_its_peak_capacity() {
    let ir = mini(
        9,
        0,
        &format!(
            r#"{STD_HEADER}<composite name="g16"><type name="blockLength" primitiveType="uint16"/><type name="numInGroup" primitiveType="uint16"/></composite>
<type name="K" primitiveType="char" presence="constant" length="4000">{}</type>"#,
            "C".repeat(4000)
        ),
        r#"<sbe:message name="Consts" id="4"><group name="g" id="1" dimensionType="g16"><field name="k" id="2" type="K"/></group></sbe:message>"#,
    );
    let plan = Arc::new(
        SbePlan::compile_strict(
            &ir,
            &SbeMapping {
                envelope: Envelope::U16_DEFAULT,
                ..mapping()
            },
        )
        .expect("plan"),
    );
    let mut d = SbeColumnar::new(plan, 64);
    let mut v = Vec::new();
    for _ in 0..1_000 {
        let mut w = W::le();
        w.std_header(0, 4, 9, 0);
        w.u16(0);
        w.u16(65);
        frame_u16le(&mut v, &w.b);
    }
    assert_eq!(d.push(&meta(0), &v).unwrap_err().kind(), "row_budget");
    d.finish_all().expect("arrow");
    let kept = d.reserved_bytes();
    assert!(
        kept < 16 << 20,
        "{kept} B reserved after a rejected 14 kB value"
    );
}

/// Three tables: A, B (u32-length blob) and C (group of u8, u16 dimensions).
fn three_plan() -> Arc<SbePlan> {
    let ir = mini(
        8,
        0,
        &format!(
            r#"{STD_HEADER}<composite name="blob32"><type name="length" primitiveType="uint32" maxValue="2147483647"/><type name="varData" primitiveType="uint8" length="0"/></composite>
<composite name="g16"><type name="blockLength" primitiveType="uint16"/><type name="numInGroup" primitiveType="uint16"/></composite>"#
        ),
        r#"<sbe:message name="A" id="1"><field name="a" id="1" type="uint8"/><data name="d" id="2" type="blob32"/></sbe:message>
           <sbe:message name="B" id="2"><field name="b" id="1" type="uint8"/><data name="d" id="2" type="blob32"/></sbe:message>
           <sbe:message name="C" id="3"><group name="g" id="1" dimensionType="g16"><field name="x" id="2" type="uint8"/></group></sbe:message>"#,
    );
    Arc::new(
        SbePlan::compile_strict(
            &ir,
            &SbeMapping {
                envelope: Envelope::U16_DEFAULT,
                ..mapping()
            },
        )
        .expect("plan"),
    )
}

fn c_msg(entries: u16) -> Vec<u8> {
    let mut w = W::le();
    w.std_header(0, 3, 8, 0);
    w.u16(1);
    w.u16(entries);
    w.fill(entries as usize, 1);
    w.b
}

/// The overflowing table was empty before the value ⇒ `too_large` at once, even
/// when other tables (touched by the value or not) hold rows; those rows are untouched.
/// Overflows tried: a binary `data` column after messages that fit in non-empty tables, and
/// a metadata value copied on the row.
#[test]
fn overflow_of_an_empty_table_is_too_large_whatever_the_others_hold() {
    let cap = 1_000usize;
    let big = vec![b'h'; 1_200];
    let cases: Vec<(&str, Vec<u8>, bool)> = vec![
        (
            "data of A",
            envelope_of(&[blob_msg(2, 10), c_msg(3), blob_msg(1, cap + 1)]),
            false,
        ),
        // A metadata value copied on A's row exceeds the cap of A's empty key column.
        ("key of A", envelope_of(&[blob_msg(1, 0)]), true),
        // Group list columns are not covered: `set_max_column_bytes` does not apply to them
        // (they stop at `i32::MAX` entries only), and a value holds at most
        // `max_entries_per_value` entries, so it cannot overflow an empty group list.
    ];
    for (name, v, with_key) in cases {
        let mut d = SbeColumnar::new(three_plan(), 4);
        d.set_max_column_bytes(cap);
        // B (and C unless it is the overflowing one) hold rows; the overflowing table is empty.
        let mut warm = vec![blob_msg(2, 5)];
        if !name.contains("of C") {
            warm.push(c_msg(2));
        }
        if !name.contains("of A") {
            warm.push(blob_msg(1, 5));
        }
        d.push(&meta(0), &envelope_of(&warm)).expect("warm");
        let before = state(&d);
        let m = if with_key {
            [MetaValue::Int64(1), MetaValue::Binary(&big)]
        } else {
            meta(1)
        };
        let r = d.push(&m, &v);
        match r {
            Err(PushError::Reject(r)) => assert_eq!(r.kind(), "too_large", "{name}: {r}"),
            other => panic!("{name}: {other:?}"),
        }
        let after = state(&d);
        assert_eq!(after.rows, before.rows, "{name}");
        assert_eq!(after.bytes, before.bytes, "{name}");
        assert_eq!(
            after.counters.rejected,
            before.counters.rejected + 1,
            "{name}"
        );
        assert_eq!(after.counters.messages, before.counters.messages, "{name}");
        // Same value after finish_all: still too_large, never Full.
        d.finish_all().expect("arrow");
        assert_eq!(d.push(&m, &v).unwrap_err().kind(), "too_large", "{name}");
    }
}

/// Contrast: the same overflow when the overflowing table had rows is `Full`, then the retry
/// after `finish_all` succeeds if the value fits alone.
#[test]
fn overflow_of_a_non_empty_table_is_full_then_fits() {
    let mut d = SbeColumnar::new(three_plan(), 4);
    d.set_max_column_bytes(1_000);
    let big = vec![b'h'; 400];
    let with_key = [MetaValue::Int64(1), MetaValue::Binary(&big)];
    for (m, v, keyed) in [
        (
            meta(1),
            envelope_of(&[blob_msg(2, 10), blob_msg(1, 500)]),
            false,
        ),
        // A holds a 400-byte key; the buffer adds 2 × 400 on A's rows (fits alone, not on
        // top of the pending ones).
        (
            with_key,
            envelope_of(&[blob_msg(2, 0), blob_msg(1, 0), blob_msg(1, 0)]),
            true,
        ),
    ] {
        d.push(&meta(0), &envelope_of(&[blob_msg(1, 600)]))
            .expect("A holds rows");
        if !keyed {
            assert_eq!(d.rows(1), 1);
        } else {
            d.push(&with_key, &envelope_of(&[blob_msg(1, 0)]))
                .expect("A holds a 400-byte key");
        }
        let before = state(&d);
        match d.push(&m, &v) {
            Err(PushError::Full { template: 1 }) => {}
            other => panic!("{other:?}"),
        }
        assert_eq!(state(&d), before);
        d.finish_all().expect("arrow");
        let n = d.push(&m, &v).expect("retry");
        assert_eq!(n as usize, Envelope::U16_DEFAULT.split(&v, 8).count());
        d.finish_all().expect("arrow");
    }
}
