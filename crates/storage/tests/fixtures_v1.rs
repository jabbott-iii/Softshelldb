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

//! Every version of every storage format stays readable (ADR-0016, versioned
//! formats with fixtures): the fixtures in the workspace's
//! `tests/fixtures/<format>/v<N>/` read back as the contents stored beside
//! them, through the public API only. They are kept forever, so a test here
//! that fails means the code broke an old format, never that a fixture needs
//! regenerating.

use std::fs;
use std::path::{Path, PathBuf};

use softshell_codec::framing::FilePosition;
use softshell_codec::json;
use softshell_codec::value::Value;
use softshell_core::id::Id;
use softshell_core::limits::Limits;
use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::Vfs;
use softshell_storage::batch::{MAX_BATCH_BYTES, Op, WriteBatch};
use softshell_storage::error::{CorruptionDetail, StorageError};
use softshell_storage::key::Sequence;
use softshell_storage::wal::{Replayer, SegmentHeader, SegmentWriter, TornTail};

/// The fixture folder of `format` at `version`.
fn folder(format: &str, version: u32) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(format)
        .join(format!("v{version}"))
}

/// One operation as a fixture's JSON gives it: a put's key and value, or a
/// delete's key.
#[derive(Debug, PartialEq, Eq)]
enum Expected {
    Put(Vec<u8>, Vec<u8>),
    Delete(Vec<u8>),
}

impl From<Op<'_>> for Expected {
    fn from(op: Op<'_>) -> Self {
        match op {
            Op::Put { key, value } => Self::Put(key.to_vec(), value.to_vec()),
            Op::Delete { key } => Self::Delete(key.to_vec()),
        }
    }
}

/// A batch's first sequence number and its operations.
type Batch = (Sequence, Vec<Expected>);

/// How a replay ended, the batches it applied, and its last sequence
/// number.
type Replayed = (Result<Option<TornTail>, StorageError>, Vec<Batch>, Sequence);

/// One WAL fixture: the segment in `<name>.wal`, and in `<name>.json` the
/// database it belongs to, its number, the sequence number replay starts
/// after, and its batches.
struct WalFixture {
    name: String,
    bytes: Vec<u8>,
    database: Id,
    segment: u64,
    after: Sequence,
    batches: Vec<Batch>,
}

impl WalFixture {
    /// The fixture's batches, built with `WriteBatch`'s own methods.
    fn write_batches(&self) -> Vec<(Sequence, WriteBatch)> {
        self.batches
            .iter()
            .map(|(first, ops)| {
                let mut batch = WriteBatch::new(MAX_BATCH_BYTES, &Limits::default());
                for op in ops {
                    match op {
                        Expected::Put(key, value) => batch.put(key, value),
                        Expected::Delete(key) => batch.delete(key),
                    }
                    .unwrap_or_else(|e| panic!("{}: {e}", self.name));
                }
                (*first, batch)
            })
            .collect()
    }

    /// The sequence number of the fixture's last operation, or `after`.
    fn last_sequence(&self) -> Sequence {
        self.batches.last().map_or(self.after, |(first, ops)| {
            let count = u64::try_from(ops.len()).expect("a batch's length fits a u64");
            Sequence::new(first.get() + count - 1).expect("the fixture's numbers fit")
        })
    }
}

/// The field `key` of `object`, from fixture `name`.
fn field<'a>(name: &str, object: &'a Value, key: &str) -> &'a Value {
    object
        .as_object()
        .and_then(|object| object.get(key))
        .unwrap_or_else(|| panic!("{name}.json: no `{key}`"))
}

/// The non-negative integer `value`, from fixture `name`.
fn number(name: &str, value: &Value) -> u64 {
    value
        .as_i64()
        .and_then(|n| u64::try_from(n).ok())
        .unwrap_or_else(|| panic!("{name}.json: {value:?} isn't a non-negative integer"))
}

/// The sequence number `value`, from fixture `name`.
fn sequence(name: &str, value: &Value) -> Sequence {
    Sequence::new(number(name, value))
        .unwrap_or_else(|| panic!("{name}.json: {value:?} is past the largest sequence number"))
}

/// The byte string `value`, from fixture `name`.
fn bytes(name: &str, value: &Value) -> Vec<u8> {
    value
        .as_bytes()
        .unwrap_or_else(|| panic!("{name}.json: {value:?} isn't bytes"))
        .to_vec()
}

/// An operation, `["put", key, value]` or `["delete", key]`.
fn operation(name: &str, value: &Value) -> Expected {
    match value.as_array() {
        Some([kind, key, value]) if kind.as_str() == Some("put") => {
            Expected::Put(bytes(name, key), bytes(name, value))
        }
        Some([kind, key]) if kind.as_str() == Some("delete") => Expected::Delete(bytes(name, key)),
        _ => panic!("{name}.json: {value:?} isn't an operation"),
    }
}

/// The batches of fixture `name`'s `sidecar`.
fn batches(name: &str, sidecar: &Value) -> Vec<Batch> {
    field(name, sidecar, "batches")
        .as_array()
        .unwrap_or_else(|| panic!("{name}.json: `batches` isn't an array"))
        .iter()
        .map(|batch| {
            let ops = field(name, batch, "ops")
                .as_array()
                .unwrap_or_else(|| panic!("{name}.json: `ops` isn't an array"))
                .iter()
                .map(|op| operation(name, op))
                .collect();
            (sequence(name, field(name, batch, "first")), ops)
        })
        .collect()
}

/// The WAL fixtures of `version`, by name. Every file is half of a pair.
fn wal_fixtures(version: u32) -> Vec<WalFixture> {
    let dir = folder("wal", version);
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
        let Some(name) = file.strip_suffix(".wal") else {
            let name = file
                .strip_suffix(".json")
                .unwrap_or_else(|| panic!("{file}: a fixture is a `.wal` file or a `.json` file"));
            assert!(
                names.contains(&format!("{name}.wal")),
                "{file} has no `.wal` beside it"
            );
            continue;
        };
        let text = fs::read_to_string(dir.join(format!("{name}.json")))
            .unwrap_or_else(|e| panic!("{name}.json, beside {file}: {e}"));
        let sidecar =
            json::parse(&text, Limits::default()).unwrap_or_else(|e| panic!("{name}.json: {e}"));
        fixtures.push(WalFixture {
            name: name.to_owned(),
            bytes: fs::read(dir.join(file)).unwrap_or_else(|e| panic!("{file}: {e}")),
            database: field(name, &sidecar, "database")
                .as_id()
                .unwrap_or_else(|| panic!("{name}.json: `database` isn't an ID")),
            segment: number(name, field(name, &sidecar, "segment")),
            after: sequence(name, field(name, &sidecar, "after")),
            batches: batches(name, &sidecar),
        });
    }
    fixtures
}

/// Reads `fixture` as a segment of `database` at `position`.
fn read(fixture: &WalFixture, database: Id, position: FilePosition) -> Replayed {
    let mut replayer = Replayer::new(database, fixture.after, Limits::default());
    let mut applied = Vec::new();
    let path = PathBuf::from(format!("{}.wal", fixture.name));
    let result = replayer.read_segment(
        &path,
        fixture.segment,
        &fixture.bytes,
        position,
        |first, batch| {
            applied.push((first, batch.iter().map(Expected::from).collect()));
            Ok(())
        },
    );
    (result, applied, replayer.last_sequence())
}

#[test]
fn wal_v1_fixtures_replay_as_the_batches_beside_them() {
    let fixtures = wal_fixtures(1);
    assert_eq!(fixtures.len(), 12);
    for fixture in &fixtures {
        for position in [FilePosition::Last, FilePosition::Earlier] {
            let name = &fixture.name;
            let (result, applied, last) = read(fixture, fixture.database, position);
            let torn = result.unwrap_or_else(|e| panic!("{name}, {position:?}: {e}"));
            assert_eq!(torn, None, "{name}, {position:?}");
            assert!(
                applied == fixture.batches,
                "{name}, {position:?}: other batches"
            );
            assert_eq!(last, fixture.last_sequence(), "{name}, {position:?}");
        }
    }
}

#[test]
fn wal_v1_fixtures_are_rejected_as_another_databases() {
    for fixture in wal_fixtures(1) {
        let other = Id::from_u128(fixture.database.as_u128() ^ 1);
        let (result, applied, _) = read(&fixture, other, FilePosition::Last);
        let name = &fixture.name;
        match result {
            Err(StorageError::Corruption {
                offset: 0,
                detail: CorruptionDetail::ForeignDatabase { expected, found },
                ..
            }) => assert_eq!((expected, found), (other, fixture.database), "{name}"),
            other => panic!("{name}: {other:?}"),
        }
        assert!(applied.is_empty(), "{name}");
    }
}

#[test]
fn wal_writes_version_1_byte_for_byte() {
    // Version 1 is the version the writer writes, so it must write each
    // fixture's segment exactly.
    for fixture in wal_fixtures(1) {
        let name = &fixture.name;
        let vfs = MemVfs::new();
        let dir = Path::new("db");
        vfs.create_dir_all(dir)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let header = SegmentHeader {
            database: fixture.database,
            number: fixture.segment,
        };
        let mut wal =
            SegmentWriter::create(&vfs, dir, header).unwrap_or_else(|e| panic!("{name}: {e}"));
        for (first, batch) in fixture.write_batches() {
            wal.append(first, &batch)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        let file = vfs
            .open_read(wal.path())
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let mut written = vec![0; usize::try_from(file.len()).expect("a segment fits in memory")];
        file.read_exact_at(0, &mut written)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(written == fixture.bytes, "{name}: the bytes differ");
    }
}
