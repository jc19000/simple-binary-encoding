//! The on-the-fly decoder does not allocate. `dhat` counts every heap allocation of this test
//! binary (its own global allocator, one profiler per process, hence a single test).

mod support;

use std::sync::Arc;

use sbe_otf::ir::EncodedType;
use sbe_otf::{Envelope, OtfDecoder, OtfVisitor, SbeEncoder, Value};
use support::*;

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

/// Touches every scalar so that nothing is optimised away.
#[derive(Default)]
struct Sum(u64);

impl<'a> OtfVisitor<'a> for Sum {
    fn encoding(&mut self, _ty: &'a EncodedType, v: Value<'a>) {
        if let Value::Scalar(p) = v {
            self.0 = self.0.wrapping_add(match p {
                sbe_otf::PrimValue::Int(i) => i as u64,
                sbe_otf::PrimValue::UInt(u) => u,
                sbe_otf::PrimValue::Float(f) => f.to_bits(),
            });
        }
    }
}

#[test]
fn decoding_does_not_allocate() {
    let _profiler = dhat::Profiler::builder().testing().build();
    for (rel, envelope) in [
        ("market_feed_v2.xml", Envelope::U16_DEFAULT),
        ("nested_groups_vardata.xml", Envelope::Single),
        ("sbe-tool/example-schema.xml", Envelope::Single),
        ("types_showcase.xml", Envelope::Single),
    ] {
        let ir = Arc::new(load(rel));
        let enc = SbeEncoder::new(ir.clone());
        let dec = OtfDecoder::new(ir.clone());
        let mut rng = Rng(11);
        let ids: Vec<u16> = ir.messages.keys().copied().collect();
        let values: Vec<Vec<u8>> = (0..128)
            .map(|i| {
                let t = ids[i % ids.len()];
                let mut out = Vec::new();
                enc.encode_envelope(envelope, &[(t, gen_message(&ir, t, &mut rng))], &mut out)
                    .expect("encode");
                out
            })
            .collect();
        let mut sum = Sum::default();
        let before = dhat::HeapStats::get();
        for v in &values {
            dec.decode_envelope(envelope, v, &mut sum).expect("decode");
        }
        let after = dhat::HeapStats::get();
        assert_eq!(
            after.total_blocks - before.total_blocks,
            0,
            "{rel}: allocations while decoding {} messages",
            values.len()
        );
        eprintln!("{rel}: checksum {}", sum.0);
    }
}
