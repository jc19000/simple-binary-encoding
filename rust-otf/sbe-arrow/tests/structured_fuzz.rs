//! Structure-aware fuzz of the columnar decoder, with its own generator (the
//! hand-made writer of `writer`, not the crate encoder) and its own mutators aimed at
//! what the writer marks: envelope prefixes and frames, header fields, group dimensions and
//! data lengths.
//!
//! Invariants on every value:
//! - no panic; an unmutated value is accepted with one row per message;
//! - accepted: rows and `messages` grow by exactly the returned count;
//! - rejected: a stable kind, positions inside the value, the decoder state unchanged
//!   (rows, bytes, counters except `rejected`);
//! - periodically, the batches equal those of a decoder fed only the accepted values.
//!
//! `SBE_FUZZ_SECS` runs for that many seconds (otherwise `SBE_FUZZ_ITERS` iterations, default
//! 3 000); `SBE_FUZZ_SEED` sets the seed. Long run:
//! `SBE_FUZZ_SECS=600 cargo test --release -p sbe-arrow --test structured_fuzz -- --nocapture`.

mod support;
mod writer;

use std::sync::Arc;
use std::time::{Duration, Instant};

use sbe_arrow::{DecodeLimits, Envelope, PushError, SbeColumnar, SbeMapping, SbePlan};
use support::Rng;
use writer::*;

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

const LIMITS: DecodeLimits = DecodeLimits {
    max_entries_per_value: 2_048,
    max_row_bytes_per_value: 1 << 20,
};

/// A value under construction: bytes plus the marks of every message, in value offsets.
struct Value {
    b: Vec<u8>,
    marks: Vec<Mark>,
    /// Start of each frame (its prefix for an envelope).
    frames: Vec<usize>,
}

fn bytes(rng: &mut Rng, max: u64) -> Vec<u8> {
    (0..rng.below(max + 1)).map(|_| rng.next() as u8).collect()
}

fn text(rng: &mut Rng, max: u64) -> Vec<u8> {
    (0..rng.below(max + 1))
        .map(|_| b'a' + rng.below(26) as u8)
        .collect()
}

fn feed_msg(rng: &mut Rng, max_version: u16) -> W {
    let mut w = W::le();
    let v = rng.below(u64::from(max_version) + 1) as u16;
    match rng.below(6) {
        0 => feed_heartbeat(&mut w, v, rng.next()),
        1 => {
            let t = Trade {
                send: rng.next(),
                instr: rng.next() as u32,
                trade_id: rng.next(),
                price: rng.next() as i64,
                qty: rng.next(),
                aggressor: rng.below(4) as u8,
                flags: rng.next() as u16,
                venue: *b"XPAR",
                price_scale: rng.next() as i8,
                features: rng.next(),
            };
            feed_trade(&mut w, v, None, 0, &t);
        }
        2 => {
            let lv: Vec<Level> = (0..rng.below(6))
                .map(|i| Level {
                    kind: b"NCD"[rng.below(3) as usize],
                    side: 1 + rng.below(2) as u8,
                    level: i as u8,
                    price: rng.next() as i64,
                    qty: rng.next(),
                    order_count: rng.next() as u32,
                })
                .collect();
            feed_book(&mut w, v, None, None, 0, (1, 2, 3, 1, 4), &lv);
        }
        3 => {
            let legs: Vec<_> = (0..rng.below(4))
                .map(|_| (rng.next() as u32, rng.next() as i32, 1))
                .collect();
            feed_status(&mut w, v, (1, 2, 1, &text(rng, 12)), b'Y', &legs);
        }
        4 => feed_statistics(&mut w, v.max(3), rng.next()),
        _ => {
            let e: Vec<_> = (0..rng.below(5))
                .map(|_| (1, rng.next() as i64, rng.next()))
                .collect();
            let s: Vec<_> = (0..rng.below(3))
                .map(|_| (rng.next() as u32, rng.next() as u16))
                .collect();
            feed_snapshot(&mut w, v, &e, &s);
        }
    }
    w
}

fn be_msg(rng: &mut Rng) -> W {
    let mut w = W::be();
    let v = rng.below(3) as u8;
    if rng.chance(20) {
        be_ping(&mut w, v, rng.next() as u32);
        return w;
    }
    let labels: Vec<Vec<u8>> = (0..rng.below(4)).map(|_| text(rng, 20)).collect();
    let items: Vec<(i32, &[u8])> = labels
        .iter()
        .map(|l| (rng.next() as i32, l.as_slice()))
        .collect();
    be_report(
        &mut w,
        v,
        [0, 500, 7][rng.below(3) as usize],
        rng.next() as i64,
        rng.next() as u32,
        &items,
        &text(rng, 30),
    );
    w
}

fn basket_msg(rng: &mut Rng) -> W {
    let mut w = W::le();
    let orders = (0..rng.below(4))
        .map(|_| Order {
            order_id: rng.next(),
            qty: rng.next() as i32,
            fills: (0..rng.below(3))
                .map(|_| (rng.next() as i32, 0.5, text(rng, 6)))
                .collect(),
            tags: (0..rng.below(3)).map(|_| rng.next() as u16).collect(),
            client_ref: text(rng, 10),
            payload: bytes(rng, 20),
        })
        .collect();
    let b = Basket {
        basket_id: rng.next(),
        created: rng.next() as i64,
        orders,
        notes: (0..rng.below(3))
            .map(|_| (rng.next() as u8, text(rng, 30)))
            .collect(),
        owner: text(rng, 8),
        signature: bytes(rng, 16),
        comment: text(rng, 40),
    };
    basket(&mut w, rng.below(2) as u16, rng.next() as u8, &b);
    w
}

fn build(rng: &mut Rng, multi: bool, make: &dyn Fn(&mut Rng) -> W) -> Value {
    let mut v = Value {
        b: Vec::new(),
        marks: Vec::new(),
        frames: Vec::new(),
    };
    let n = if multi { 1 + rng.below(4) } else { 1 };
    for _ in 0..n {
        let w = make(rng);
        v.frames.push(v.b.len());
        let base = v.b.len() + if multi { 2 } else { 0 };
        if multi {
            frame_u16le(&mut v.b, &w.b);
        } else {
            v.b.extend_from_slice(&w.b);
        }
        v.marks.extend(w.marks.iter().map(|m| Mark {
            at: m.at + base,
            ..*m
        }));
    }
    v
}

fn put(v: &mut [u8], at: usize, size: usize, x: u64, be: bool) {
    let Some(dst) = v.get_mut(at..at + size) else {
        return;
    };
    if be {
        dst.copy_from_slice(&x.to_be_bytes()[8 - size..]);
    } else {
        dst.copy_from_slice(&x.to_le_bytes()[..size]);
    }
}

fn get(v: &[u8], at: usize, size: usize, be: bool) -> u64 {
    let Some(src) = v.get(at..at + size) else {
        return 0;
    };
    let mut a = [0u8; 8];
    if be {
        a[8 - size..].copy_from_slice(src);
        u64::from_be_bytes(a)
    } else {
        a[..size].copy_from_slice(src);
        u64::from_le_bytes(a)
    }
}

/// One structure-aware mutation.
fn mutate(rng: &mut Rng, v: &mut Value, multi: bool, be: bool) {
    let interesting = |rng: &mut Rng, cur: u64, size: usize| -> u64 {
        let max = if size == 8 {
            u64::MAX
        } else {
            (1u64 << (size * 8)) - 1
        };
        match rng.below(9) {
            0 => 0,
            1 => 1,
            2 => max,
            3 => max / 2 + 1,
            4 => cur.wrapping_add(1) & max,
            5 => cur.wrapping_sub(1) & max,
            6 => cur.wrapping_mul(2) & max,
            7 => [7, 8, 9, 150, 255, 256, 2048, 2049][rng.below(8) as usize] & max,
            _ => rng.next() & max,
        }
    };
    match rng.below(10) {
        // Header, dimension and data length fields.
        0..=4 if !v.marks.is_empty() => {
            let want = match rng.below(3) {
                0 => [
                    K::HdrBlockLength,
                    K::HdrTemplate,
                    K::HdrSchema,
                    K::HdrVersion,
                ][rng.below(4) as usize],
                1 => [K::DimBlockLength, K::DimCount][rng.below(2) as usize],
                _ => K::VarLength,
            };
            let cands: Vec<Mark> = v.marks.iter().filter(|m| m.kind == want).copied().collect();
            let m = if cands.is_empty() {
                v.marks[rng.below(v.marks.len() as u64) as usize]
            } else {
                cands[rng.below(cands.len() as u64) as usize]
            };
            let cur = get(&v.b, m.at, m.size, be);
            let x = if m.kind == K::HdrTemplate && rng.chance(50) {
                // Another known template: right header, wrong body.
                [1001, 1002, 1003, 1004, 1005, 1006, 1, 2][rng.below(8) as usize]
            } else {
                interesting(rng, cur, m.size)
            };
            put(&mut v.b, m.at, m.size, x, be);
        }
        // Envelope prefixes.
        5 if multi && !v.frames.is_empty() => {
            let f = v.frames[rng.below(v.frames.len() as u64) as usize];
            let cur = get(&v.b, f, 2, false);
            let x = match rng.below(5) {
                0 => 7,
                1 => 8,
                2 => 0xFFFF,
                3 => cur + 1,
                _ => cur.saturating_sub(1),
            };
            put(&mut v.b, f, 2, x, false);
        }
        // Frame-level edits: drop, duplicate, swap, cut at or near a frame boundary.
        6 if !v.frames.is_empty() => {
            let i = rng.below(v.frames.len() as u64) as usize;
            let start = v.frames[i];
            let end = v.frames.get(i + 1).copied().unwrap_or(v.b.len());
            match rng.below(4) {
                0 => {
                    v.b.drain(start..end);
                }
                1 => {
                    let dup = v.b[start..end].to_vec();
                    v.b.extend_from_slice(&dup);
                }
                2 if i + 1 < v.frames.len() => {
                    let a = v.b[start..end].to_vec();
                    let end2 = v.frames.get(i + 2).copied().unwrap_or(v.b.len());
                    let b = v.b[end..end2].to_vec();
                    v.b.splice(start..end2, b.into_iter().chain(a));
                }
                _ => {
                    let cut = (end as i64 + rng.below(5) as i64 - 2).clamp(0, v.b.len() as i64);
                    v.b.truncate(cut as usize);
                }
            }
            v.marks.clear();
            v.frames.clear();
        }
        // Raw byte edits.
        7 if !v.b.is_empty() => {
            let i = rng.below(v.b.len() as u64) as usize;
            v.b[i] ^= 1 << rng.below(8);
        }
        8 => {
            let i = rng.below(v.b.len() as u64 + 1) as usize;
            let junk: Vec<u8> = (0..1 + rng.below(4)).map(|_| rng.next() as u8).collect();
            v.b.splice(i..i, junk);
            v.marks.clear();
            v.frames.clear();
        }
        _ => {
            let n = rng.below(v.b.len() as u64 + 1) as usize;
            v.b.truncate(n);
            v.marks.retain(|m| m.at + m.size <= n);
            v.frames.retain(|&f| f + 2 <= n);
        }
    }
}

struct Target {
    name: &'static str,
    schema: &'static str,
    multi: bool,
    be: bool,
    make: Box<dyn Fn(&mut Rng) -> W>,
    /// Lowered per-batch column cap (`set_max_column_bytes`): exercises `Full` / `too_large`.
    cap: Option<usize>,
}

fn targets() -> Vec<Target> {
    vec![
        Target {
            name: "feed v1 schema, producers v0..v7, u16le",
            schema: "market_feed_v1.xml",
            multi: true,
            be: false,
            make: Box::new(|r| feed_msg(r, 7)),
            cap: None,
        },
        Target {
            name: "feed v2 schema, producers v0..v7, u16le",
            schema: "market_feed_v2.xml",
            multi: true,
            be: false,
            make: Box::new(|r| feed_msg(r, 7)),
            cap: None,
        },
        Target {
            name: "feed v2 schema, single",
            schema: "market_feed_v2.xml",
            multi: false,
            be: false,
            make: Box::new(|r| feed_msg(r, 7)),
            cap: None,
        },
        Target {
            name: "big-endian custom header",
            schema: "custom_header_bigendian.xml",
            multi: false,
            be: true,
            make: Box::new(be_msg),
            cap: None,
        },
        Target {
            name: "nested groups and data, u16le",
            schema: "nested_groups_vardata.xml",
            multi: true,
            be: false,
            make: Box::new(basket_msg),
            cap: None,
        },
        Target {
            name: "feed v2 schema, u16le, column cap 60",
            schema: "market_feed_v2.xml",
            multi: true,
            be: false,
            make: Box::new(|r| feed_msg(r, 7)),
            cap: Some(60),
        },
        Target {
            name: "nested groups and data, u16le, column cap 60",
            schema: "nested_groups_vardata.xml",
            multi: true,
            be: false,
            make: Box::new(basket_msg),
            cap: Some(60),
        },
        Target {
            name: "big-endian custom header, column cap 24",
            schema: "custom_header_bigendian.xml",
            multi: false,
            be: true,
            make: Box::new(be_msg),
            cap: Some(24),
        },
    ]
}

fn run(
    t: &Target,
    seed: u64,
    budget: Budget,
) -> (u64, u64, std::collections::BTreeMap<&'static str, u64>) {
    let envelope = if t.multi {
        Envelope::U16_DEFAULT
    } else {
        Envelope::Single
    };
    let plan = Arc::new(
        SbePlan::compile_strict(
            &ir_of(t.schema),
            &SbeMapping {
                envelope,
                ..mapping()
            },
        )
        .expect("plan"),
    );
    let mut dec = SbeColumnar::with_limits(plan.clone(), 16, LIMITS);
    let mut reference = SbeColumnar::with_limits(plan, 16, LIMITS);
    if let Some(cap) = t.cap {
        dec.set_max_column_bytes(cap);
        reference.set_max_column_bytes(cap);
    }
    let mut rng = Rng(seed);
    let (mut ok, mut rejected) = (0u64, 0u64);
    let mut kinds = std::collections::BTreeMap::new();
    let mut i = 0u64;
    while budget.more(i) {
        let mut v = build(&mut rng, t.multi, &*t.make);
        let frames = v.frames.len() as u32;
        let mutated = rng.chance(90);
        if mutated {
            for _ in 0..1 + rng.below(3) {
                mutate(&mut rng, &mut v, t.multi, t.be);
            }
        }
        let ctx = || format!("{} seed {seed:#x} iteration {i}", t.name);
        // Caller loop: on `Full`, `finish_all` then push again; at most two attempts,
        // `Full` only for a table that held rows, never twice.
        let mut attempt = 0;
        let (result, before) = loop {
            attempt += 1;
            let before = state(&dec);
            match dec.push(&meta(i as i64), &v.b) {
                Err(PushError::Full { template }) => {
                    assert!(t.cap.is_some(), "{}: Full without a lowered cap", ctx());
                    assert_eq!(attempt, 1, "{}: Full twice for one value", ctx());
                    assert!(
                        dec.rows(template) > 0,
                        "{}: Full on empty table {template}",
                        ctx()
                    );
                    assert_eq!(state(&dec), before, "{}: Full changed the decoder", ctx());
                    *kinds.entry("<full>").or_insert(0) += 1;
                    assert_eq!(
                        dec.finish_all().expect("arrow"),
                        reference.finish_all().expect("arrow"),
                        "{}: batches at Full",
                        ctx()
                    );
                }
                r => break (r, before),
            }
        };
        let rows_before: usize = before.rows.iter().map(|r| r.1).sum();
        match result {
            Ok(n) => {
                ok += 1;
                if !mutated {
                    assert_eq!(n, frames, "{}", ctx());
                }
                let after = state(&dec);
                let rows_after: usize = after.rows.iter().map(|r| r.1).sum();
                assert_eq!(rows_after - rows_before, n as usize, "{}", ctx());
                assert_eq!(
                    after.counters.messages - before.counters.messages,
                    u64::from(n),
                    "{}",
                    ctx()
                );
                reference
                    .push(&meta(i as i64), &v.b)
                    .unwrap_or_else(|e| panic!("{}: not deterministic: {e}", ctx()));
            }
            Err(e) => {
                // `Full` is handled above; `Internal` is a failure.
                let e = match e {
                    PushError::Reject(r) => r,
                    other => panic!("{}: {other}", ctx()),
                };
                if let sbe_arrow::SbeDecodeError::TooLarge { template } = e.error {
                    assert!(
                        t.cap.is_some(),
                        "{}: too_large without a lowered cap",
                        ctx()
                    );
                    assert_eq!(
                        dec.rows(template),
                        0,
                        "{}: too_large although table {template} had rows",
                        ctx()
                    );
                }
                assert!(
                    mutated || e.kind() == "too_large",
                    "{}: valid value rejected: {e} {:?}",
                    ctx(),
                    e.error
                );
                rejected += 1;
                *kinds.entry(e.kind()).or_insert(0) += 1;
                assert!(
                    STABLE_KINDS.contains(&e.kind()),
                    "{}: kind {}",
                    ctx(),
                    e.kind()
                );
                assert!(
                    e.message_offset <= e.position && e.position <= v.b.len(),
                    "{}: {e}",
                    ctx()
                );
                let after = state(&dec);
                assert_eq!(after.rows, before.rows, "{}: rows left", ctx());
                assert_eq!(after.bytes, before.bytes, "{}: bytes left", ctx());
                assert_eq!(
                    after.counters,
                    sbe_arrow::SbeCounters {
                        rejected: before.counters.rejected + 1,
                        ..before.counters
                    },
                    "{}",
                    ctx()
                );
            }
        }
        if i % 1024 == 1023 {
            assert_eq!(
                dec.finish_all().expect("arrow"),
                reference.finish_all().expect("arrow"),
                "{}: rollback differs from accepted-only decoding",
                ctx()
            );
        }
        i += 1;
    }
    assert_eq!(
        dec.finish_all().expect("arrow"),
        reference.finish_all().expect("arrow"),
        "{} seed {seed:#x}: final batches",
        t.name
    );
    (ok, rejected, kinds)
}

#[derive(Clone, Copy)]
enum Budget {
    Iters(u64),
    Until(Instant),
}

impl Budget {
    fn more(self, i: u64) -> bool {
        match self {
            Budget::Iters(n) => i < n,
            Budget::Until(t) => !i.is_multiple_of(256) || Instant::now() < t,
        }
    }
}

#[test]
fn structure_aware_fuzz() {
    let seed = env_u64("SBE_FUZZ_SEED").unwrap_or(0x5EED_F022);
    let ts = targets();
    let per_target = |k: usize| match env_u64("SBE_FUZZ_SECS") {
        Some(s) => {
            Budget::Until(Instant::now() + Duration::from_secs_f64(s as f64 / ts.len() as f64))
        }
        None => {
            let _ = k;
            Budget::Iters(env_u64("SBE_FUZZ_ITERS").unwrap_or(3_000))
        }
    };
    for (k, t) in ts.iter().enumerate() {
        let start = Instant::now();
        let (ok, rejected, kinds) = run(t, seed ^ (k as u64) << 32, per_target(k));
        eprintln!(
            "{}: {} values ({ok} accepted, {rejected} rejected) in {:.1?}; {kinds:?}",
            t.name,
            ok + rejected,
            start.elapsed()
        );
        assert!(ok > 0 && rejected > 0, "{}", t.name);
    }
}
