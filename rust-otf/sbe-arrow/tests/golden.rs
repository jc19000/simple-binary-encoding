//! Independent oracle: fixtures produced by sbe-tool's Java `OtfMessageDecoder` (see
//! `golden/README.md`), compared with the rows of the columnar decoder.

mod support;

use std::sync::Arc;

use sbe_arrow::{SbeColumnar, SbeMapping, SbePlan};
use serde_json::Value;
use support::*;

/// Decodes every message of a fixture and compares; returns the number of rows checked.
fn check_fixture(name: &str, fixture: &Value) -> Result<usize, String> {
    let (ir, envelope, messages) = golden_parts(name, fixture)?;
    let plan = Arc::new(
        SbePlan::compile_strict(
            &ir,
            &SbeMapping {
                envelope,
                ..SbeMapping::default()
            },
        )
        .map_err(|e| format!("{name}: {e}"))?,
    );
    let mut rows = 0;
    for (label, bytes, want) in messages {
        let mut dec = SbeColumnar::new(plan.clone(), 4);
        let n = dec
            .push(&[], &bytes)
            .map_err(|r| format!("{label}: rejected: {r}"))?;
        if n as usize != want.len() {
            return Err(format!(
                "{label}: {n} messages decoded, {} expected",
                want.len()
            ));
        }
        // Rows of one buffer, back in envelope order.
        let mut got: Vec<(i32, Value)> = Vec::new();
        for (_, batch) in dec.finish_all().map_err(|e| e.to_string())? {
            let idx = batch.column_by_name("_sbe_envelope_index");
            for r in 0..batch.num_rows() {
                let k = idx.map_or(0, |c| cell(c.as_ref(), r).as_i64().unwrap_or(0) as i32);
                got.push((k, row_json(&batch, r)));
            }
        }
        got.sort_by_key(|(k, _)| *k);
        for (j, (w, (_, g))) in want.iter().zip(&got).enumerate() {
            json_matches(w, g, &format!("{label}[{j}]"))?;
        }
        rows += want.len();
    }
    Ok(rows)
}

#[test]
fn sbe_tool_golden_fixtures() {
    let mut failures = Vec::new();
    for (name, fixture) in golden_fixtures() {
        match check_fixture(&name, &fixture) {
            Ok(rows) => eprintln!("{name}: {rows} rows match"),
            Err(e) => failures.push(e),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The harness on a fixture written by hand (custom header, big-endian, u8 version), and a
/// wrong expectation detected.
#[test]
fn harness_self_check() {
    let fixture = hand_fixture();
    let ir = load("custom_header_bigendian.xml");
    let msg = &ir.messages[&2];
    let expected_keys = msg.block.fields.len() + msg.block.groups.len() + msg.block.data.len() + 3;
    assert_eq!(
        fixture["messages"][0]["rows"][0]
            .as_object()
            .map(|o| o.len()),
        Some(expected_keys)
    );
    assert_eq!(check_fixture("self", &fixture), Ok(1));
    let mut wrong = fixture.clone();
    wrong["messages"][0]["rows"][0]["count"] = (-3).into();
    let e = check_fixture("self", &wrong).expect_err("mismatch detected");
    assert!(e.contains(".count"), "{e}");
    assert!(
        json_matches(
            &serde_json::json!(35.9),
            &serde_json::json!(f64::from(35.9f32)),
            "f"
        )
        .is_ok()
    );
    assert!(json_matches(&serde_json::json!(35.9), &serde_json::json!(35.900001), "f").is_err());
}
