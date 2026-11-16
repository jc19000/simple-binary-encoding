//! Test support of the columnar decoder: the workspace support shared with `sbe-otf` (schema
//! loading, canonical JSON, expected rows, generators), plus the canonical JSON of decoded
//! Arrow rows.
#![allow(dead_code)]

#[path = "../../../sbe-otf/tests/support/mod.rs"]
mod common;

pub use common::*;

use arrow_array::cast::AsArray;
use arrow_array::types::{
    Decimal128Type, Float32Type, Float64Type, Int32Type, Int64Type, TimestampMicrosecondType,
};
use arrow_array::{Array, RecordBatch};
use arrow_schema::DataType;
use serde_json::{Map, Value};

/// `push` result expected to be a final reject.
pub trait ExpectReject {
    fn expect_reject(self, what: &str) -> sbe_arrow::SbeReject;
}

impl ExpectReject for Result<u32, sbe_arrow::PushError> {
    fn expect_reject(self, what: &str) -> sbe_arrow::SbeReject {
        match self {
            Err(sbe_arrow::PushError::Reject(r)) => r,
            other => panic!("{what}: expected a reject, got {other:?}"),
        }
    }
}

/// Canonical JSON of one cell.
pub fn cell(a: &dyn Array, i: usize) -> Value {
    if a.is_null(i) {
        return Value::Null;
    }
    match a.data_type() {
        DataType::Int32 => a.as_primitive::<Int32Type>().value(i).into(),
        DataType::Int64 => a.as_primitive::<Int64Type>().value(i).into(),
        DataType::Timestamp(..) => a.as_primitive::<TimestampMicrosecondType>().value(i).into(),
        DataType::Decimal128(..) => {
            Value::String(a.as_primitive::<Decimal128Type>().value(i).to_string())
        }
        DataType::Float32 => float_json(f64::from(a.as_primitive::<Float32Type>().value(i))),
        DataType::Float64 => float_json(a.as_primitive::<Float64Type>().value(i)),
        DataType::Boolean => a.as_boolean().value(i).into(),
        DataType::Utf8 => Value::String(a.as_string::<i32>().value(i).to_owned()),
        DataType::Binary => Value::String(hex(a.as_binary::<i32>().value(i))),
        DataType::List(_) => {
            let l = a.as_list::<i32>();
            let v = l.value(i);
            Value::Array((0..v.len()).map(|j| cell(v.as_ref(), j)).collect())
        }
        DataType::Struct(fields) => {
            let s = a.as_struct();
            let mut m = Map::new();
            for (f, c) in fields.iter().zip(s.columns()) {
                m.insert(f.name().clone(), cell(c.as_ref(), i));
            }
            Value::Object(m)
        }
        dt => panic!("unexpected type {dt}"),
    }
}

/// Canonical JSON of a row: `_sbe_template_id`, `_sbe_schema_version`, `_sbe_block_length`
/// and every SBE column. Metadata columns (before `_sbe_template_id`) and
/// `_sbe_envelope_index` are left out.
pub fn row_json(batch: &RecordBatch, row: usize) -> Value {
    let schema = batch.schema();
    let first = schema.index_of("_sbe_template_id").unwrap_or(0);
    let mut m = Map::new();
    for (f, c) in schema.fields().iter().zip(batch.columns()).skip(first) {
        if f.name() == sbe_arrow::plan::ENVELOPE_INDEX {
            continue;
        }
        m.insert(f.name().clone(), cell(c.as_ref(), row));
    }
    Value::Object(m)
}

pub fn column<'a>(batch: &'a RecordBatch, name: &str) -> &'a dyn Array {
    batch
        .column_by_name(name)
        .unwrap_or_else(|| panic!("column {name}"))
        .as_ref()
}
