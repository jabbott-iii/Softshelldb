// Copyright 2026 Joseph Anthony Abbott III
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Every version of every format stays readable (ADR-0016): the fixtures in
//! the workspace's `tests/fixtures/<format>/v<N>/` decode to the values,
//! or for SLZ the bytes and for record framing the records, stored beside
//! them, through the public API only. They are kept forever,
//! so a test here that fails means the code broke an old format, never
//! that a fixture needs regenerating.

use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};

use softshell_codec::framing::{self, FilePosition};
use softshell_codec::json;
use softshell_codec::keycode::{self, KeyPart, Order};
use softshell_codec::sdoc;
use softshell_codec::slz;
use softshell_codec::value::Value;
use softshell_core::limits::Limits;

/// The fixture folder of `format` at `version`.
fn folder(format: &str, version: u32) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(format)
        .join(format!("v{version}"))
}

/// One fixture: `<name>.<extension>`, and the value in `<name>.json`.
struct Fixture {
    name: String,
    bytes: Vec<u8>,
    value: Value,
}

/// The fixtures of `format` at `version`, by name, each a file with
/// `extension` and its value beside it, which is read under `limits`.
/// Every file is half of a pair.
fn fixtures(format: &str, version: u32, extension: &str, limits: Limits) -> Vec<Fixture> {
    let dir = folder(format, version);
    let mut names: Vec<String> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|entry| {
            let entry = entry.expect("the fixture folder can be listed");
            entry
                .file_name()
                .into_string()
                .expect("fixture names are UTF-8")
        })
        .collect();
    names.sort();
    let bytes_suffix = format!(".{extension}");
    let mut fixtures = Vec::new();
    for file in &names {
        let Some(name) = file.strip_suffix(&bytes_suffix) else {
            let name = file.strip_suffix(".json").unwrap_or_else(|| {
                panic!("{file}: a fixture is a `{bytes_suffix}` file or a `.json` file")
            });
            assert!(
                names.contains(&format!("{name}{bytes_suffix}")),
                "{file} has no `{bytes_suffix}` beside it"
            );
            continue;
        };
        let text = fs::read_to_string(dir.join(format!("{name}.json")))
            .unwrap_or_else(|e| panic!("{name}.json, beside {file}: {e}"));
        fixtures.push(Fixture {
            name: name.to_owned(),
            bytes: fs::read(dir.join(file)).unwrap_or_else(|e| panic!("{file}: {e}")),
            value: json::parse(&text, limits).unwrap_or_else(|e| panic!("{name}.json: {e}")),
        });
    }
    fixtures
}

/// The SDOC fixtures of `version`: `<name>.sdoc`, and the value in
/// `<name>.json`.
fn sdoc_fixtures(version: u32) -> Vec<Fixture> {
    fixtures("sdoc", version, "sdoc", Limits::default())
}

#[test]
fn sdoc_v1_fixtures_decode_to_the_values_beside_them() {
    let fixtures = sdoc_fixtures(1);
    assert_eq!(fixtures.len(), 13);
    for fixture in &fixtures {
        let decoded = sdoc::decode(&fixture.bytes, Limits::default())
            .unwrap_or_else(|e| panic!("{}: {e}", fixture.name));
        assert!(
            decoded.identical(&fixture.value),
            "{}: decoded {decoded:?}",
            fixture.name
        );
    }
}

#[test]
fn sdoc_writes_version_1_byte_for_byte() {
    // Version 1 is the version `encode` writes. When a later version
    // replaces it, this test moves to that version's fixtures, and version
    // 1 keeps only the test above.
    for fixture in sdoc_fixtures(1) {
        assert_eq!(
            sdoc::encode(&fixture.value),
            fixture.bytes,
            "{}",
            fixture.name
        );
    }
}

/// One keycode fixture: `<name>.keycode`, and its parts from `<name>.json`.
struct KeycodeFixture {
    name: String,
    bytes: Vec<u8>,
    parts: Vec<(Value, Order)>,
}

/// The keycode fixtures of `version`: `<name>.keycode`, and in
/// `<name>.json` the key's parts, each a one-key object `{"asc": value}`
/// or `{"desc": value}`, holding the values as `decode` returns them.
/// The array and the object around each value add two levels of nesting,
/// so the JSON is read with `max_depth` two above the default.
fn keycode_fixtures(version: u32) -> Vec<KeycodeFixture> {
    let mut limits = Limits::default();
    limits.max_depth += 2;
    fixtures("keycode", version, "keycode", limits)
        .into_iter()
        .map(|fixture| {
            let parts = fixture
                .value
                .as_array()
                .unwrap_or_else(|| panic!("{}.json: not an array", fixture.name))
                .iter()
                .map(|part| {
                    let (order, value) = part
                        .as_object()
                        .filter(|object| object.len() == 1)
                        .and_then(|object| object.iter().next())
                        .unwrap_or_else(|| panic!("{}.json: {part:?}", fixture.name));
                    let order = match order {
                        "asc" => Order::Asc,
                        "desc" => Order::Desc,
                        other => panic!("{}.json: the order {other:?}", fixture.name),
                    };
                    (value.clone(), order)
                })
                .collect();
            KeycodeFixture {
                name: fixture.name,
                bytes: fixture.bytes,
                parts,
            }
        })
        .collect()
}

#[test]
fn keycode_v1_fixtures_decode_to_the_parts_beside_them() {
    let fixtures = keycode_fixtures(1);
    assert_eq!(fixtures.len(), 13);
    for KeycodeFixture { name, bytes, parts } in &fixtures {
        let decoded =
            keycode::decode(bytes, Limits::default()).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(decoded.len(), parts.len(), "{name}: decoded {decoded:?}");
        for ((value, order), (expected, expected_order)) in decoded.iter().zip(parts) {
            assert!(
                value.identical(expected) && order == expected_order,
                "{name}: decoded {value:?} {order:?}, expected {expected:?} {expected_order:?}"
            );
        }
    }
}

#[test]
fn keycode_writes_version_1_byte_for_byte() {
    // As for SDOC above: version 1 is the version `encode` writes.
    for KeycodeFixture { name, bytes, parts } in keycode_fixtures(1) {
        let parts: Vec<KeyPart<'_>> = parts
            .iter()
            .map(|(value, order)| KeyPart {
                value,
                order: *order,
            })
            .collect();
        assert_eq!(keycode::encode(&parts), bytes, "{name}");
    }
}

/// One SLZ fixture: `<name>.slz`, and beside it `<name>.raw`.
struct SlzFixture {
    name: String,
    stream: Vec<u8>,
    raw: Vec<u8>,
}

/// The SLZ fixtures of `version`: each stream in `<name>.slz`, and the
/// bytes it decompresses to in `<name>.raw`. Those bytes aren't a value,
/// so they sit beside the stream as they are, not as JSON. Every file is
/// half of a pair.
fn slz_fixtures(version: u32) -> Vec<SlzFixture> {
    let dir = folder("slz", version);
    let mut names: Vec<String> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|entry| {
            let entry = entry.expect("the fixture folder can be listed");
            entry
                .file_name()
                .into_string()
                .expect("fixture names are UTF-8")
        })
        .collect();
    names.sort();
    let mut fixtures = Vec::new();
    for file in &names {
        let Some(name) = file.strip_suffix(".slz") else {
            let name = file
                .strip_suffix(".raw")
                .unwrap_or_else(|| panic!("{file}: a fixture is a `.slz` file or a `.raw` file"));
            assert!(
                names.contains(&format!("{name}.slz")),
                "{file} has no `.slz` beside it"
            );
            continue;
        };
        let read = |file: &str| fs::read(dir.join(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
        fixtures.push(SlzFixture {
            name: name.to_owned(),
            stream: read(file),
            raw: read(&format!("{name}.raw")),
        });
    }
    fixtures
}

#[test]
fn slz_v1_fixtures_decompress_to_the_bytes_beside_them() {
    let fixtures = slz_fixtures(1);
    assert_eq!(fixtures.len(), 9);
    for SlzFixture { name, stream, raw } in &fixtures {
        let decompressed =
            slz::decompress(stream, Limits::default()).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(&decompressed, raw, "{name}");
    }
}

#[test]
fn slz_compresses_the_bytes_of_every_v1_fixture_and_back() {
    // Unlike SDOC and keycode, SLZ has many streams for one input, so
    // `compress` needn't write the fixtures' streams; a later encoder may
    // choose other matches within version 1. What it writes must
    // decompress, under a limit of exactly the input's length.
    for SlzFixture { name, raw, .. } in slz_fixtures(1) {
        let mut limits = Limits::default();
        limits.max_decompressed_bytes = raw.len();
        let back =
            slz::decompress(&slz::compress(&raw), limits).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(back, raw, "{name}");
    }
}

/// One framing fixture: `<name>.framing`, and its records from
/// `<name>.json`.
struct FramingFixture {
    name: String,
    file: Vec<u8>,
    records: Vec<Vec<u8>>,
}

/// The framing fixtures of `version`: each framed file in
/// `<name>.framing`, and in `<name>.json` its records in order, as an
/// array of extended JSON byte strings, `{"$bytes": "…"}`.
fn framing_fixtures(version: u32) -> Vec<FramingFixture> {
    fixtures("framing", version, "framing", Limits::default())
        .into_iter()
        .map(|fixture| {
            let records = fixture
                .value
                .as_array()
                .unwrap_or_else(|| panic!("{}.json: not an array", fixture.name))
                .iter()
                .map(|record| match record {
                    Value::Bytes(bytes) => bytes.clone(),
                    other => panic!("{}.json: {other:?} isn't bytes", fixture.name),
                })
                .collect();
            FramingFixture {
                name: fixture.name,
                file: fixture.bytes,
                records,
            }
        })
        .collect()
}

#[test]
fn framing_v1_fixtures_read_as_the_records_beside_them() {
    let fixtures = framing_fixtures(1);
    assert_eq!(fixtures.len(), 11);
    for FramingFixture {
        name,
        file,
        records,
    } in &fixtures
    {
        for position in [FilePosition::Last, FilePosition::Earlier] {
            let read: Vec<Vec<u8>> = framing::Reader::new(file, position)
                .map(|record| record.map(Cow::into_owned))
                .collect::<Result<_, _>>()
                .unwrap_or_else(|e| panic!("{name}, {position:?}: {e}"));
            assert!(read == *records, "{name}, {position:?}: other records");
        }
    }
}

#[test]
fn framing_writes_version_1_byte_for_byte() {
    // As for SDOC above: version 1 is the version the writer writes.
    for FramingFixture {
        name,
        file,
        records,
    } in framing_fixtures(1)
    {
        let mut writer = framing::Writer::new();
        let mut framed = Vec::new();
        for record in &records {
            writer
                .append(record, &mut framed)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        assert!(framed == file, "{name}: the bytes differ");
    }
}
