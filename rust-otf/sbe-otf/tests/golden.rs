//! Independent oracle: fixtures produced by sbe-tool's Java `OtfMessageDecoder` (see
//! `golden/README.md`), compared with the rows of the on-the-fly decoder.

mod support;

use std::sync::Arc;

use sbe_otf::OtfDecoder;
use serde_json::Value;
use support::*;

fn check_fixture(name: &str, fixture: &Value) -> Result<usize, String> {
    let (ir, envelope, messages) = golden_parts(name, fixture)?;
    let dec = OtfDecoder::new(Arc::new(ir));
    let mut rows = 0;
    for (label, bytes, want) in messages {
        let mut json = OtfJson::default();
        dec.decode_envelope(envelope, &bytes, &mut json)
            .map_err(|e| format!("{label}: rejected: {e}"))?;
        if json.rows.len() != want.len() {
            return Err(format!(
                "{label}: {} messages decoded, {} expected",
                json.rows.len(),
                want.len()
            ));
        }
        for (j, (w, g)) in want.iter().zip(&json.rows).enumerate() {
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

#[test]
fn harness_self_check() {
    let fixture = hand_fixture();
    assert_eq!(check_fixture("self", &fixture), Ok(1));
    let mut wrong = fixture.clone();
    wrong["messages"][0]["rows"][0]["count"] = (-3).into();
    let e = check_fixture("self", &wrong).expect_err("mismatch detected");
    assert!(e.contains(".count"), "{e}");
}
