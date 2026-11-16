//! Hostile schemas: every one must be refused quickly, without stack overflow or memory
//! blow-up.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use sbe_otf::{SbeIr, SbeIrErrorKind, SbeLimits};

const HEADER: &str = r#"
    <composite name="messageHeader">
      <type name="blockLength" primitiveType="uint16"/>
      <type name="templateId" primitiveType="uint16"/>
      <type name="schemaId" primitiveType="uint16"/>
      <type name="version" primitiveType="uint16"/>
    </composite>
    <composite name="groupSizeEncoding">
      <type name="blockLength" primitiveType="uint16"/>
      <type name="numInGroup" primitiveType="uint16"/>
    </composite>"#;

fn schema(types: &str, messages: &str) -> String {
    format!(
        r#"<sbe:messageSchema xmlns:sbe="http://fixprotocol.io/2016/sbe" id="1" version="0">
  <types>{HEADER}{types}</types>{messages}</sbe:messageSchema>"#
    )
}

fn refused_fast(xml: &str) -> SbeIrErrorKind {
    let start = Instant::now();
    let r = SbeIr::from_xml(xml);
    let took = start.elapsed();
    assert!(took < Duration::from_millis(100), "took {took:?}");
    match r {
        Ok(_) => panic!("hostile schema accepted"),
        Err(e) => e.kind,
    }
}

fn is_limit(k: &SbeIrErrorKind, what: &str) -> bool {
    matches!(k, SbeIrErrorKind::LimitExceeded { what: w, .. } if *w == what)
}

#[test]
fn deeply_nested_groups() {
    let mut body = String::new();
    for i in 0..1000 {
        let _ = write!(body, r#"<group name="g{i}" id="{}">"#, i + 1);
    }
    body.push_str(r#"<field name="x" id="5000" type="uint8"/>"#);
    body.push_str(&"</group>".repeat(1000));
    let k = refused_fast(&schema(
        "",
        &format!(r#"<sbe:message name="M" id="1">{body}</sbe:message>"#),
    ));
    assert!(is_limit(&k, "nesting depth"), "{k:?}");
}

#[test]
fn deeply_nested_inline_composites() {
    let mut t = String::new();
    for i in 0..1000 {
        let _ = write!(t, r#"<composite name="c{i}">"#);
    }
    t.push_str(r#"<type name="x" primitiveType="uint8"/>"#);
    t.push_str(&"</composite>".repeat(1000));
    let k = refused_fast(&schema(&t, r#"<sbe:message name="M" id="1"/>"#));
    assert!(is_limit(&k, "nesting depth"), "{k:?}");
}

#[test]
fn long_flat_ref_chain() {
    let mut t =
        String::from(r#"<composite name="c0"><type name="x" primitiveType="uint8"/></composite>"#);
    for i in 1..10_000 {
        let _ = write!(
            t,
            r#"<composite name="c{i}"><ref name="r" type="c{}"/></composite>"#,
            i - 1
        );
    }
    let k = refused_fast(&schema(&t, r#"<sbe:message name="M" id="1"/>"#));
    assert!(is_limit(&k, "nesting depth"), "{k:?}");
}

#[test]
fn binary_ref_tree_explosion() {
    let mut t =
        String::from(r#"<type name="c0" primitiveType="uint8" presence="constant">1</type>"#);
    for i in 1..=40 {
        let _ = write!(
            t,
            r#"<composite name="c{i}"><ref name="a" type="c{p}"/><ref name="b" type="c{p}"/></composite>"#,
            p = i - 1
        );
    }
    let k = refused_fast(&schema(&t, r#"<sbe:message name="M" id="1"/>"#));
    assert!(is_limit(&k, "leaf columns"), "{k:?}");
}

#[test]
fn wide_ref_fan_out_hits_the_node_budget() {
    // One 5 000-leaf composite referenced by 1 000 others: each copy is within the per-type
    // bound, the total is not.
    let mut t = String::from(r#"<composite name="big">"#);
    for i in 0..5_000 {
        let _ = write!(t, r#"<type name="m{i}" primitiveType="uint8"/>"#);
    }
    t.push_str("</composite>");
    for i in 0..1_000 {
        let _ = write!(
            t,
            r#"<composite name="w{i}"><ref name="r" type="big"/></composite>"#
        );
    }
    let start = Instant::now();
    let r = SbeIr::from_xml(&schema(&t, r#"<sbe:message name="M" id="1"/>"#));
    let took = start.elapsed();
    let k = r.map(|_| ()).expect_err("refused");
    assert!(is_limit(&k.kind, "IR nodes"), "{k:?}");
    // Bounded work: about `max_ir_nodes` copies at most.
    assert!(took < Duration::from_secs(2), "took {took:?}");
}

#[test]
fn oversized_document() {
    let xml = "x".repeat(100 << 20);
    let k = refused_fast(&xml);
    assert!(is_limit(&k, "schema bytes"), "{k:?}");
}

#[test]
fn too_many_xml_nodes_and_templates() {
    let limits = SbeLimits {
        max_xml_nodes: 1_000,
        ..SbeLimits::default()
    };
    let mut m = String::new();
    for i in 0..2_000 {
        let _ = write!(m, r#"<sbe:message name="M{i}" id="{i}"/>"#);
    }
    let xml = schema("", &m);
    let e = SbeIr::from_xml_with_limits(&xml, &limits)
        .map(|_| ())
        .expect_err("refused");
    assert!(matches!(e.kind, SbeIrErrorKind::Xml(_)), "{e:?}");
    let limits = SbeLimits {
        max_templates: 100,
        ..SbeLimits::default()
    };
    let e = SbeIr::from_xml_with_limits(&xml, &limits)
        .map(|_| ())
        .expect_err("refused");
    assert!(is_limit(&e.kind, "templates"), "{e:?}");
}

#[test]
fn too_many_leaves_in_one_template() {
    let mut f = String::new();
    for i in 0..10_001 {
        let _ = write!(
            f,
            r#"<field name="f{i}" id="{}" type="uint8"/>"#,
            i % 60_000
        );
    }
    let k = refused_fast(&schema(
        "",
        &format!(r#"<sbe:message name="M" id="1">{f}</sbe:message>"#),
    ));
    assert!(is_limit(&k, "leaf columns"), "{k:?}");
}

#[test]
fn defaults_accept_a_large_legitimate_schema() {
    // 300 templates × 30 fields with a 2-level group: well inside the defaults.
    let mut m = String::new();
    for t in 1..=300 {
        let _ = write!(m, r#"<sbe:message name="T{t}" id="{t}">"#);
        for f in 0..30 {
            let _ = write!(m, r#"<field name="f{f}" id="{}" type="int64"/>"#, f + 1);
        }
        m.push_str(r#"<group name="g" id="100"><field name="a" id="101" type="int32"/><group name="h" id="102"><field name="b" id="103" type="int8"/></group></group></sbe:message>"#);
    }
    let ir = SbeIr::from_xml(&schema("", &m)).expect("legitimate schema");
    assert_eq!(ir.messages.len(), 300);
}

/// Names sorted in chain order make every `ref` hit an already resolved type;
/// the height of the copied type must still be bounded.
#[test]
fn padded_ref_chain_resolved_in_order() {
    let mut t = String::from(
        r#"<composite name="a00000"><type name="x" primitiveType="uint8"/></composite>"#,
    );
    for i in 1..1_000 {
        let _ = write!(
            t,
            r#"<composite name="a{i:05}"><ref name="r" type="a{:05}"/></composite>"#,
            i - 1
        );
    }
    let k = refused_fast(&schema(&t, r#"<sbe:message name="M" id="1"/>"#));
    assert!(is_limit(&k, "nesting depth"), "{k:?}");
}

/// 30 inline composites per type plus a `ref` to the previous type.
#[test]
fn inline_composites_plus_padded_refs() {
    let mut t = String::new();
    for i in 0..100 {
        let _ = write!(t, r#"<composite name="t{i:03}">"#);
        for j in 0..30 {
            let _ = write!(t, r#"<composite name="n{j}">"#);
        }
        t.push_str(r#"<type name="x" primitiveType="uint8"/>"#);
        if i > 0 {
            let _ = write!(t, r#"<ref name="prev" type="t{:03}"/>"#, i - 1);
        }
        t.push_str(&"</composite>".repeat(30));
        t.push_str("</composite>");
    }
    let k = refused_fast(&schema(&t, r#"<sbe:message name="M" id="1"/>"#));
    assert!(is_limit(&k, "nesting depth"), "{k:?}");
}

fn ir_depth(b: &sbe_otf::ir::BlockIr) -> u32 {
    let fields = b.fields.iter().map(|f| f.ty.height()).max().unwrap_or(0);
    let groups = b
        .groups
        .iter()
        .map(|g| 1 + ir_depth(&g.block))
        .max()
        .unwrap_or(0);
    fields.max(groups)
}

struct Rng(u64);

impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// Random schemas (composites built from refs and inline composites, groups nested at random
/// depths, type names in random order): every accepted IR has depth <= `max_depth`, and the
/// verdict depends on the structure only.
#[test]
fn accepted_ir_depth_never_exceeds_the_limit() {
    let limits = SbeLimits {
        max_depth: 8,
        ..SbeLimits::default()
    };
    let (mut accepted, mut refused) = (0, 0);
    for seed in 1..400u64 {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let n = 1 + r.next(14) as usize;
        // Type k may only reference types < k (no cycles); a random prefix shuffles the
        // resolution order (memoised or recursive).
        let names: Vec<String> = (0..n)
            .map(|k| format!("p{:03}_{k}", r.next(1000)))
            .collect();
        let mut t = String::new();
        for (k, name) in names.iter().enumerate() {
            let _ = write!(t, r#"<composite name="{name}">"#);
            let inline = r.next(4) as usize;
            for j in 0..inline {
                let _ = write!(t, r#"<composite name="i{j}">"#);
            }
            t.push_str(r#"<type name="x" primitiveType="uint8"/>"#);
            if k > 0 {
                let target = r.next(k as u64) as usize;
                let _ = write!(t, r#"<ref name="r" type="{}"/>"#, names[target]);
            }
            t.push_str(&"</composite>".repeat(inline + 1));
        }
        let groups = r.next(5) as usize;
        let mut m = String::from(r#"<sbe:message name="M" id="1">"#);
        for g in 0..groups {
            let _ = write!(m, r#"<group name="g{g}" id="{}">"#, 100 + g);
        }
        let _ = write!(
            m,
            r#"<field name="f" id="1" type="{}"/>"#,
            names[r.next(n as u64) as usize]
        );
        m.push_str(&"</group>".repeat(groups));
        m.push_str("</sbe:message>");
        match SbeIr::from_xml_with_limits(&schema(&t, &m), &limits) {
            Ok(ir) => {
                accepted += 1;
                for msg in ir.messages.values() {
                    assert!(ir_depth(&msg.block) <= limits.max_depth, "seed {seed}");
                }
                for ty in ir.types.values() {
                    assert!(ty.height() <= limits.max_depth, "seed {seed}");
                }
            }
            Err(e) => {
                assert!(is_limit(&e.kind, "nesting depth"), "seed {seed}: {e}");
                refused += 1;
            }
        }
    }
    assert!(
        accepted > 50 && refused > 50,
        "accepted {accepted}, refused {refused}"
    );
}

/// The deepest IR the defaults accept loads, encodes (one entry per group level) and decodes
/// on the fly on a 2 MiB stack, the `std` thread default.
#[test]
fn deepest_accepted_ir_fits_a_small_stack() {
    let max = SbeLimits::default().max_depth as usize;
    // 16 nested groups, then a field whose type has height max - 16.
    let mut t = String::new();
    // Height: deep (1) + inline composites + the leaf type (1) = max - 16.
    for _ in 0..(max - 18) {
        t.push_str(r#"<composite name="c">"#);
    }
    t.push_str(r#"<type name="x" primitiveType="uint8"/>"#);
    for _ in 0..(max - 18) {
        t.push_str("</composite>");
    }
    let t = format!(r#"<composite name="deep">{t}</composite>"#);
    let mut m = String::from(r#"<sbe:message name="M" id="1">"#);
    for g in 0..16 {
        let _ = write!(m, r#"<group name="g{g}" id="{}">"#, 100 + g);
    }
    m.push_str(r#"<field name="f" id="1" type="deep"/>"#);
    m.push_str(&"</group>".repeat(16));
    m.push_str("</sbe:message>");
    let xml = schema(&t, &m);
    let handle = std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            use sbe_otf::{OtfDecoder, OtfVisitor, PrimValue, SbeValue, Value};
            struct Leaf(Option<PrimValue>);
            impl<'a> OtfVisitor<'a> for Leaf {
                fn encoding(&mut self, _ty: &'a sbe_otf::ir::EncodedType, v: Value<'a>) {
                    if let Value::Scalar(p) = v {
                        self.0 = Some(p);
                    }
                }
            }
            let ir = std::sync::Arc::new(SbeIr::from_xml(&xml).expect("deepest accepted schema"));
            let enc = sbe_otf::SbeEncoder::new(ir.clone());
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
            let mut leaf = Leaf(None);
            OtfDecoder::new(ir).decode(&out, &mut leaf).expect("decode");
            leaf.0
        })
        .expect("thread");
    assert_eq!(
        handle.join().expect("no stack overflow"),
        Some(sbe_otf::PrimValue::UInt(9))
    );
}

/// Sizes and offsets never overflow and stay within the block bound.
#[test]
fn oversized_arrays_blocks_and_offsets() {
    let msg = |f: &str| format!(r#"<sbe:message name="M" id="1">{f}</sbe:message>"#);
    let k = refused_fast(&schema(
        r#"<type name="Big" primitiveType="uint64" length="600000000"/>"#,
        &msg(r#"<field name="a" id="1" type="Big"/>"#),
    ));
    assert!(is_limit(&k, "array length"), "{k:?}");
    // Without the array bound, the multiplication overflow is still an error.
    let limits = SbeLimits {
        max_array_length: u32::MAX,
        ..SbeLimits::default()
    };
    let e = SbeIr::from_xml_with_limits(
        &schema(
            r#"<type name="Big" primitiveType="uint64" length="600000000"/>"#,
            &msg(r#"<field name="a" id="1" type="Big"/>"#),
        ),
        &limits,
    )
    .map(|_| ())
    .expect_err("refused");
    assert_eq!(e.kind, SbeIrErrorKind::TooLarge);
    // Two arrays within the item bound but beyond the block bound.
    let k = refused_fast(&schema(
        r#"<type name="A" primitiveType="uint8" length="60000"/>"#,
        &msg(r#"<field name="a" id="1" type="A"/><field name="b" id="2" type="A"/>"#),
    ));
    assert!(is_limit(&k, "block length"), "{k:?}");
    // Declared blockLength, explicit field offset, composite member offset.
    let k = refused_fast(&schema(
        "",
        r#"<sbe:message name="M" id="1" blockLength="100000"/>"#,
    ));
    assert!(is_limit(&k, "block length"), "{k:?}");
    let k = refused_fast(&schema(
        "",
        &msg(r#"<field name="a" id="1" type="uint64" offset="4294967290"/>"#),
    ));
    assert!(
        matches!(k, SbeIrErrorKind::TooLarge) || is_limit(&k, "block length"),
        "{k:?}"
    );
    let k = refused_fast(&schema(
        r#"<composite name="C"><type name="x" primitiveType="uint32" offset="4294967294"/></composite>"#,
        r#"<sbe:message name="M" id="1"/>"#,
    ));
    assert!(
        matches!(k, SbeIrErrorKind::TooLarge) || is_limit(&k, "block length"),
        "{k:?}"
    );
}
