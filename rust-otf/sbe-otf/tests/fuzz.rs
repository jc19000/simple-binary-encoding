//! Quick structural fuzz of the on-the-fly decoder: mutated valid messages and random bytes,
//! single and enveloped, on the whole corpus. No panic; every error has a stable kind and a
//! position inside the buffer; accepted messages yield exactly one `begin_message` and one
//! `end_message`.
//!
//! `SBE_FUZZ_ITERS` sets the iterations per schema (default 1 500); `SBE_FUZZ_SEED` the seed.
//! Long runs: `SBE_FUZZ_ITERS=200000 cargo test --release -p sbe-otf --test fuzz`.

mod support;

use std::sync::Arc;

use sbe_otf::ir::MessageIr;
use sbe_otf::{Envelope, MessageHeader, OtfDecoder, OtfLimits, OtfVisitor, SbeEncoder};
use support::*;

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[derive(Default)]
struct Count {
    begun: u32,
    ended: u32,
}

impl<'a> OtfVisitor<'a> for Count {
    fn begin_message(&mut self, _m: &'a MessageIr, _h: &MessageHeader) {
        self.begun += 1;
    }
    fn end_message(&mut self, _m: &'a MessageIr, _h: &MessageHeader) {
        self.ended += 1;
    }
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

#[test]
fn mutated_corpus_messages_never_panic() {
    let iters = env_u64("SBE_FUZZ_ITERS", 1_500);
    let seed = env_u64("SBE_FUZZ_SEED", 0x5BE0_F00D);
    for rel in CORPUS {
        let ir = Arc::new(load(rel));
        let enc = SbeEncoder::new(ir.clone());
        let dec = OtfDecoder::new(ir.clone()).with_limits(OtfLimits {
            max_group_entries: 4_096,
        });
        let ids: Vec<u16> = ir.messages.keys().copied().collect();
        let mut rng = Rng(seed ^ rel.len() as u64);
        let (mut ok, mut err) = (0u64, 0u64);
        for i in 0..iters {
            let envelope = if i % 2 == 0 {
                Envelope::Single
            } else {
                Envelope::U16_DEFAULT
            };
            let n = if envelope.is_multi() {
                1 + rng.below(3) as usize
            } else {
                1
            };
            let msgs: Vec<_> = (0..n)
                .map(|_| {
                    let t = ids[rng.below(ids.len() as u64) as usize];
                    (t, gen_message(&ir, t, &mut rng))
                })
                .collect();
            let mut value = Vec::new();
            enc.encode_envelope(envelope, &msgs, &mut value)
                .expect("encode");
            if rng.chance(90) {
                mutate(&mut rng, &mut value);
            }
            let mut count = Count::default();
            match dec.decode_envelope(envelope, &value, &mut count) {
                Ok(m) => {
                    assert_eq!((count.begun, count.ended), (m, m), "{rel} iter {i}");
                    ok += 1;
                }
                Err(e) => {
                    assert!(!e.error.kind().is_empty());
                    assert!(e.message_offset <= value.len(), "{rel} iter {i}: {e}");
                    let at = e.error.at().unwrap_or(0);
                    assert!(e.message_offset + at <= value.len(), "{rel} iter {i}: {e}");
                    err += 1;
                }
            }
        }
        eprintln!("{rel}: {ok} accepted, {err} rejected");
        assert!(err > 0, "{rel}: the mutations never hit");
    }
}
