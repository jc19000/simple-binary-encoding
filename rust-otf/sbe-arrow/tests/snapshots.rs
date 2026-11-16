//! IR → plan → Arrow schema snapshots of the corpus. Regenerate them with
//! `SBE_ARROW_BLESS=1 cargo test -p sbe-arrow --test snapshots`.

mod support;

use std::fmt::Write as _;
use std::path::Path;

use arrow_schema::{DataType, Field};
use sbe_arrow::plan::{BlockPlan, Conv, OpPresence};
use sbe_arrow::{Envelope, SbeIr, SbeMapping, SbePlan};
use support::*;

/// (file, template count, mapping)
fn corpus() -> Vec<(&'static str, usize, SbeMapping)> {
    let multi = SbeMapping {
        envelope: Envelope::U16_DEFAULT,
        ..SbeMapping::default()
    };
    vec![
        ("sbe-tool/example-schema.xml", 1, SbeMapping::default()),
        (
            "sbe-tool/example-extension-schema.xml",
            1,
            SbeMapping::default(),
        ),
        (
            "sbe-tool/example-extension-schema-custom-header.xml",
            1,
            SbeMapping::default(),
        ),
        (
            "sbe-tool/example-bigendian-test-schema.xml",
            1,
            SbeMapping::default(),
        ),
        ("market_feed_v1.xml", 6, multi.clone()),
        ("market_feed_v2.xml", 6, multi),
        ("nested_groups_vardata.xml", 1, SbeMapping::default()),
        ("types_showcase.xml", 3, SbeMapping::default()),
        ("custom_header_bigendian.xml", 2, SbeMapping::default()),
    ]
}

#[test]
fn corpus_loads_and_matches_snapshots() {
    let bless = std::env::var_os("SBE_ARROW_BLESS").is_some();
    let mut failures = Vec::new();
    for (rel, templates, mapping) in corpus() {
        let ir = load(rel);
        assert_eq!(ir.messages.len(), templates, "{rel}");
        let plan = SbePlan::compile(&ir, &mapping).unwrap_or_else(|e| panic!("{rel}: {e}"));
        let got = render(&ir, &plan);
        let snap = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("snapshots")
            .join(
                Path::new(rel)
                    .with_extension("txt")
                    .file_name()
                    .expect("name"),
            );
        if bless {
            std::fs::write(&snap, &got).expect("write snapshot");
            continue;
        }
        let want = std::fs::read_to_string(&snap).unwrap_or_default();
        if want != got {
            failures.push(format!(
                "{} differs (SBE_ARROW_BLESS=1 to regenerate):\n{got}",
                snap.display()
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn render(ir: &SbeIr, plan: &SbePlan) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "schema id={} version={} package={:?} byteOrder={:?} headerType={} header={:?}",
        ir.id, ir.version, ir.package, ir.byte_order, ir.header_type, plan.header
    );
    let _ = writeln!(s, "envelope={:?}", plan.envelope);
    for t in plan.templates.values() {
        let _ = writeln!(
            s,
            "\ntemplate {} {} since={} first_sbe_column={}",
            t.id, t.name, t.since_version, t.first_sbe_column
        );
        let _ = writeln!(s, "  arrow:");
        for f in t.schema.fields() {
            field(&mut s, f, 4);
        }
        let _ = writeln!(s, "  plan:");
        block(&mut s, &t.root, 4);
    }
    s
}

fn field(s: &mut String, f: &Field, indent: usize) {
    let null = if f.is_nullable() { "" } else { " not null" };
    let pad = " ".repeat(indent);
    match f.data_type() {
        DataType::Struct(children) => {
            let _ = writeln!(s, "{pad}{}: struct{null}", f.name());
            for c in children {
                field(s, c, indent + 2);
            }
        }
        DataType::List(item) => {
            let inull = if item.is_nullable() { "" } else { " not null" };
            match item.data_type() {
                DataType::Struct(children) => {
                    let _ = writeln!(
                        s,
                        "{pad}{}: list<{}: struct{inull}>{null}",
                        f.name(),
                        item.name()
                    );
                    for c in children {
                        field(s, c, indent + 2);
                    }
                }
                dt => {
                    let _ = writeln!(
                        s,
                        "{pad}{}: list<{}: {}{inull}>{null}",
                        f.name(),
                        item.name(),
                        dt
                    );
                }
            }
        }
        dt => {
            let _ = writeln!(s, "{pad}{}: {dt}{null}", f.name());
        }
    }
}

fn block(s: &mut String, b: &BlockPlan, indent: usize) {
    let pad = " ".repeat(indent);
    let _ = writeln!(
        s,
        "{pad}block_length={} leaves={} structs={:?}",
        b.block_length, b.leaf_count, b.structs
    );
    for op in &b.ops {
        let conv = match &op.conv {
            Conv::Enum(t) => format!(
                "Enum{:?}",
                t.values
                    .iter()
                    .map(|(r, n)| format!("{r}={n}"))
                    .collect::<Vec<_>>()
            ),
            c => format!("{c:?}"),
        };
        let presence = match &op.presence {
            OpPresence::Required => "required".to_owned(),
            p => format!("{p:?}"),
        };
        let _ = writeln!(
            s,
            "{pad}op col={} @{} {}x{} since={} gate_end={} nullable={} {presence} {conv}",
            op.column, op.offset, op.prim, op.len, op.since_version, op.gate_end, op.nullable
        );
    }
    for g in &b.groups {
        let _ = writeln!(
            s,
            "{pad}group {} since={} nullable={} dim={:?}",
            g.name, g.since_version, g.nullable, g.dim
        );
        block(s, &g.block, indent + 2);
    }
    for v in &b.var_data {
        let _ = writeln!(s, "{pad}var {v:?}");
    }
}
