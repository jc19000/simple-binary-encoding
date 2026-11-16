//! Quick structural fuzz of the columnar decoder: mutated valid messages and random
//! bytes, single and enveloped, on the whole corpus.
//! - no panic;
//! - a rejected value leaves no trace: the batches equal those of a decoder fed only the
//!   accepted values;
//! - the bytes held grow at most by `max_row_bytes_per_value` plus the input per
//!   push (bounded memory).
//!
//! `SBE_FUZZ_ITERS` sets the iterations per schema (default 1 500); `SBE_FUZZ_SEED` the seed.
//! Long runs: `SBE_FUZZ_ITERS=200000 cargo test --release -p sbe-arrow --test fuzz`.

mod support;
mod writer;

use std::sync::Arc;

use proptest::prelude::*;
use sbe_arrow::{
    DecodeLimits, EncodeOptions, Envelope, SbeColumnar, SbeEncoder, SbeIr, SbeMapping, SbePlan,
};
use support::Rng;
use support::*;
use writer::{mapping, meta};

const LIMITS: DecodeLimits = DecodeLimits {
    max_entries_per_value: 4_096,
    max_row_bytes_per_value: 1 << 20,
};

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn mutate(rng: &mut Rng, v: &mut Vec<u8>) {
    for _ in 0..1 + rng.below(4) {
        let len = v.len() as u64;
        match rng.below(7) {
            0 if len > 0 => {
                let i = rng.below(len) as usize;
                v[i] ^= 1 << rng.below(8);
            }
            1 if len > 0 => {
                let i = rng.below(len) as usize;
                v[i] = [0, 0xFF, 0x7F, 0x80, rng.next() as u8][rng.below(5) as usize];
            }
            2 => v.truncate(rng.below(len + 1) as usize),
            3 => {
                let i = rng.below(len + 1) as usize;
                let n = 1 + rng.below(8) as usize;
                let junk: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
                v.splice(i..i, junk);
            }
            4 if len >= 2 => {
                // A plausible size or count: small, near a boundary, or huge.
                let i = rng.below(len - 1) as usize;
                let x: u16 = [0, 1, 2, 150, 255, 256, 0x7FFF, 0xFFFF][rng.below(8) as usize];
                v[i..i + 2].copy_from_slice(&x.to_le_bytes());
            }
            5 if len > 0 => {
                let from = rng.below(len) as usize;
                let to = (from + 1 + rng.below(16) as usize).min(v.len());
                let dup = v[from..to].to_vec();
                v.extend_from_slice(&dup);
            }
            _ => {
                let n = rng.below(64) as usize;
                *v = (0..n).map(|_| rng.next() as u8).collect();
            }
        }
    }
}

fn fuzz_schema(
    rel: &str,
    ir: &Arc<SbeIr>,
    envelope: Envelope,
    seed: u64,
    iters: u64,
) -> (u64, u64) {
    let enc = SbeEncoder::new(ir.clone());
    let plan = Arc::new(
        SbePlan::compile_strict(
            ir,
            &SbeMapping {
                envelope,
                ..mapping()
            },
        )
        .expect("plan"),
    );
    let mut dec = SbeColumnar::with_limits(plan.clone(), 8, LIMITS);
    let mut reference = SbeColumnar::with_limits(plan, 8, LIMITS);
    let ids: Vec<u16> = ir.messages.keys().copied().collect();
    let mut rng = Rng(seed);
    let (mut ok, mut rejected) = (0, 0);
    for i in 0..iters {
        let mut value = Vec::new();
        let n = if envelope.is_multi() {
            1 + rng.below(3)
        } else {
            1
        };
        let mut msgs = Vec::new();
        for _ in 0..n {
            let t = ids[rng.below(ids.len() as u64) as usize];
            let since = ir.messages[&t].since_version;
            let acting = since + rng.below(u64::from(ir.version - since) + 1) as u16;
            let opts = EncodeOptions {
                acting_version: Some(acting),
                ..EncodeOptions::default()
            };
            let mut m = Vec::new();
            enc.encode_with(t, &gen_message(ir, t, &mut rng), &opts, &mut m)
                .expect("encode");
            msgs.push(m);
        }
        for m in &msgs {
            envelope
                .write_frame(&mut value, m, ir.header_layout.size)
                .expect("frame");
        }
        if rng.chance(85) {
            mutate(&mut rng, &mut value);
        }
        let before = dec.buffered_bytes();
        let offset = i as i64;
        match dec.push(&meta(offset), &value) {
            Ok(_) => {
                ok += 1;
                reference
                    .push(&meta(offset), &value)
                    .expect("accepted twice");
                let grown = dec.buffered_bytes() - before;
                // Per buffer, whatever the number of messages.
                let bound = LIMITS.max_row_bytes_per_value as usize + value.len() + 256;
                assert!(
                    grown <= bound,
                    "{rel}: grew {grown} > {bound} (seed {seed}, iteration {i})"
                );
            }
            Err(e) => {
                let r = e.reject().expect("only final rejects here");
                rejected += 1;
                assert_eq!(
                    dec.buffered_bytes(),
                    before,
                    "{rel}: reject left bytes behind"
                );
                assert!(!r.kind().is_empty() && r.position <= value.len().max(1));
            }
        }
        if i % 512 == 511 || i + 1 == iters {
            let a = dec.finish_all().expect("finish");
            let b = reference.finish_all().expect("finish");
            assert_eq!(
                a, b,
                "{rel}: rollback differs from the accepted-only decoding (seed {seed})"
            );
        }
    }
    (ok, rejected)
}

#[test]
fn mutated_corpus_messages_never_panic() {
    let iters = env_u64("SBE_FUZZ_ITERS", 1_500);
    let seed = env_u64("SBE_FUZZ_SEED", 0x5BE_F022);
    let (mut ok, mut rejected) = (0, 0);
    for (k, rel) in CORPUS.iter().enumerate() {
        let ir = Arc::new(load(rel));
        for envelope in [Envelope::Single, Envelope::U16_DEFAULT] {
            let (a, r) = fuzz_schema(rel, &ir, envelope, seed ^ (k as u64) << 8, iters);
            ok += a;
            rejected += r;
        }
    }
    eprintln!("fuzz: {ok} accepted, {rejected} rejected");
    assert!(ok > 0 && rejected > 0);
}

proptest! {
    /// Arbitrary bytes, any schema of the corpus: an outcome, never a panic.
    #[test]
    fn arbitrary_bytes_never_panic(k in 0..CORPUS.len(), multi in any::<bool>(), bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
        let ir = load(CORPUS[k]);
        let envelope = if multi { Envelope::U16_DEFAULT } else { Envelope::Single };
        let plan = Arc::new(SbePlan::compile_strict(&ir, &SbeMapping { envelope, ..mapping() }).expect("plan"));
        let mut dec = SbeColumnar::with_limits(plan, 4, LIMITS);
        let before = dec.buffered_bytes();
        if dec.push(&meta(0), &bytes).is_err() {
            prop_assert_eq!(dec.buffered_bytes(), before);
        }
        dec.finish_all().expect("finish");
    }
}
