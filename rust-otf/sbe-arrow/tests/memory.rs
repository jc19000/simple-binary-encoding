//! Allocation and memory bounds of the columnar decoder, measured with `dhat` (heap
//! peak) and `reserved_bytes`. One profiler per process, hence a single test; the scenarios
//! with small bounds run first so that the global peak does not hide theirs.
//! - hostile lengths and counts allocate nothing before the reject;
//! - per-buffer limits: the empty-entries probe (14 kB, 1 000 × 65 535 empty entries),
//!   constants and metadata multiplied by the envelope;
//! - 65 536 group entries per value (all levels) at the default limit, 65 537 refused;
//! - a huge batch costs a bounded number of bytes per row; a giant string is copied once;
//! - lazy reservation: 100 templates, 3 active.

mod writer;

use std::sync::Arc;

use sbe_arrow::{DecodeLimits, Envelope, SbeColumnar, SbeIr, SbeMapping, SbePlan};
use writer::*;

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

const HEADER: &str = r#"<composite name="messageHeader">
  <type name="blockLength" primitiveType="uint16"/><type name="templateId" primitiveType="uint16"/>
  <type name="schemaId" primitiveType="uint16"/><type name="version" primitiveType="uint16"/>
</composite>
<composite name="g16"><type name="blockLength" primitiveType="uint16"/><type name="numInGroup" primitiveType="uint16"/></composite>
<composite name="g32"><type name="blockLength" primitiveType="uint16"/><type name="numInGroup" primitiveType="uint32"/></composite>
<composite name="blob32"><type name="length" primitiveType="uint32" maxValue="2147483647"/><type name="varData" primitiveType="uint8" length="0"/></composite>"#;

fn plan(types: &str, messages: &str, version: u16) -> Arc<SbePlan> {
    plan_env(types, messages, version, Envelope::Single)
}

fn plan_env(types: &str, messages: &str, version: u16, envelope: Envelope) -> Arc<SbePlan> {
    let long = "N".repeat(250);
    let constant = "C".repeat(4000);
    let xml = format!(
        r#"<sbe:messageSchema xmlns:sbe="http://fixprotocol.io/2016/sbe" id="9" version="{version}">
<types>{HEADER}
<enum name="E" encodingType="uint8"><validValue name="{long}">1</validValue></enum>
<type name="K" primitiveType="char" presence="constant" length="4000">{constant}</type>
{types}</types>{messages}</sbe:messageSchema>"#
    );
    let ir = SbeIr::from_xml(&xml).unwrap_or_else(|e| panic!("{e}"));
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

const MESSAGES: &str = r#"
<sbe:message name="Blob" id="1"><field name="a" id="1" type="uint8"/><data name="d" id="2" type="blob32"/></sbe:message>
<sbe:message name="Late" id="2"><group name="g" id="1" dimensionType="g16"><field name="x" id="2" type="int64" sinceVersion="1"/><field name="y" id="3" type="int64" sinceVersion="1"/></group></sbe:message>
<sbe:message name="Names" id="3"><group name="g" id="1" dimensionType="g16"><field name="e" id="2" type="E"/></group></sbe:message>
<sbe:message name="Consts" id="4"><group name="g" id="1" dimensionType="g16"><field name="k" id="2" type="K"/></group></sbe:message>
<sbe:message name="Wide" id="5"><group name="g" id="1" dimensionType="g32"><field name="x" id="2" type="uint8"/></group></sbe:message>
<sbe:message name="Nest" id="6"><group name="o" id="1" dimensionType="g16"><group name="i" id="2" dimensionType="g16"><field name="x" id="3" type="uint8"/></group></group></sbe:message>"#;

fn group_msg(template: u16, version: u16, bl: u16, n: u32, wide: bool, entry: &[u8]) -> Vec<u8> {
    let mut w = W::le();
    w.std_header(0, template, 9, version);
    w.u16(bl);
    if wide {
        w.u32(n);
    } else {
        w.u16(n as u16);
    }
    for _ in 0..n {
        w.b.extend_from_slice(entry);
    }
    w.b
}

/// Heap growth peak (bytes) of `f`, measured above the current heap size.
fn peak<R>(f: impl FnOnce() -> R) -> (R, u64) {
    let before = dhat::HeapStats::get();
    let r = f();
    let after = dhat::HeapStats::get();
    let grown = if after.max_bytes > before.max_bytes {
        after.max_bytes as u64 - before.curr_bytes as u64
    } else {
        0
    };
    (r, grown)
}

#[test]
fn memory_stays_bounded() {
    let _profiler = dhat::Profiler::builder().testing().build();
    let p = plan("", MESSAGES, 1);
    let limits = DecodeLimits {
        max_entries_per_value: 65_536,
        max_row_bytes_per_value: 1 << 20,
    };
    let mut d = SbeColumnar::with_limits(p.clone(), 64, limits);
    // Warm-up of every table, so that later peaks are data, not first reservations.
    for v in [
        {
            let mut w = W::le();
            w.std_header(1, 1, 9, 1);
            w.u8(0);
            w.var(4, b"x");
            w.b
        },
        group_msg(2, 1, 16, 1, false, &[0; 16]),
        group_msg(3, 1, 1, 1, false, &[1]),
        group_msg(4, 1, 0, 1, false, &[]),
        group_msg(5, 1, 1, 1, true, &[1]),
        group_msg(6, 1, 0, 1, false, &[1, 0, 0, 0]),
    ] {
        d.push(&meta(0), &v).expect("warm-up");
    }
    d.finish_all().expect("arrow");

    // 1. A 4 GiB data length in a 20-byte message.
    let mut w = W::le();
    w.std_header(1, 1, 9, 1);
    w.u8(0);
    w.u32(u32::MAX);
    w.u64(0);
    let (r, grown) = peak(|| d.push(&meta(1), &w.b));
    assert_eq!(r.unwrap_err().kind(), "truncated");
    eprintln!("u32::MAX data length: peak +{grown} B");
    assert!(
        grown < 64 << 10,
        "allocated {grown} B for a truncated value"
    );

    // 2. 65 535 zero-length entries whose fields are all from a later version: 16 bytes
    //    of null values per entry with no wire bytes, 1 MiB budget.
    let v = group_msg(2, 0, 0, 65_535, false, &[]);
    let (r, grown) = peak(|| d.push(&meta(2), &v));
    eprintln!(
        "65 535 empty entries (v0): {:?}, peak +{grown} B",
        r.as_ref().map_err(|e| e.kind())
    );
    assert_eq!(r.unwrap_err().kind(), "row_budget");
    assert!(
        grown < 1 << 20,
        "allocated {grown} B before the budget reject"
    );

    // 3. Enum-name amplification: 1 wire byte → 250 bytes of name per entry.
    let v = group_msg(3, 1, 1, 65_535, false, &[1]);
    let (r, grown) = peak(|| d.push(&meta(3), &v));
    eprintln!(
        "enum names ×65 535: {:?}, peak +{grown} B",
        r.as_ref().map_err(|e| e.kind())
    );
    assert_eq!(r.map_err(|e| e.kind()).err(), Some("row_budget"));
    assert!(
        grown < 2 << 20,
        "allocated {grown} B before the budget reject"
    );

    // 4. Constant amplification: 0 wire bytes → 4 000 bytes per entry.
    let v = group_msg(4, 1, 0, 65_535, false, &[]);
    let (r, grown) = peak(|| d.push(&meta(4), &v));
    eprintln!(
        "constants ×65 535: {:?}, peak +{grown} B",
        r.as_ref().map_err(|e| e.kind())
    );
    assert_eq!(r.map_err(|e| e.kind()).err(), Some("row_budget"));
    assert!(
        grown < 2 << 20,
        "allocated {grown} B before the budget reject"
    );

    // 5. Huge counts claimed by tiny messages.
    let v = group_msg(5, 1, 1, 0, true, &[]);
    let mut huge = v.clone();
    huge[10..14].copy_from_slice(&u32::MAX.to_le_bytes());
    let (r, grown) = peak(|| d.push(&meta(5), &huge));
    assert_eq!(r.unwrap_err().kind(), "bad_length");
    assert!(grown < 64 << 10);
    let mut huge0 = huge.clone();
    huge0[8..10].copy_from_slice(&0u16.to_le_bytes());
    let (r, grown) = peak(|| d.push(&meta(5), &huge0));
    assert_eq!(r.unwrap_err().kind(), "too_many_entries");
    assert!(grown < 64 << 10);

    // 5b. Empty-entries probe: a 14 kB buffer of 1 000 frames, each a message with
    //     65 535 empty entries. Per-value limits: one reject, nothing allocated.
    let pm = plan_env("", MESSAGES, 1, Envelope::U16_DEFAULT);
    let mut dm = SbeColumnar::new(pm.clone(), 64);
    let frames = |template: u16, n: u16, count: usize| {
        let mut v = Vec::new();
        for _ in 0..count {
            frame_u16le(&mut v, &group_msg(template, 0, 0, u32::from(n), false, &[]));
        }
        v
    };
    let b1 = frames(2, 65_535, 1_000);
    assert_eq!(b1.len(), 14_000);
    let before = dm.buffered_bytes();
    let (r, grown) = peak(|| dm.push(&meta(11), &b1));
    eprintln!(
        "probe, 1 000 × 65 535 empty entries in 14 kB: {:?}, peak +{grown} B",
        r.as_ref().map_err(|e| e.kind())
    );
    assert_eq!(r.map_err(|e| e.kind()).err(), Some("too_many_entries"));
    assert_eq!(dm.buffered_bytes(), before);
    // The first message (65 535 entries, ≈ 1 MiB of null values) is decoded before the
    // second one crosses the per-value entry limit: bounded by the limits, not by 1 000×.
    assert!(grown < 4 << 20, "{grown} B for the probe");
    // 6. 65 536 entries: accepted at the limit, 65 537 rejected; all levels count.
    let mut d = SbeColumnar::new(p.clone(), 64);
    let at_limit = group_msg(5, 1, 1, 65_536, true, &[7]);
    let (r, grown) = peak(|| d.push(&meta(6), &at_limit));
    r.expect("65 536 entries at the default limit");
    eprintln!("65 536 entries of 1 byte: peak +{grown} B");
    assert!(grown < 8 << 20, "{grown} B for 65 536 one-byte entries");
    let over = group_msg(5, 1, 1, 65_537, true, &[7]);
    assert_eq!(
        d.push(&meta(7), &over).unwrap_err().kind(),
        "too_many_entries"
    );
    let nested = |outer: u16, inner: u16| {
        let mut w = W::le();
        w.std_header(0, 6, 9, 1);
        w.u16(0);
        w.u16(outer);
        for _ in 0..outer {
            w.u16(1);
            w.u16(inner);
            w.fill(inner as usize, 3);
        }
        w.b
    };
    d.push(&meta(8), &nested(256, 255))
        .expect("256 + 256 × 255 = 65 536 entries");
    assert_eq!(
        d.push(&meta(9), &nested(256, 256)).unwrap_err().kind(),
        "too_many_entries"
    );
    assert_eq!(d.rows(5), 1);
    assert_eq!(d.rows(6), 1);
    d.finish_all().expect("arrow");

    // 8. A 32 MiB string is copied once (data counts in the 64 MiB value budget).
    let mut d = SbeColumnar::new(p.clone(), 4);
    let mut w = W::le();
    w.std_header(1, 1, 9, 1);
    w.u8(0);
    w.b.reserve_exact((32 << 20) + 4);
    w.u32(32 << 20);
    w.b.extend(std::iter::repeat_n(b'z', 32 << 20));
    let (r, grown) = peak(|| d.push(&meta(10), &w.b));
    assert_eq!(r.map_err(|e| e.kind()), Ok(1), "32 MiB data");
    eprintln!("32 MiB data: peak +{grown} B");
    assert!(grown < 3 * (32 << 20) + (1 << 20), "{grown} B for 32 MiB");
    drop(d);
    // 7. A huge batch: 1 M heartbeats of the feed schema, bytes per row bounded.
    let feed = plan_of("market_feed_v2.xml", mapping());
    let mut fd = SbeColumnar::new(feed, 1024);
    let base = fd.buffered_bytes();
    let mut w = W::le();
    feed_heartbeat(&mut w, 7, 42);
    let hb = w.b;
    let (_, grown) = peak(|| {
        for o in 0..1_000_000 {
            fd.push(&meta(o), &hb).expect("heartbeat");
        }
    });
    let per_row = (fd.buffered_bytes() - base) as f64 / 1e6;
    eprintln!("1 M heartbeats: {per_row:.1} B/row buffered, peak +{grown} B");
    assert!(per_row < 128.0, "{per_row} B per heartbeat row");
    assert!(grown < 400 << 20, "{grown} B peak for 1 M rows");
    let b = fd.finish(1001).expect("arrow").expect("rows");
    assert_eq!(b.num_rows(), 1_000_000);
    drop(b);
    drop(fd);

    // Large-peak scenarios last, so that the global peak does not hide earlier ones.
    // Same shape under the entry limit (1 000 × 65 entries) but 4 000-byte constants:
    // 260 MB of output from 14 kB, stopped by the byte budget.
    let b1c = frames(4, 65, 1_000);
    let (r, grown) = peak(|| dm.push(&meta(12), &b1c));
    eprintln!(
        "1 000 × 65 constant entries: {:?}, peak +{grown} B",
        r.as_ref().map_err(|e| e.kind())
    );
    assert_eq!(r.map_err(|e| e.kind()).err(), Some("row_budget"));
    // The budget is charged message by message: about 64 MiB are written before the reject,
    // and vector doubling puts the peak near twice the budget. The capacity stays reserved
    // after the rollback until the next `finish`.
    let budget = DecodeLimits::default().max_row_bytes_per_value;
    eprintln!(
        "  after the reject: reserved_bytes {} B, buffered {} B",
        dm.reserved_bytes(),
        dm.buffered_bytes()
    );
    // `grown` may be hidden by an earlier global peak: the reserved capacity is the measure.
    let _ = grown;
    assert!(
        dm.reserved_bytes() as u64 <= 2 * budget + (8 << 20),
        "{} B reserved by the budget reject",
        dm.reserved_bytes()
    );
    dm.finish_all().expect("arrow");
    // Capacity pinned after a rejected buffer: see rejects.rs
    // `rejected_value_does_not_pin_its_peak_capacity`.

    // 5c. Metadata multiplied by the envelope: a 0.5 MiB key copied on every row.
    let big = vec![b'h'; 512 << 10];
    let hm = [
        sbe_arrow::MetaValue::Int64(13),
        sbe_arrow::MetaValue::Binary(&big),
    ];
    let blobs = |count: usize| {
        let mut v = Vec::new();
        for _ in 0..count {
            let mut w = W::le();
            w.std_header(1, 1, 9, 1);
            w.u8(0);
            w.var(4, b"");
            frame_u16le(&mut v, &w.b);
        }
        v
    };
    let v200 = blobs(200);
    let before = dm.buffered_bytes();
    let (r, grown) = peak(|| dm.push(&hm, &v200));
    eprintln!(
        "0.5 MiB key × 200 messages: {:?}, peak +{grown} B",
        r.as_ref().map_err(|e| e.kind())
    );
    assert_eq!(r.map_err(|e| e.kind()).err(), Some("row_budget"));
    assert_eq!(dm.buffered_bytes(), before);
    assert!(
        grown <= 2 * budget + (8 << 20),
        "{grown} B before the budget reject"
    );
    // 100 messages (50 MiB of copies) fit the default 64 MiB budget.
    let v100 = blobs(100);
    let (r, grown) = peak(|| dm.push(&hm, &v100));
    assert_eq!(r.map_err(|e| e.kind()), Ok(100));
    let added = (dm.buffered_bytes() - before) as u64;
    eprintln!("0.5 MiB key × 100 messages: +{added} B buffered, peak +{grown} B");
    assert!(
        added >= 100 * (512 << 10),
        "key not copied per row: {added}"
    );
    assert!(
        added <= DecodeLimits::default().max_row_bytes_per_value + v100.len() as u64,
        "{added} B"
    );
    drop(dm);

    // 9. Lazy reservation: 100 templates of 20 fields, `capacity` 8 192, 3 active.
    let mut xml = String::new();
    for t in 1..=100 {
        xml.push_str(&format!(r#"<sbe:message name="T{t}" id="{t}">"#));
        for f in 1..=20 {
            xml.push_str(&format!(r#"<field name="f{f}" id="{f}" type="int64"/>"#));
        }
        xml.push_str("</sbe:message>");
    }
    let wide = plan("", &xml, 0);
    let h0 = dhat::HeapStats::get().curr_bytes;
    let mut d = SbeColumnar::new(wide, 8192);
    let idle = dhat::HeapStats::get().curr_bytes - h0;
    let row = |t: u16| {
        let mut w = W::le();
        w.std_header(160, t, 9, 0);
        w.fill(160, 1);
        w.b
    };
    d.push(&meta(0), &row(1)).expect("t1");
    let one = dhat::HeapStats::get().curr_bytes - h0 - idle;
    d.push(&meta(1), &row(50)).expect("t50");
    d.push(&meta(2), &row(100)).expect("t100");
    let three = dhat::HeapStats::get().curr_bytes - h0;
    eprintln!(
        "100 templates, capacity 8 192: idle {idle} B, one active table +{one} B, \
         three active {three} B, reserved_bytes {}",
        d.reserved_bytes()
    );
    assert!(idle < 4 << 20, "idle decoder holds {idle} B");
    assert!(
        three <= idle + 3 * one + (64 << 10),
        "{three} B for 3 active tables ({one} B each)"
    );
    // An eager decoder would reserve the same for all 100 tables.
    assert!(three * 10 < 100 * one, "reservation is not lazy: {three} B");
}
