# Golden fixtures

Independent oracle of both decoders of this workspace: the rows expected for a set of
messages are produced by sbe-tool's own Java `OtfMessageDecoder`, built from the sources of
this repository, and compared with what `sbe-otf` (`OtfDecoder`) and `sbe-arrow`
(`SbeColumnar`) decode from the same bytes (`tests/golden.rs` of each crate).

## Layout

- `inputs/*.txt`: messages to decode, written by
  `cargo test -p sbe-otf --test golden_inputs -- --ignored` (random messages of every template
  of the corpus at every acting version, encoded by the IR-driven encoder, plus multi-message
  envelopes). One directive per line: `schema <path>` (`sbe-tool/<file>` is a schema of
  `sbe-tool/src/test/resources/`, any other path one of `rust-otf/schemas/`),
  `envelope single|u16le`, then `message <name> <hex>`.
- `GoldenGen.java`: decodes every message of an input file with `OtfMessageDecoder` and a
  `TokenListener` that builds one canonical row per SBE message.
- `fixtures/*.json`: the generated fixtures, committed.

## Regenerating

From the repository root:

```sh
./gradlew :sbe-all:shadowJar                              # sbe-tool and its dependencies, from source
cd rust-otf && cargo test -p sbe-otf --test golden_inputs -- --ignored && cd ..
rust-otf/golden/generate.sh                               # or: generate.sh path/to/sbe-all.jar
cd rust-otf && cargo test --test golden
```

`GoldenGen.java` runs as a single-file source program (`java GoldenGen.java ...`, JDK 17 or
later), so it needs no build of its own. `SBE_GOLDEN_REQUIRED=1` makes the golden tests fail
instead of skipping when `fixtures/` is empty.

## Canonical row

A JSON object per SBE message with `_sbe_template_id`, `_sbe_schema_version` (acting
version), `_sbe_block_length` (header `blockLength`) and one key per field, group and data of
the message, by schema name:

- integers up to 64 bits as JSON numbers, except `uint64` as a decimal string;
- `float`/`double` as JSON numbers (compared at the precision of the type), non-finite values
  as `"NaN"`, `"Infinity"`, `"-Infinity"`;
- `null` for an optional value equal to its `nullValue`, an enum equal to its `nullValue`, and
  any element above the acting version;
- `char` arrays as strings cut at the first NUL; enums by symbolic name, an unknown value as
  its decimal string (`char` read as unsigned); sets as `{ "choice": bool }`; composites as
  objects; other arrays as JSON arrays;
- groups as arrays of objects (an entry without members: `{ "_sbe_entry": index }`);
- `data` as a string when it declares a `characterEncoding`, otherwise lowercase hex.

## Known limits

- `custom_header_bigendian.xml` has no fixture: `OtfMessageDecoder` reads the members of a
  group dimension by position (`blockLength` first, then `numInGroup`), and that schema's
  dimension puts `numInGroup` first. The Rust decoders find the members by name.
- Only messages valid at a version the schema knows are generated: newer-producer padding
  and malformed messages are covered by the Rust tests, not by the oracle.
