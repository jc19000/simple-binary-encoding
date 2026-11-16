# rust-otf: SBE schemas loaded at run time, in Rust

**Status: experimental.** The API is not stable and the crates are not published. Feedback
is welcome.

The Rust support of this repository (`RustGenerator`, tested under `../rust/`) generates a
codec per schema at build time. The crates of this separate Cargo workspace take the other
road, the one of sbe-tool's Java `OtfMessageDecoder`: the schema XML is loaded at run time
and drives the decoding, with no generated code. This suits tools and services that handle
schemas they only discover at run time: generic decoders, archivers, analytics pipelines,
protocol bridges.

| Crate | What it provides | Dependencies |
|---|---|---|
| `sbe-otf` | Schema loading to a validated IR, on-the-fly decoding with a visitor, envelope splitting, an IR-driven encoder (feature `encoder`) | `roxmltree` |
| `sbe-arrow` | Columnar decoding of SBE messages into Apache Arrow record batches, one table per template | `sbe-otf`, `arrow-array`, `arrow-buffer`, `arrow-schema` |

## sbe-otf

- **Schema loading** (`SbeIr::from_xml`): `sbe:messageSchema` XML to a typed IR in which
  every offset and length is resolved (explicit `offset` attributes, `ref`, named encoding
  types, custom `headerType` and `dimensionType` found by member name, both byte orders).
  The loader follows sbe-tool's `XmlSchemaParser` and is never stricter than it, except
  where noted in the source. Schemas may be untrusted: DTDs, external entities and XInclude
  are refused, and every resource is bounded before use (`SbeLimits`: document size, XML
  nodes, nesting depth, templates, IR nodes, array and block lengths...).
- **On-the-fly decoding** (`OtfDecoder` + `OtfVisitor`): one callback per element in wire
  order (`begin_message`, `begin_field`, `encoding`, `enum_value`, `bit_set`,
  `begin_composite`, `begin_group`, `begin_group_entry`, `var_data`...), in the spirit of
  `OtfMessageDecoder` and `TokenListener`. Unlike the Java decoder, version gating is done
  for the visitor (elements above the acting version are reported absent, with sbe-tool's
  rules for composite members), null values are reported as such, and malformed input is
  an error, never a panic: every read is bounded, short blocks are refused, and the number
  of group entries per message is capped. Decoding does not allocate.
- **Envelopes** (`Envelope`): a buffer holding one message, or a sequence of messages each
  prefixed by its length on a `u16` (byte order and whether the length counts the SBE
  header are configurable).
- **Encoder** (feature `encoder`, `SbeEncoder`): writes messages from name → value maps,
  at any acting version, optionally padded as a newer producer would. It is built on the IR
  only, so that it stays an independent oracle of the decoders; it is meant for tests,
  fixtures and load generation, not for speed.

```rust
use std::sync::Arc;
use sbe_otf::{OtfDecoder, OtfVisitor, SbeIr, Value};
use sbe_otf::ir::{EncodedType, FieldIr};

struct Print;

impl<'a> OtfVisitor<'a> for Print {
    fn begin_field(&mut self, field: &'a FieldIr) {
        print!("{} = ", field.name);
    }
    fn encoding(&mut self, _ty: &'a EncodedType, value: Value<'a>) {
        println!("{value:?}");
    }
}

let ir = Arc::new(SbeIr::from_xml(&std::fs::read_to_string("schema.xml")?)?);
let decoder = OtfDecoder::new(ir);
decoder.decode(&message_bytes, &mut Print)?;
```

## sbe-arrow

- `SbePlan::compile` turns the IR into a flat extraction plan per template and its Arrow
  schema: integers to `Int32`/`Int64`, `uint64` to `Decimal128(20, 0)` (or `Int64` by bit
  reinterpretation), `char` arrays and enums to `Utf8`, sets to structs of booleans,
  composites to structs, other fixed arrays to lists, groups to `List<Struct>`, `data` to
  `Utf8` or `Binary`; integer fields can be mapped to `Timestamp(µs, "UTC")` by
  `semanticType`. Every table starts with caller-defined metadata columns (`MetaColumn`:
  source offset, receive time, key...) and `_sbe_template_id`, `_sbe_schema_version`,
  `_sbe_block_length` (plus `_sbe_envelope_index` for multi-message envelopes).
- `SbeColumnar::push` decodes one input buffer (all the messages of its envelope) into
  plain vectors and bitmaps; `finish` turns the pending rows of a template into a
  `RecordBatch`. A buffer is atomic: if any of its messages is malformed, none of its rows
  is kept and an `SbeReject` explains why, with a stable reason code (`truncated`,
  `bad_length`, `short_block`, `unknown_template`, `bad_version`, `row_budget`...). The
  output of one buffer is bounded (`DecodeLimits`), so a few hostile bytes cannot expand
  into gigabytes. A warmed-up decoder does not allocate per message.

```rust
use std::sync::Arc;
use sbe_arrow::{MetaColumn, MetaType, MetaValue, SbeColumnar, SbeIr, SbeMapping, SbePlan};

let ir = SbeIr::from_xml(&xml)?;
let mapping = SbeMapping {
    metadata: vec![MetaColumn::new("offset", MetaType::Int64, false)],
    ..SbeMapping::default()
};
let plan = Arc::new(SbePlan::compile(&ir, &mapping)?);
let mut decoder = SbeColumnar::new(plan, 8192);
decoder.push(&[MetaValue::Int64(42)], &buffer)?;
for (template_id, batch) in decoder.finish_all()? {
    // write `batch` to Parquet, an IPC stream, a query engine...
}
```

## Testing

```sh
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

- Round trips on a corpus made of sbe-tool's own example schemas (read in place from
  `../sbe-tool/src/test/resources/`) and the neutral schemas of `schemas/`, at every acting
  version and with newer-producer padding; the columnar and on-the-fly decoders must agree.
- An independent hand-written SBE writer (`sbe-arrow/tests/writer/`) checked field by
  field, and byte for byte against the encoder.
- Golden fixtures decoded by sbe-tool's `OtfMessageDecoder` itself, built from this
  repository's sources: see [`golden/README.md`](golden/README.md) for the fixture format
  and the regeneration commands (`./gradlew :sbe-all:shadowJar`, then
  `golden/generate.sh`).
- Hostile schemas, structure-aware and random fuzzing (`SBE_FUZZ_ITERS`, `SBE_FUZZ_SECS`,
  `SBE_FUZZ_SEED`), allocation counts and heap peaks with `dhat`, and Arrow schema
  snapshots (`SBE_ARROW_BLESS=1` to regenerate).
- An ignored throughput bench:
  `cargo test --release -p sbe-arrow --test bench -- --ignored --nocapture`.

Rust 1.87 or later.

## Known limits

- Experimental: names, types and error variants may change.
- Character encodings: the Arrow mapping accepts ASCII and UTF-8 only (a template using
  another `characterEncoding` is refused at plan time); the on-the-fly decoder hands raw
  bytes to the visitor without validating them.
- Envelopes: one message per buffer or `u16` length prefixes only.
- `minValue`/`maxValue` are not checked when decoding; `deprecated` and `semanticType` are
  kept in the IR but only `semanticType` timestamp hints have an effect.
- Arrow column names must be identifiers (`[A-Za-z_][A-Za-z0-9_]*`) and unique
  case-insensitively within a struct; a template breaking this rule is refused (the others
  still decode).
- A group entry without any member becomes a struct with a single `_sbe_entry` column, as
  Parquet cannot store empty structs.
- The on-the-fly decoder does not withdraw callbacks already delivered when it meets an
  error: a visitor building output should discard it on error.
- XInclude in schemas is refused: inline the included types.
- The golden oracle cannot cover schemas whose group dimension does not start with
  `blockLength` then `numInGroup` (`OtfMessageDecoder` reads them by position).

## License

Apache License 2.0, as the rest of this repository (see [`../LICENSE`](../LICENSE)).
