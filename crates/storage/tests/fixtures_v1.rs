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

use softshell_codec::framing::{self, FilePosition};
use softshell_codec::json;
use softshell_codec::value::Value;
use softshell_core::id::Id;
use softshell_core::limits::Limits;
use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::Vfs;
use softshell_storage::batch::{MAX_BATCH_BYTES, Op, WriteBatch};
use softshell_storage::error::{CorruptionDetail, StorageError};
use softshell_storage::key::{InternalKey, Sequence, ValueKind};
use softshell_storage::manifest::{
    CURRENT_FILE, IDENTITY_FILE, ManifestHeader, RecordedFormat, VersionEdit, manifest_name,
    parse_manifest_name, read_current, read_identity, read_manifest, replay, write_current,
    write_identity,
};
use softshell_storage::sst::{Compression, Table, TableEntry, TableOptions, TableWriter};
use softshell_storage::version::{FileMeta, Level};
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

/// A version as an SST fixture's JSON gives it: `["put", key, sequence,
/// value]` or `["delete", key, sequence]`, as a user key, a sequence
/// number, and a put's value or `None`.
type Version = (Vec<u8>, Sequence, Option<Vec<u8>>);

/// One SST fixture: the file in `<name>.sst`, and in `<name>.json` the
/// options it was written with and its versions, in order.
struct SstFixture {
    name: String,
    bytes: Vec<u8>,
    options: TableOptions,
    versions: Vec<Version>,
}

/// A version, from fixture `name`.
fn sst_version(name: &str, value: &Value) -> Version {
    match value.as_array() {
        Some([kind, key, sequence_number, value]) if kind.as_str() == Some("put") => (
            bytes(name, key),
            sequence(name, sequence_number),
            Some(bytes(name, value)),
        ),
        Some([kind, key, sequence_number]) if kind.as_str() == Some("delete") => {
            (bytes(name, key), sequence(name, sequence_number), None)
        }
        _ => panic!("{name}.json: {value:?} isn't a version"),
    }
}

fn entry_version(entry: &TableEntry) -> Version {
    (
        entry.user_key().to_vec(),
        entry.sequence(),
        entry.value().map(<[u8]>::to_vec),
    )
}

/// The SST fixtures of `version`, by name. Every file is half of a pair.
fn sst_fixtures(version: u32) -> Vec<SstFixture> {
    let dir = folder("sst", version);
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
        let Some(name) = file.strip_suffix(".sst") else {
            let name = file
                .strip_suffix(".json")
                .unwrap_or_else(|| panic!("{file}: a fixture is a `.sst` file or a `.json` file"));
            assert!(
                names.contains(&format!("{name}.sst")),
                "{file} has no `.sst` beside it"
            );
            continue;
        };
        let text = fs::read_to_string(dir.join(format!("{name}.json")))
            .unwrap_or_else(|e| panic!("{name}.json, beside {file}: {e}"));
        let sidecar =
            json::parse(&text, Limits::default()).unwrap_or_else(|e| panic!("{name}.json: {e}"));
        let mut options = TableOptions::default();
        options.block_bytes = usize::try_from(number(name, field(name, &sidecar, "block_bytes")))
            .expect("a fixture's block size fits a usize");
        options.compression = match field(name, &sidecar, "compression").as_str() {
            Some("none") => Compression::None,
            Some("slz") => Compression::Slz,
            other => panic!("{name}.json: {other:?} isn't `none` or `slz`"),
        };
        let versions = field(name, &sidecar, "entries")
            .as_array()
            .unwrap_or_else(|| panic!("{name}.json: `entries` isn't an array"))
            .iter()
            .map(|value| sst_version(name, value))
            .collect();
        fixtures.push(SstFixture {
            name: name.to_owned(),
            bytes: fs::read(dir.join(file)).unwrap_or_else(|e| panic!("{file}: {e}")),
            options,
            versions,
        });
    }
    fixtures
}

#[test]
fn sst_v1_fixtures_read_as_the_versions_beside_them() {
    let fixtures = sst_fixtures(1);
    assert_eq!(fixtures.len(), 12);
    let limits = Limits::default();
    for fixture in &fixtures {
        let name = &fixture.name;
        let vfs = MemVfs::new();
        let path = Path::new("000001.sst");
        let mut file = vfs
            .create_new(path)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        file.append(&fixture.bytes)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let table = Table::open(&vfs, path, &limits).unwrap_or_else(|e| panic!("{name}: {e}"));

        let forward: Vec<Version> = table
            .iter()
            .map(|entry| entry_version(&entry.unwrap_or_else(|e| panic!("{name}: {e}"))))
            .collect();
        assert!(
            forward == fixture.versions,
            "{name}: other versions forward"
        );
        let backward: Vec<Version> = table
            .iter()
            .rev()
            .map(|entry| entry_version(&entry.unwrap_or_else(|e| panic!("{name}: {e}"))))
            .collect();
        assert!(
            backward.iter().eq(fixture.versions.iter().rev()),
            "{name}: other versions backward"
        );
        for version in &fixture.versions {
            let (user_key, sequence, _) = version;
            assert!(table.may_contain(user_key), "{name}");
            let found = table
                .get(user_key, *sequence)
                .unwrap_or_else(|e| panic!("{name}: {e}"))
                .map(|entry| entry_version(&entry));
            assert!(
                found.as_ref() == Some(version),
                "{name}: get finds another version"
            );
        }
        let entries = u64::try_from(fixture.versions.len()).expect("a count fits a u64");
        assert_eq!(table.properties().entries, entries, "{name}");
    }
}

#[test]
fn sst_writes_version_1_byte_for_byte() {
    // Version 1 is the version the writer writes, so it must write each
    // fixture's file exactly, with the options beside it.
    let limits = Limits::default();
    for fixture in sst_fixtures(1) {
        let name = &fixture.name;
        let vfs = MemVfs::new();
        let dir = Path::new("db");
        let mut writer = TableWriter::create(&vfs, dir, 1, fixture.options, &limits)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        for (user_key, sequence, value) in &fixture.versions {
            writer
                .add(user_key, *sequence, value.as_deref())
                .unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        let info = writer.finish().unwrap_or_else(|e| panic!("{name}: {e}"));
        let file = vfs
            .open_read(&info.path)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let mut written = vec![0; usize::try_from(file.len()).expect("a table fits in memory")];
        file.read_exact_at(0, &mut written)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(written == fixture.bytes, "{name}: the bytes differ");
    }
}

/// The fixtures of `format` at `version` whose files end in `.{extension}`:
/// each one's name, its bytes, and the JSON in `<name>.json` beside it.
/// Every file in the folder is half of such a pair.
fn pairs(format: &str, version: u32, extension: &str) -> Vec<(String, Vec<u8>, Value)> {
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
    let suffix = format!(".{extension}");
    let mut fixtures = Vec::new();
    for file in &names {
        let Some(name) = file.strip_suffix(&suffix) else {
            let name = file.strip_suffix(".json").unwrap_or_else(|| {
                panic!("{file}: a fixture is a `{suffix}` file or a `.json` file")
            });
            assert!(
                names.contains(&format!("{name}{suffix}")),
                "{file} has no `{suffix}` beside it"
            );
            continue;
        };
        let text = fs::read_to_string(dir.join(format!("{name}.json")))
            .unwrap_or_else(|e| panic!("{name}.json, beside {file}: {e}"));
        let sidecar =
            json::parse(&text, Limits::default()).unwrap_or_else(|e| panic!("{name}.json: {e}"));
        let bytes = fs::read(dir.join(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
        fixtures.push((name.to_owned(), bytes, sidecar));
    }
    fixtures
}

/// The array `value`, from fixture `name`.
fn array<'a>(name: &str, value: &'a Value) -> &'a [Value] {
    value
        .as_array()
        .unwrap_or_else(|| panic!("{name}.json: {value:?} isn't an array"))
}

/// The level `value`, from fixture `name`.
fn level(name: &str, value: &Value) -> Level {
    u8::try_from(number(name, value))
        .ok()
        .and_then(Level::new)
        .unwrap_or_else(|| panic!("{name}.json: {value:?} isn't a level"))
}

/// An internal key as a manifest fixture's JSON gives it: `["put", user
/// key, sequence]` or `["delete", user key, sequence]`.
fn internal_key(name: &str, value: &Value) -> InternalKey {
    let Some([kind, user_key, sequence_number]) = value.as_array() else {
        panic!("{name}.json: {value:?} isn't an internal key");
    };
    let kind = match kind.as_str() {
        Some("put") => ValueKind::Put,
        Some("delete") => ValueKind::Delete,
        other => panic!("{name}.json: {other:?} isn't `put` or `delete`"),
    };
    InternalKey::new(
        &bytes(name, user_key),
        sequence(name, sequence_number),
        kind,
    )
}

/// A file that a manifest fixture's edit adds, with its level.
fn added_file(name: &str, value: &Value) -> (Level, FileMeta) {
    let file = FileMeta {
        number: number(name, field(name, value, "number")),
        size: number(name, field(name, value, "size")),
        smallest: internal_key(name, field(name, value, "smallest")),
        largest: internal_key(name, field(name, value, "largest")),
        smallest_sequence: sequence(name, field(name, value, "smallest_sequence")),
        largest_sequence: sequence(name, field(name, value, "largest_sequence")),
    };
    (level(name, field(name, value, "level")), file)
}

/// A `[level, number]` pair, from fixture `name`.
fn level_and_number(name: &str, value: &Value) -> (Level, u64) {
    match value.as_array() {
        Some([at, file]) => (level(name, at), number(name, file)),
        _ => panic!("{name}.json: {value:?} isn't `[level, number]`"),
    }
}

/// The fields a manifest fixture's edit may set.
const EDIT_FIELDS: [&str; 6] = [
    "log_number",
    "next_file_number",
    "last_sequence",
    "formats",
    "delete_files",
    "add_files",
];

/// An edit as a manifest fixture's JSON gives it, built with
/// `VersionEdit`'s own setters. A field it leaves out isn't set.
fn edit(name: &str, value: &Value) -> VersionEdit {
    let object = value
        .as_object()
        .unwrap_or_else(|| panic!("{name}.json: {value:?} isn't an edit"));
    for key in object.keys() {
        assert!(
            EDIT_FIELDS.contains(&key),
            "{name}.json: an edit has no field `{key}`"
        );
    }
    let mut edit = VersionEdit::new();
    if let Some(value) = object.get("log_number") {
        edit.set_log_number(number(name, value));
    }
    if let Some(value) = object.get("next_file_number") {
        edit.set_next_file_number(number(name, value));
    }
    if let Some(value) = object.get("last_sequence") {
        edit.set_last_sequence(sequence(name, value));
    }
    if let Some(value) = object.get("formats") {
        let formats = array(name, value)
            .iter()
            .map(|pair| {
                let Some([tag, version]) = pair.as_array() else {
                    panic!("{name}.json: {pair:?} isn't `[format, version]`");
                };
                let format = u8::try_from(number(name, tag))
                    .ok()
                    .and_then(RecordedFormat::from_tag)
                    .unwrap_or_else(|| panic!("{name}.json: {tag:?} isn't a format's tag"));
                let version = u32::try_from(number(name, version))
                    .unwrap_or_else(|_| panic!("{name}.json: {version:?} isn't a u32"));
                (format, version)
            })
            .collect();
        edit.set_formats(formats);
    }
    for value in object
        .get("delete_files")
        .map_or(&[][..], |v| array(name, v))
    {
        let (at, file) = level_and_number(name, value);
        edit.delete_file(at, file);
    }
    for value in object.get("add_files").map_or(&[][..], |v| array(name, v)) {
        let (at, file) = added_file(name, value);
        edit.add_file(at, file);
    }
    edit
}

/// One manifest fixture: the manifest in `<name>.manifest`, and in
/// `<name>.json` the database it belongs to, its number, its edits, and
/// the version they build: the counters, and each live file's level and
/// number, in the order `Version::all_files` gives them.
struct ManifestFixture {
    name: String,
    bytes: Vec<u8>,
    database: Id,
    number: u64,
    edits: Vec<VersionEdit>,
    log_number: u64,
    next_file_number: u64,
    last_sequence: Sequence,
    files: Vec<(Level, u64)>,
}

impl ManifestFixture {
    /// What the fixture's edits say about live file `number`: the last
    /// edit that adds it.
    fn added(&self, number: u64) -> &FileMeta {
        self.edits
            .iter()
            .rev()
            .flat_map(VersionEdit::added_files)
            .map(|(_, file)| file)
            .find(|file| file.number == number)
            .unwrap_or_else(|| panic!("{}: no edit adds file {number}", self.name))
    }
}

/// The manifest fixtures of `version`, by name.
fn manifest_fixtures(version: u32) -> Vec<ManifestFixture> {
    pairs("manifest", version, "manifest")
        .into_iter()
        .map(|(name, bytes, sidecar)| {
            let n = name.as_str();
            let built = field(n, &sidecar, "version");
            ManifestFixture {
                database: field(n, &sidecar, "database")
                    .as_id()
                    .unwrap_or_else(|| panic!("{n}.json: `database` isn't an ID")),
                number: number(n, field(n, &sidecar, "number")),
                edits: array(n, field(n, &sidecar, "edits"))
                    .iter()
                    .map(|value| edit(n, value))
                    .collect(),
                log_number: number(n, field(n, built, "log_number")),
                next_file_number: number(n, field(n, built, "next_file_number")),
                last_sequence: sequence(n, field(n, built, "last_sequence")),
                files: array(n, field(n, built, "files"))
                    .iter()
                    .map(|value| level_and_number(n, value))
                    .collect(),
                name,
                bytes,
            }
        })
        .collect()
}

/// A `MemVfs` holding `bytes` at `path`.
fn vfs_with(path: &Path, bytes: &[u8]) -> MemVfs {
    let vfs = MemVfs::new();
    if let Some(dir) = path.parent() {
        vfs.create_dir_all(dir)
            .expect("a new MemVfs can make a directory");
    }
    let mut file = vfs.create_new(path).expect("a new MemVfs can make a file");
    file.append(bytes).expect("a MemVfs file can grow");
    vfs
}

/// The whole contents of `path` in `vfs`.
fn contents(vfs: &MemVfs, path: &Path) -> Vec<u8> {
    let file = vfs
        .open_read(path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut bytes = vec![0; usize::try_from(file.len()).expect("a fixture fits in memory")];
    file.read_exact_at(0, &mut bytes)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    bytes
}

#[test]
fn manifest_v1_fixtures_replay_as_the_version_beside_them() {
    let fixtures = manifest_fixtures(1);
    assert_eq!(fixtures.len(), 8);
    for fixture in &fixtures {
        let name = &fixture.name;
        let path = Path::new("db").join(manifest_name(fixture.number));
        let vfs = vfs_with(&path, &fixture.bytes);
        let replayed = read_manifest(&vfs, &path, fixture.database, &Limits::default())
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(replayed.torn, None, "{name}");
        let edits = u64::try_from(fixture.edits.len()).expect("a count fits a u64");
        assert_eq!(replayed.edits, edits, "{name}");
        let versions = &replayed.versions;
        assert_eq!(versions.log_number(), fixture.log_number, "{name}");
        assert_eq!(
            versions.next_file_number(),
            fixture.next_file_number,
            "{name}"
        );
        assert_eq!(versions.last_sequence(), fixture.last_sequence, "{name}");
        let live: Vec<(Level, u64)> = versions
            .current()
            .all_files()
            .map(|(at, file)| (at, file.number))
            .collect();
        assert_eq!(live, fixture.files, "{name}: other live files");
        for (_, file) in versions.current().all_files() {
            assert!(
                **file == *fixture.added(file.number),
                "{name}: file {} differs from the edit that added it",
                file.number
            );
        }
    }
}

#[test]
fn manifest_v1_fixtures_hold_the_header_and_edits_beside_them() {
    let limits = Limits::default();
    for fixture in manifest_fixtures(1) {
        let name = &fixture.name;
        let records = framing::Reader::new(&fixture.bytes, FilePosition::Last)
            .collect::<Result<Vec<_>, _>>()
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let Some((header, edits)) = records.split_first() else {
            panic!("{name}: no records");
        };
        assert_eq!(
            ManifestHeader::decode(header),
            Ok(ManifestHeader {
                database: fixture.database
            }),
            "{name}"
        );
        let decoded: Vec<VersionEdit> = edits
            .iter()
            .map(|record| {
                VersionEdit::decode(record, &limits).unwrap_or_else(|e| panic!("{name}: {e}"))
            })
            .collect();
        assert!(decoded == fixture.edits, "{name}: other edits");
    }
}

#[test]
fn manifest_v1_fixtures_are_rejected_as_another_databases() {
    for fixture in manifest_fixtures(1) {
        let name = &fixture.name;
        let other = Id::from_u128(fixture.database.as_u128() ^ 1);
        let path = Path::new(name);
        match replay(path, &fixture.bytes, other, &Limits::default()) {
            Err(StorageError::Corruption {
                file,
                offset: 0,
                detail: CorruptionDetail::ForeignDatabase { expected, found },
            }) => {
                assert_eq!(file, path, "{name}");
                assert_eq!((expected, found), (other, fixture.database), "{name}");
            }
            other => panic!("{name}: {other:?}"),
        }
    }
}

#[test]
fn manifest_edits_encode_as_version_1_byte_for_byte() {
    // `ManifestWriter` frames the header and then each edit's encoding, so
    // framing them again must give each fixture exactly. The edits come
    // from the sidecar, formats included, so this holds after this build
    // starts writing a later version of some other format.
    for fixture in manifest_fixtures(1) {
        let name = &fixture.name;
        let mut writer = framing::Writer::new();
        let mut written = Vec::new();
        let header = ManifestHeader {
            database: fixture.database,
        };
        writer
            .append(&header.encode(), &mut written)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        for edit in &fixture.edits {
            writer
                .append(&edit.encode(), &mut written)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        assert!(written == fixture.bytes, "{name}: the bytes differ");
    }
}

/// The `CURRENT` fixtures of `version`: each one's name, its bytes, and
/// the name of the manifest it names.
fn current_fixtures(version: u32) -> Vec<(String, Vec<u8>, String)> {
    pairs("current", version, "current")
        .into_iter()
        .map(|(name, bytes, sidecar)| {
            let manifest = field(&name, &sidecar, "manifest")
                .as_str()
                .unwrap_or_else(|| panic!("{name}.json: `manifest` isn't a string"))
                .to_owned();
            (name, bytes, manifest)
        })
        .collect()
}

#[test]
fn current_v1_fixtures_name_the_manifest_beside_them() {
    let fixtures = current_fixtures(1);
    assert_eq!(fixtures.len(), 4);
    let dir = Path::new("db");
    for (name, bytes, manifest) in &fixtures {
        let vfs = vfs_with(&dir.join(CURRENT_FILE), bytes);
        let number = read_current(&vfs, dir).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(&manifest_name(number), manifest, "{name}");
    }
}

#[test]
fn current_writes_version_1_byte_for_byte() {
    let dir = Path::new("db");
    for (name, bytes, manifest) in current_fixtures(1) {
        let number = parse_manifest_name(&manifest)
            .unwrap_or_else(|| panic!("{name}.json: {manifest:?} isn't a manifest's name"));
        let vfs = MemVfs::new();
        vfs.create_dir_all(dir)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        write_current(&vfs, dir, number).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(
            contents(&vfs, &dir.join(CURRENT_FILE)) == bytes,
            "{name}: the bytes differ"
        );
    }
}

/// The `IDENTITY` fixtures of `version`: each one's name, its bytes, and
/// the database ID it holds.
fn identity_fixtures(version: u32) -> Vec<(String, Vec<u8>, Id)> {
    pairs("identity", version, "identity")
        .into_iter()
        .map(|(name, bytes, sidecar)| {
            let database = field(&name, &sidecar, "database")
                .as_id()
                .unwrap_or_else(|| panic!("{name}.json: `database` isn't an ID"));
            (name, bytes, database)
        })
        .collect()
}

#[test]
fn identity_v1_fixtures_hold_the_id_beside_them() {
    let fixtures = identity_fixtures(1);
    assert_eq!(fixtures.len(), 3);
    let dir = Path::new("db");
    for (name, bytes, database) in &fixtures {
        let vfs = vfs_with(&dir.join(IDENTITY_FILE), bytes);
        let found = read_identity(&vfs, dir).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(found, *database, "{name}");
    }
}

#[test]
fn identity_writes_version_1_byte_for_byte() {
    let dir = Path::new("db");
    for (name, bytes, database) in identity_fixtures(1) {
        let vfs = MemVfs::new();
        vfs.create_dir_all(dir)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        write_identity(&vfs, dir, database).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(
            contents(&vfs, &dir.join(IDENTITY_FILE)) == bytes,
            "{name}: the bytes differ"
        );
    }
}
