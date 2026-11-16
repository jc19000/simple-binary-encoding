//! The heap peak while rejecting hostile buffers is bounded and measured with `dhat` (one profiler per process, hence one test;
//! the small-bound scenario runs first so that the global peak does not hide it).

mod writer;

use std::sync::Arc;

use sbe_arrow::{
    DecodeLimits, Envelope, MetaValue, PushError, SbeColumnar, SbeIr, SbeMapping, SbePlan,
};
use writer::{mapping, meta};

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

const PROBE: &str = r#"<sbe:messageSchema xmlns:sbe="http://fixprotocol.io/2016/sbe" id="1" version="1">
  <types>
    <composite name="messageHeader">
      <type name="blockLength" primitiveType="uint16"/><type name="templateId" primitiveType="uint16"/>
      <type name="schemaId" primitiveType="uint16"/><type name="version" primitiveType="uint16"/>
    </composite>
    <composite name="groupSizeEncoding">
      <type name="blockLength" primitiveType="uint16"/><type name="numInGroup" primitiveType="uint16"/>
    </composite>
  </types>
  <sbe:message name="M" id="1">
    <group name="g" id="2"><field name="x" id="3" type="uint32" sinceVersion="1"/></group>
  </sbe:message>
</sbe:messageSchema>"#;

/// `[u16 len][header bl=0 tid=1 sid=1 ver=0][dim bl=0 num=entries]`.
fn frame(entries: u16) -> Vec<u8> {
    let mut f = 12u16.to_le_bytes().to_vec();
    for x in [0u16, 1, 1, 0, 0, entries] {
        f.extend_from_slice(&x.to_le_bytes());
    }
    f
}

/// Heap peak above the current heap while running `f`.
fn peak_of<T>(f: impl FnOnce() -> T) -> (T, u64) {
    let before = dhat::HeapStats::get().curr_bytes as u64;
    let r = f();
    (r, dhat::HeapStats::get().max_bytes as u64 - before)
}

#[test]
fn hostile_values_are_rejected_within_a_bounded_peak() {
    let _profiler = dhat::Profiler::builder().testing().build();
    let ir = SbeIr::from_xml(PROBE).expect("probe schema");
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

    // A 14 kB buffer: 1 000 frames of 65 535 zero-byte entries (532 MB before).
    let value: Vec<u8> = (0..1_000).flat_map(|_| frame(65_535)).collect();
    let mut dec = SbeColumnar::new(plan.clone(), 4);
    let (r, peak) = peak_of(|| dec.push(&meta(0), &value));
    assert!(
        matches!(&r, Err(PushError::Reject(e)) if e.kind() == "too_many_entries"),
        "{r:?}"
    );
    eprintln!("empty entries: {} B value, heap peak {peak} B", value.len());
    // Default limit: 65 536 entries of an int64 column with validity, doubled by growth.
    assert!(peak < 4 << 20, "peak {peak}");

    // A 0.5 MiB key on each of 2 000 minimal messages (1 GB without the budget).
    let big = vec![b'h'; 512 << 10];
    let keyed = [MetaValue::Int64(0), MetaValue::Binary(&big)];
    let value: Vec<u8> = (0..2_000).flat_map(|_| frame(0)).collect();
    let limits = DecodeLimits {
        max_row_bytes_per_value: 16 << 20,
        ..DecodeLimits::default()
    };
    let mut dec = SbeColumnar::with_limits(plan, 4, limits);
    let (r, peak) = peak_of(|| dec.push(&keyed, &value));
    assert!(
        matches!(&r, Err(PushError::Reject(e)) if e.kind() == "row_budget"),
        "{r:?}"
    );
    eprintln!(
        "copied keys: {} B value, heap peak {peak} B for a 16 MiB budget",
        value.len()
    );
    // The budget, at most doubled by vector growth, plus the reject's copy of one frame.
    assert!(peak <= 2 * (16 << 20) + (1 << 20), "peak {peak}");

    lazy_reservation_per_active_template();
}

/// 100 templates, 3 active, capacity 8 192: only the active tables reserve rows (about 83 MB per decoder for 55 templates when all were reserved).
fn lazy_reservation_per_active_template() {
    let mut messages = String::new();
    for t in 1..=100 {
        messages.push_str(&format!(r#"<sbe:message name="T{t}" id="{t}">"#));
        for f in 0..10 {
            messages.push_str(&format!(
                r#"<field name="f{f}" id="{}" type="int64"/>"#,
                f + 1
            ));
        }
        messages.push_str("</sbe:message>");
    }
    let xml = format!(
        r#"<sbe:messageSchema xmlns:sbe="http://fixprotocol.io/2016/sbe" id="2" version="0">
  <types><composite name="messageHeader">
    <type name="blockLength" primitiveType="uint16"/><type name="templateId" primitiveType="uint16"/>
    <type name="schemaId" primitiveType="uint16"/><type name="version" primitiveType="uint16"/>
  </composite></types>{messages}</sbe:messageSchema>"#
    );
    let ir = SbeIr::from_xml(&xml).expect("100 templates");
    let plan = Arc::new(SbePlan::compile_strict(&ir, &mapping()).expect("plan"));
    let before = dhat::HeapStats::get().curr_bytes;
    let mut dec = SbeColumnar::new(plan, 8192);
    let idle = dhat::HeapStats::get().curr_bytes - before;
    for t in [3u16, 50, 97] {
        let mut m = Vec::new();
        for x in [80u16, t, 2, 0] {
            m.extend_from_slice(&x.to_le_bytes());
        }
        m.extend_from_slice(&[0; 80]);
        for _ in 0..100 {
            dec.push(&meta(0), &m).expect("push");
        }
    }
    let active = dhat::HeapStats::get().curr_bytes - before;
    // One active table: 8 192 rows × (10 int64 + about 32 bytes of metadata and `_sbe_*`).
    let per_table = 8192 * (10 * 8 + 32);
    eprintln!("100 templates: {idle} B idle, {active} B with 3 active (≈ {per_table} B each)");
    assert!(idle < 1 << 20, "idle {idle}");
    assert!(active < idle + 4 * per_table, "active {active}");
    assert!(active > 2 * per_table, "the active tables reserve the hint");
    assert!(dec.reserved_bytes() <= active);
}
