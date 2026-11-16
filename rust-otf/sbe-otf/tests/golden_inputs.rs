//! Writes the inputs of the golden fixture generator (`golden/GoldenGen.java`): random
//! messages of every template of the corpus at every acting version of its schema, encoded
//! by the IR-driven encoder, plus multi-message envelopes. See `golden/README.md`.
//!
//! `cargo test -p sbe-otf --test golden_inputs -- --ignored`

mod support;

use std::fmt::Write as _;
use std::sync::Arc;

use sbe_otf::{EncodeOptions, Envelope, SbeEncoder, SbeValue};
use support::*;

const SEED: u64 = 0x0060_1DE2;

fn file_name(rel: &str) -> String {
    rel.trim_start_matches("sbe-tool/")
        .trim_end_matches(".xml")
        .to_owned()
}

#[test]
#[ignore = "writes golden/inputs/; run on purpose, then regenerate the fixtures"]
fn write_golden_inputs() {
    let dir = workspace_dir().join("golden").join("inputs");
    std::fs::create_dir_all(&dir).expect("inputs dir");
    let mut rng = Rng(SEED);
    for rel in CORPUS {
        // sbe-tool's `OtfMessageDecoder` reads the members of a group dimension by position
        // (blockLength, then numInGroup): it cannot decode this schema's reordered dimension.
        if rel == "custom_header_bigendian.xml" {
            continue;
        }
        let ir = Arc::new(load(rel));
        let enc = SbeEncoder::new(ir.clone());
        let mut text = format!("schema {rel}\nenvelope single\n");
        for (&template, msg) in &ir.messages {
            for acting in msg.since_version..=ir.version {
                for k in 0..2 {
                    let v = gen_message(&ir, template, &mut rng);
                    let opts = EncodeOptions {
                        acting_version: Some(acting),
                        ..EncodeOptions::default()
                    };
                    let mut out = Vec::new();
                    enc.encode_with(template, &v, &opts, &mut out)
                        .expect("encode");
                    let _ = writeln!(text, "message {}-v{acting}-{k} {}", msg.name, hex(&out));
                }
            }
        }
        std::fs::write(dir.join(format!("{}.txt", file_name(rel))), text).expect("write");
    }
    // Multi-message envelopes.
    let rel = "market_feed_v2.xml";
    let ir = Arc::new(load(rel));
    let enc = SbeEncoder::new(ir.clone());
    let ids: Vec<u16> = ir.messages.keys().copied().collect();
    let mut text = format!("schema {rel}\nenvelope u16le\n");
    for k in 0..8 {
        let msgs: Vec<(u16, SbeValue)> = (0..1 + rng.below(4))
            .map(|_| {
                let t = ids[rng.below(ids.len() as u64) as usize];
                (t, gen_message(&ir, t, &mut rng))
            })
            .collect();
        let mut out = Vec::new();
        enc.encode_envelope(Envelope::U16_DEFAULT, &msgs, &mut out)
            .expect("encode");
        let _ = writeln!(text, "message envelope-{k} {}", hex(&out));
    }
    std::fs::write(dir.join("market_feed_v2-u16le.txt"), text).expect("write");
}
