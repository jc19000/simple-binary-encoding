//! The deepest IR the default limits accept compiles, encodes (one entry per group level) and
//! decodes into Arrow on a 2 MiB stack, the `std` thread default.

use std::fmt::Write as _;
use std::sync::Arc;

use sbe_arrow::{SbeColumnar, SbeEncoder, SbeIr, SbeLimits, SbeMapping, SbePlan, SbeValue};

#[test]
fn deepest_accepted_ir_fits_a_small_stack() {
    let max = SbeLimits::default().max_depth as usize;
    // 16 nested groups, then a field whose type has height max - 16: deep (1) + inline
    // composites + the leaf type (1).
    let mut t = String::new();
    for _ in 0..(max - 18) {
        t.push_str(r#"<composite name="c">"#);
    }
    t.push_str(r#"<type name="x" primitiveType="uint8"/>"#);
    for _ in 0..(max - 18) {
        t.push_str("</composite>");
    }
    let mut m = String::from(r#"<sbe:message name="M" id="1">"#);
    for g in 0..16 {
        let _ = write!(m, r#"<group name="g{g}" id="{}">"#, 100 + g);
    }
    m.push_str(r#"<field name="f" id="1" type="deep"/>"#);
    m.push_str(&"</group>".repeat(16));
    m.push_str("</sbe:message>");
    let xml = format!(
        r#"<sbe:messageSchema xmlns:sbe="http://fixprotocol.io/2016/sbe" id="1" version="0">
  <types>
    <composite name="messageHeader">
      <type name="blockLength" primitiveType="uint16"/><type name="templateId" primitiveType="uint16"/>
      <type name="schemaId" primitiveType="uint16"/><type name="version" primitiveType="uint16"/>
    </composite>
    <composite name="groupSizeEncoding">
      <type name="blockLength" primitiveType="uint16"/><type name="numInGroup" primitiveType="uint16"/>
    </composite>
    <composite name="deep">{t}</composite>
  </types>{m}</sbe:messageSchema>"#
    );
    let handle = std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            let ir = SbeIr::from_xml(&xml).expect("deepest accepted schema");
            let plan = SbePlan::compile_strict(&ir, &SbeMapping::default()).expect("plan");
            let enc = SbeEncoder::new(Arc::new(ir));
            let mut value = SbeValue::map([("x", SbeValue::UInt(9))]);
            for _ in 0..(max - 18) {
                value = SbeValue::map([("c", SbeValue::Composite(value))]);
            }
            let mut entry = SbeValue::map([("f", SbeValue::Composite(value))]);
            for g in (0..16).rev() {
                entry = SbeValue::map([(format!("g{g}").as_str(), SbeValue::Group(vec![entry]))]);
            }
            let mut out = Vec::new();
            enc.encode(1, &SbeValue::Composite(entry), &mut out)
                .expect("encode");
            let mut dec = SbeColumnar::new(Arc::new(plan), 1);
            dec.push(&[], &out).expect("decode");
            let batch = dec.finish(1).expect("arrow").expect("one row");
            let mut text = format!("{:?}", batch.column(batch.num_columns() - 1));
            text.retain(|c| !c.is_whitespace());
            assert!(text.contains('9'), "{text}");
            batch.num_rows()
        })
        .expect("thread");
    assert_eq!(handle.join().expect("no stack overflow"), 1);
}
