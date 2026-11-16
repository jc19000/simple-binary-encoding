//! On-the-fly decoder against the IR-driven encoder: random messages of every template of the
//! corpus, at every acting version and one newer version with padded blocks, decoded into
//! canonical JSON and compared with the JSON expected from the encoder input.

mod support;

use std::sync::Arc;

use proptest::prelude::*;
use sbe_otf::{EncodeOptions, Envelope, OtfDecoder, SbeEncoder, SbeIr, SbeValue};
use support::*;

/// Every version from the template's, plus one newer than the schema when the header can
/// carry it.
fn versions(ir: &SbeIr, template: u16) -> Vec<u16> {
    let since = ir.messages[&template].since_version;
    let mut v: Vec<u16> = (since..=ir.version).collect();
    let newer = u64::from(ir.version) + 1;
    if newer <= ir.header_layout.version.primitive.mask() >> 1 {
        v.push(newer as u16);
    }
    v
}

fn round_trip_one(rel: &str, ir: &Arc<SbeIr>, seed: u64) {
    let enc = SbeEncoder::new(ir.clone());
    let dec = OtfDecoder::new(ir.clone());
    let mut rng = Rng(seed);
    for &template in ir.messages.keys() {
        for acting in versions(ir, template) {
            let v = gen_message(ir, template, &mut rng);
            let newer = acting > ir.version;
            let opts = EncodeOptions {
                acting_version: Some(acting),
                extra_root_bytes: if newer { 3 } else { 0 },
                extra_group_bytes: if newer { 2 } else { 0 },
            };
            let mut bytes = Vec::new();
            enc.encode_with(template, &v, &opts, &mut bytes)
                .unwrap_or_else(|e| panic!("{rel} {template} v{acting}: encode {e:?}"));
            let mut json = OtfJson::default();
            dec.decode(&bytes, &mut json)
                .unwrap_or_else(|e| panic!("{rel} {template} v{acting} seed {seed}: {e}\n{v:?}"));
            let want = expect_row(ir, template, &v, acting, header_block_length(ir, &bytes));
            assert_eq!(
                json.rows,
                [want],
                "{rel} template {template} acting {acting} seed {seed}\n{v:?}"
            );
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn corpus_round_trips_at_every_version(seed in any::<u64>()) {
        for rel in CORPUS {
            let ir = Arc::new(load(rel));
            round_trip_one(rel, &ir, seed);
        }
    }

    /// Multi-message envelopes: 1 to 5 messages per buffer, in order.
    #[test]
    fn envelopes_round_trip(seed in any::<u64>()) {
        let ir = Arc::new(load("market_feed_v2.xml"));
        let enc = SbeEncoder::new(ir.clone());
        let dec = OtfDecoder::new(ir.clone());
        let mut rng = Rng(seed);
        let ids: Vec<u16> = ir.messages.keys().copied().collect();
        let n = 1 + rng.below(5) as usize;
        let msgs: Vec<(u16, SbeValue)> = (0..n)
            .map(|_| {
                let t = ids[rng.below(ids.len() as u64) as usize];
                (t, gen_message(&ir, t, &mut rng))
            })
            .collect();
        let mut value = Vec::new();
        enc.encode_envelope(Envelope::U16_DEFAULT, &msgs, &mut value).expect("encode");
        let mut json = OtfJson::default();
        prop_assert_eq!(dec.decode_envelope(Envelope::U16_DEFAULT, &value, &mut json), Ok(n as u32));
        let want: Vec<_> = msgs
            .iter()
            .map(|(t, v)| {
                let mut one = Vec::new();
                enc.encode(*t, v, &mut one).expect("encode");
                expect_row(&ir, *t, v, ir.version, header_block_length(&ir, &one))
            })
            .collect();
        prop_assert_eq!(json.rows, want);
    }
}
