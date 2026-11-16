//! A warmed-up decoder does not allocate per message. `dhat` counts every heap
//! allocation of this test binary (its own global allocator, one profiler per process, hence
//! a single test in this file).

mod support;
mod writer;

use std::sync::Arc;

use sbe_arrow::{Envelope, MetaValue, SbeColumnar, SbeEncoder, SbeMapping, SbePlan};
use support::*;
use writer::mapping;

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

#[test]
fn no_allocation_per_message_after_warm_up() {
    let _profiler = dhat::Profiler::builder().testing().build();
    let meta = [MetaValue::Int64(1), MetaValue::Binary(b"key-1")];
    for (rel, envelope) in [
        ("market_feed_v2.xml", Envelope::U16_DEFAULT),
        ("nested_groups_vardata.xml", Envelope::Single),
        ("sbe-tool/example-schema.xml", Envelope::Single),
        ("types_showcase.xml", Envelope::Single),
    ] {
        let ir = Arc::new(load(rel));
        let enc = SbeEncoder::new(ir.clone());
        let plan = Arc::new(
            SbePlan::compile_strict(
                &ir,
                &SbeMapping {
                    envelope,
                    ..mapping()
                },
            )
            .expect("plan"),
        );
        let mut rng = Rng(11);
        let ids: Vec<u16> = ir.messages.keys().copied().collect();
        let values: Vec<Vec<u8>> = (0..512)
            .map(|i| {
                let t = ids[i % ids.len()];
                let mut out = Vec::new();
                enc.encode_envelope(envelope, &[(t, gen_message(&ir, t, &mut rng))], &mut out)
                    .expect("encode");
                out
            })
            .collect();
        let mut dec = SbeColumnar::new(plan, 512);
        // Warm-up batch, then the same rows again: the capacities kept by `finish` suffice.
        for round in 0..2 {
            let before = dhat::HeapStats::get();
            for v in &values {
                dec.push(&meta, v).expect("push");
            }
            let after = dhat::HeapStats::get();
            eprintln!(
                "{rel} round {round}: {} allocations for {} values",
                after.total_blocks - before.total_blocks,
                values.len()
            );
            if round == 1 {
                assert_eq!(
                    after.total_blocks - before.total_blocks,
                    0,
                    "{rel}: allocations while decoding {} messages",
                    values.len()
                );
            }
            dec.finish_all().expect("finish");
        }
    }
}
