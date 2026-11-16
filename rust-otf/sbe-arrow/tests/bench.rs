//! Decoder throughput, one core, Arrow arrays included: a flat message of 20 primitive fields
//! (≈ 120 bytes), and a message with a group of 5 entries × 5 fields, a nested group of 2
//! entries and 2 varData of 32 bytes; for both the columnar and the on-the-fly decoder.
//! Informative only: numbers depend on the machine.
//!
//! `cargo test --release -p sbe-arrow --test bench -- --ignored --nocapture`

use std::sync::Arc;
use std::time::Instant;

use sbe_arrow::{
    MetaColumn, MetaType, MetaValue, SbeColumnar, SbeEncoder, SbeIr, SbeMapping, SbePlan, SbeValue,
};
use sbe_otf::{OtfDecoder, OtfVisitor, Value};

const HEADER: &str = r#"
    <composite name="messageHeader">
      <type name="blockLength" primitiveType="uint16"/><type name="templateId" primitiveType="uint16"/>
      <type name="schemaId" primitiveType="uint16"/><type name="version" primitiveType="uint16"/>
    </composite>
    <composite name="groupSizeEncoding">
      <type name="blockLength" primitiveType="uint16"/><type name="numInGroup" primitiveType="uint8"/>
    </composite>
    <composite name="varString">
      <type name="length" primitiveType="uint16"/><type name="varData" primitiveType="uint8" length="0" characterEncoding="UTF-8"/>
    </composite>
    <composite name="varBytes">
      <type name="length" primitiveType="uint16"/><type name="varData" primitiveType="uint8" length="0"/>
    </composite>
    <type name="oi64" primitiveType="int64" presence="optional"/>
    <type name="ou32" primitiveType="uint32" presence="optional"/>
    <enum name="Side" encodingType="uint8"><validValue name="Buy">1</validValue><validValue name="Sell">2</validValue></enum>"#;

/// 4 int64 + 3 uint64 + 3 double + 4 int32 + 3 uint32 + 3 float = 20 fields, 120 bytes.
const FLAT: &str = r#"<sbe:message name="Flat" id="1">
    <field name="a1" id="1" type="int64"/><field name="a2" id="2" type="oi64"/>
    <field name="a3" id="3" type="int64"/><field name="a4" id="4" type="int64"/>
    <field name="b1" id="5" type="uint64"/><field name="b2" id="6" type="uint64"/><field name="b3" id="7" type="uint64"/>
    <field name="c1" id="8" type="double"/><field name="c2" id="9" type="double"/><field name="c3" id="10" type="double"/>
    <field name="d1" id="11" type="int32"/><field name="d2" id="12" type="int32"/>
    <field name="d3" id="13" type="int32"/><field name="d4" id="14" type="int32"/>
    <field name="e1" id="15" type="uint32"/><field name="e2" id="16" type="ou32"/><field name="e3" id="17" type="uint32"/>
    <field name="f1" id="18" type="float"/><field name="f2" id="19" type="float"/><field name="f3" id="20" type="float"/>
  </sbe:message>"#;

const NESTED: &str = r#"<sbe:message name="Nested" id="2">
    <field name="id" id="1" type="uint64"/><field name="ts" id="2" type="int64"/>
    <field name="qty" id="3" type="int32"/><field name="side" id="4" type="Side"/>
    <group name="legs" id="10">
      <field name="price" id="11" type="int64"/><field name="size" id="12" type="int32"/>
      <field name="side" id="13" type="Side"/><field name="ratio" id="14" type="double"/>
      <field name="venue" id="15" type="ou32"/>
      <group name="fills" id="20"><field name="px" id="21" type="int64"/><field name="n" id="22" type="uint32"/></group>
    </group>
    <data name="text" id="30" type="varString"/>
    <data name="blob" id="31" type="varBytes"/>
  </sbe:message>"#;

fn ir() -> Arc<SbeIr> {
    let xml = format!(
        r#"<sbe:messageSchema xmlns:sbe="http://fixprotocol.io/2016/sbe" id="77" version="0">
  <types>{HEADER}</types>{FLAT}{NESTED}</sbe:messageSchema>"#
    );
    Arc::new(SbeIr::from_xml(&xml).expect("bench schema"))
}

fn flat(i: u64) -> SbeValue {
    let mut m = std::collections::BTreeMap::new();
    for (k, n) in ["a1", "a2", "a3", "a4"].iter().enumerate() {
        m.insert((*n).into(), SbeValue::Int((i * 31 + k as u64) as i64));
    }
    for n in ["b1", "b2", "b3"] {
        m.insert(n.into(), SbeValue::UInt(i.wrapping_mul(0x9E37_79B9)));
    }
    for n in ["c1", "c2", "c3"] {
        m.insert(n.into(), SbeValue::Float(i as f64 * 0.5));
    }
    for n in ["d1", "d2", "d3", "d4"] {
        m.insert(n.into(), SbeValue::Int(i as i64 % 1000));
    }
    for n in ["e1", "e2", "e3"] {
        m.insert(n.into(), SbeValue::UInt(i % 7));
    }
    for n in ["f1", "f2", "f3"] {
        m.insert(n.into(), SbeValue::Float(1.25));
    }
    SbeValue::Composite(m)
}

fn nested(i: u64) -> SbeValue {
    let fill = |j: u64| SbeValue::map([("px", SbeValue::Int(j as i64)), ("n", SbeValue::UInt(j))]);
    let leg = |j: u64| {
        SbeValue::map([
            ("price", SbeValue::Int((i + j) as i64)),
            ("size", SbeValue::Int(j as i64)),
            ("side", SbeValue::Str("Sell".into())),
            ("ratio", SbeValue::Float(0.25)),
            ("venue", SbeValue::UInt(j)),
            ("fills", SbeValue::Group(vec![fill(1), fill(2)])),
        ])
    };
    SbeValue::Composite(SbeValue::map([
        ("id", SbeValue::UInt(i)),
        ("ts", SbeValue::Int(i as i64)),
        ("qty", SbeValue::Int(3)),
        ("side", SbeValue::Str("Buy".into())),
        ("legs", SbeValue::Group((0..5).map(leg).collect())),
        ("text", SbeValue::Str("x".repeat(32))),
        ("blob", SbeValue::Bytes(vec![7; 32])),
    ]))
}

/// Decodes `n` messages from `pool` (cycled), finishing a batch every `batch` rows.
/// Returns messages per second.
fn run(plan: &Arc<SbePlan>, template: u16, pool: &[Vec<u8>], n: usize, batch: usize) -> f64 {
    let mut dec = SbeColumnar::new(plan.clone(), batch);
    let meta = [MetaValue::Int64(0), MetaValue::Binary(b"k-0001")];
    // Warm-up: reaches the steady-state capacities.
    for m in pool.iter().take(batch) {
        dec.push(&meta, m).expect("push");
    }
    dec.finish(template).expect("finish");
    let start = Instant::now();
    let mut rows = 0usize;
    for (i, m) in pool.iter().cycle().take(n).enumerate() {
        let meta = [MetaValue::Int64(i as i64), meta[1]];
        dec.push(&meta, m).expect("push");
        rows += 1;
        if rows == batch {
            std::hint::black_box(dec.finish(template).expect("finish"));
            rows = 0;
        }
    }
    std::hint::black_box(dec.finish(template).expect("finish"));
    n as f64 / start.elapsed().as_secs_f64()
}

#[test]
#[ignore = "throughput bench: run in release with --ignored --nocapture"]
fn decoder_throughput() {
    let ir = ir();
    let enc = SbeEncoder::new(ir.clone());
    let mapping = SbeMapping {
        metadata: vec![
            MetaColumn::new("offset", MetaType::Int64, false),
            MetaColumn::new("key", MetaType::Binary, true),
        ],
        ..SbeMapping::default()
    };
    let plan = Arc::new(SbePlan::compile_strict(&ir, &mapping).expect("plan"));
    let encode = |t: u16, f: &dyn Fn(u64) -> SbeValue| -> Vec<Vec<u8>> {
        (0..1024)
            .map(|i| {
                let mut out = Vec::new();
                enc.encode(t, &f(i), &mut out).expect("encode");
                out
            })
            .collect()
    };
    let flat_pool = encode(1, &flat);
    let nested_pool = encode(2, &nested);
    let n = if cfg!(debug_assertions) {
        50_000
    } else {
        3_000_000
    };
    let best = |pool: &[Vec<u8>], t: u16, n: usize| {
        (0..5)
            .map(|_| run(&plan, t, pool, n, 8192))
            .fold(0.0, f64::max)
    };
    let f = best(&flat_pool, 1, n);
    let g = best(&nested_pool, 2, n / 4);
    eprintln!(
        "flat ({} B/msg): {:.2} M msg/s ({:.0} MB/s); groups ({} B/msg): {:.2} M msg/s ({:.0} MB/s); best of 5",
        flat_pool[0].len(),
        f / 1e6,
        f * flat_pool[0].len() as f64 / 1e6,
        nested_pool[0].len(),
        g / 1e6,
        g * nested_pool[0].len() as f64 / 1e6
    );
    let otf = OtfDecoder::new(ir.clone());
    let best_otf =
        |pool: &[Vec<u8>], n: usize| (0..5).map(|_| otf_run(&otf, pool, n)).fold(0.0, f64::max);
    let f = best_otf(&flat_pool, n);
    let g = best_otf(&nested_pool, n / 4);
    eprintln!(
        "on-the-fly: flat {:.2} M msg/s, groups {:.2} M msg/s; best of 5",
        f / 1e6,
        g / 1e6
    );
}

/// Touches every scalar so that the decoding is not optimised away.
struct Sum(u64);

impl<'a> OtfVisitor<'a> for Sum {
    fn encoding(&mut self, _ty: &'a sbe_otf::ir::EncodedType, v: Value<'a>) {
        if let Value::Scalar(p) = v {
            self.0 = self.0.wrapping_add(match p {
                sbe_otf::PrimValue::Int(i) => i as u64,
                sbe_otf::PrimValue::UInt(u) => u,
                sbe_otf::PrimValue::Float(f) => f.to_bits(),
            });
        }
    }

    fn var_data(&mut self, _d: &'a sbe_otf::ir::DataIr, v: Option<&'a [u8]>) {
        self.0 = self.0.wrapping_add(v.map_or(0, |b| b.len() as u64));
    }
}

fn otf_run(dec: &OtfDecoder, pool: &[Vec<u8>], n: usize) -> f64 {
    let mut sum = Sum(0);
    let start = Instant::now();
    for m in pool.iter().cycle().take(n) {
        dec.decode(m, &mut sum).expect("decode");
    }
    std::hint::black_box(sum.0);
    n as f64 / start.elapsed().as_secs_f64()
}
