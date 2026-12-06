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

#![expect(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code indexes and counts with known-good values"
)]

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use softshell_codec::framing::{self, BLOCK_BYTES, Damage};
use softshell_core::crc32c::{crc32c, mask};
use softshell_core::error::CoreError;
use softshell_core::id::Id;
use softshell_core::limits::Limits;
use softshell_core::log::{self, Level as LogLevel};
use softshell_core::rng::Pcg32;
use softshell_core::testing::check;
use softshell_platform::error::VfsErrorKind;
use softshell_platform::fault::{DirProfile, FaultVfs};
use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::{OpKind, Vfs};

use super::*;
use crate::key::ValueKind;

const DB: Id = Id::from_u128(0x5EA_D8DB);

fn seq(n: u64) -> Sequence {
    Sequence::new(n).unwrap()
}

fn level(n: u8) -> Level {
    Level::new(n).unwrap()
}

fn dir() -> &'static Path {
    Path::new("db")
}

fn new_vfs() -> MemVfs {
    let vfs = MemVfs::new();
    vfs.create_dir_all(dir()).unwrap();
    vfs
}

/// A file whose smallest key is `keys.0` at the newest sequence number,
/// and whose largest is `keys.1` at the oldest.
fn file(number: u64, keys: (&str, &str), sequences: (u64, u64)) -> FileMeta {
    FileMeta {
        number,
        size: 1000 + number,
        smallest: InternalKey::new(keys.0.as_bytes(), seq(sequences.1), ValueKind::Put),
        largest: InternalKey::new(keys.1.as_bytes(), seq(sequences.0), ValueKind::Delete),
        smallest_sequence: seq(sequences.0),
        largest_sequence: seq(sequences.1),
    }
}

fn read(vfs: &dyn Vfs, path: &Path) -> Vec<u8> {
    let file = vfs.open_read(path).unwrap();
    let mut bytes = vec![0; usize::try_from(file.len()).unwrap()];
    file.read_exact_at(0, &mut bytes).unwrap();
    bytes
}

fn put_file(vfs: &dyn Vfs, path: &Path, bytes: &[u8]) {
    if vfs.file_size(path).is_ok() {
        vfs.remove(path).unwrap();
    }
    vfs.create_new(path).unwrap().append(bytes).unwrap();
}

fn corruption_of<T: fmt::Debug>(
    result: Result<T, StorageError>,
) -> (PathBuf, u64, CorruptionDetail) {
    match result {
        Err(StorageError::Corruption {
            file,
            offset,
            detail,
        }) => (file, offset, detail),
        other => panic!("not corruption: {other:?}"),
    }
}

fn io_kind<T: fmt::Debug>(result: Result<T, StorageError>) -> VfsErrorKind {
    match result {
        Err(StorageError::Io(err)) => err.kind(),
        other => panic!("not an I/O error: {other:?}"),
    }
}

fn decode(record: &[u8]) -> Result<VersionEdit, ManifestError> {
    VersionEdit::decode(record, &Limits::default())
}

/// The edit that sets every field: the counters, the formats, two deletes,
/// and two adds.
fn full_edit() -> VersionEdit {
    let mut edit = VersionEdit::new();
    edit.set_log_number(9);
    edit.set_next_file_number(300);
    edit.set_last_sequence(seq(40));
    edit.set_formats(RecordedFormat::current());
    edit.delete_file(level(1), 5);
    edit.delete_file(Level::ZERO, 3);
    edit.add_file(level(2), file(5, ("k", "m"), (1, 4)));
    edit.add_file(Level::ZERO, file(8, ("ap", "pe"), (31, 40)));
    edit
}

/// A manifest of `records`, framed, with no header check: the header is
/// whatever the first record is.
fn framed(records: &[&[u8]]) -> Vec<u8> {
    let mut writer = framing::Writer::new();
    let mut bytes = Vec::new();
    for record in records {
        writer.append(record, &mut bytes).unwrap();
    }
    bytes
}

fn header() -> [u8; HEADER_BYTES] {
    ManifestHeader { database: DB }.encode()
}

/// The first edit a new manifest of an empty version set holds.
fn first_edit() -> Vec<u8> {
    snapshot_edits(&VersionSet::new())[0].encode()
}

fn replay_bytes(bytes: &[u8]) -> Result<ManifestReplay, StorageError> {
    replay(
        &dir().join("MANIFEST-000002"),
        bytes,
        DB,
        &Limits::default(),
    )
}

// Names.

#[test]
fn manifest_names_have_six_digits_at_least() {
    assert_eq!(manifest_name(5), "MANIFEST-000005");
    assert_eq!(manifest_name(0), "MANIFEST-000000");
    assert_eq!(manifest_name(1_234_567), "MANIFEST-1234567");
    assert_eq!(manifest_name(u64::MAX), "MANIFEST-18446744073709551615");
}

#[test]
fn parse_manifest_name_accepts_only_what_manifest_name_writes() {
    for number in [0, 2, 999_999, 1_000_000, u64::MAX] {
        assert_eq!(parse_manifest_name(&manifest_name(number)), Some(number));
    }
    for name in [
        "MANIFEST-5",
        "MANIFEST-0000005",
        "MANIFEST-",
        "MANIFEST-+00005",
        "MANIFEST-00000a",
        "MANIFEST-000005 ",
        "manifest-000005",
        "MANIFEST000005",
        "000005.sst",
        "MANIFEST-18446744073709551616",
    ] {
        assert_eq!(parse_manifest_name(name), None, "{name}");
    }
}

// The header.

#[test]
fn a_header_is_the_magic_the_version_and_the_id() {
    let id = Id::from_u128(0x0102_0304_0506_0708_090A_0B0C_0D0E_0F10);
    let bytes = ManifestHeader { database: id }.encode();
    let mut expected = b"SMAN\x01\x00\x00\x00".to_vec();
    expected.extend(1..=16_u8);
    assert_eq!(bytes.as_slice(), expected);
    assert_eq!(
        ManifestHeader::decode(&bytes),
        Ok(ManifestHeader { database: id })
    );
}

#[test]
fn a_header_checks_the_magic_then_the_version_then_the_length() {
    let mut bytes = header().to_vec();
    bytes[0] = b'X';
    assert_eq!(
        ManifestHeader::decode(&bytes),
        Err(CorruptionDetail::BadMagic {
            format: Format::Manifest
        })
    );
    // A later version, longer, reports its version.
    let mut later = header().to_vec();
    later[4] = 2;
    later.extend([0; 9]);
    assert_eq!(
        ManifestHeader::decode(&later),
        Err(CorruptionDetail::UnsupportedVersion {
            format: Format::Manifest,
            found: 2
        })
    );
    assert!(matches!(
        ManifestHeader::decode(&header()[..HEADER_BYTES - 1]),
        Err(CorruptionDetail::MalformedHeader(
            CoreError::UnexpectedEnd { offset: 8, .. }
        ))
    ));
    assert!(matches!(
        ManifestHeader::decode(&header()[..2]),
        Err(CorruptionDetail::MalformedHeader(
            CoreError::UnexpectedEnd { offset: 0, .. }
        ))
    ));
    let mut long = header().to_vec();
    long.push(0);
    assert!(matches!(
        ManifestHeader::decode(&long),
        Err(CorruptionDetail::MalformedHeader(
            CoreError::TrailingBytes { .. }
        ))
    ));
}

// Recorded formats.

#[test]
fn recorded_formats_round_trip_through_their_tags() {
    for (tag, format) in (1..=6).zip(RecordedFormat::ALL) {
        assert_eq!(format.tag(), tag);
        assert_eq!(RecordedFormat::from_tag(tag), Some(format));
        assert_eq!(format.version(), 1);
    }
    assert_eq!(RecordedFormat::from_tag(0), None);
    assert_eq!(RecordedFormat::from_tag(7), None);
    assert_eq!(RecordedFormat::from_tag(u8::MAX), None);
    let current = RecordedFormat::current();
    assert_eq!(current.len(), 6);
    assert!(current.values().all(|&version| version == 1));
    let names: Vec<_> = RecordedFormat::ALL
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        names,
        [
            "WAL segment",
            "SST file",
            "manifest",
            "CURRENT file",
            "IDENTITY file",
            "keycode"
        ]
    );
}

#[test]
fn check_formats_wants_every_format_at_this_builds_version() {
    assert_eq!(check_formats(&RecordedFormat::current()), Ok(()));
    let mut later = RecordedFormat::current();
    later.insert(RecordedFormat::Keycode, 2);
    later.remove(&RecordedFormat::Wal);
    // A version that differs is reported before a format left out.
    assert_eq!(
        check_formats(&later),
        Err(ManifestError::UnsupportedFormat {
            format: RecordedFormat::Keycode,
            found: 2
        })
    );
    let mut missing = RecordedFormat::current();
    missing.remove(&RecordedFormat::Identity);
    missing.remove(&RecordedFormat::Sst);
    assert_eq!(
        check_formats(&missing),
        Err(ManifestError::MissingFormat {
            format: RecordedFormat::Sst
        })
    );
    assert_eq!(
        check_formats(&BTreeMap::new()),
        Err(ManifestError::MissingFormat {
            format: RecordedFormat::Wal
        })
    );
}

// Version edits.

#[test]
fn an_edit_encodes_its_fields_in_order() {
    let edit = full_edit();
    let mut expected = vec![
        0x01, 9, // log_number
        0x02, 0xAC, 0x02, // next_file_number 300
        0x03, 40, // last_sequence
        0x04, 6, 1, 1, 2, 1, 3, 1, 4, 1, 5, 1, 6, 1, // formats
        0x05, 0, 3, // delete level 0, file 3
        0x05, 1, 5, // delete level 1, file 5
    ];
    for (at, f) in [
        (0, file(8, ("ap", "pe"), (31, 40))),
        (2, file(5, ("k", "m"), (1, 4))),
    ] {
        expected.push(0x06);
        expected.push(at);
        expected.push(u8::try_from(f.number).unwrap());
        let mut w = ByteWriter::new();
        varint::write_u64(&mut w, f.size);
        expected.extend(w.as_slice());
        expected.push(u8::try_from(f.smallest_sequence.get()).unwrap());
        expected.push(u8::try_from(f.largest_sequence.get()).unwrap());
        for key in [&f.smallest, &f.largest] {
            expected.push(u8::try_from(key.as_bytes().len()).unwrap());
            expected.extend(key.as_bytes());
        }
    }
    assert_eq!(edit.encode(), expected);
    assert_eq!(decode(&expected), Ok(edit));
}

#[test]
fn an_edit_reports_what_it_sets() {
    let empty = VersionEdit::new();
    assert!(empty.is_empty());
    assert_eq!(empty.encode(), Vec::<u8>::new());
    assert_eq!(
        (
            empty.log_number(),
            empty.next_file_number(),
            empty.last_sequence(),
            empty.formats()
        ),
        (None, None, None, None)
    );
    let edit = full_edit();
    assert!(!edit.is_empty());
    assert_eq!(edit.log_number(), Some(9));
    assert_eq!(edit.next_file_number(), Some(300));
    assert_eq!(edit.last_sequence(), Some(seq(40)));
    assert_eq!(edit.formats(), Some(&RecordedFormat::current()));
    let deleted: Vec<_> = edit.deleted_files().collect();
    assert_eq!(deleted, [(Level::ZERO, 3), (level(1), 5)]);
    let added: Vec<_> = edit
        .added_files()
        .map(|(at, file)| (at, file.number))
        .collect();
    assert_eq!(added, [(Level::ZERO, 8), (level(2), 5)]);
    // Each setter alone makes the edit non-empty.
    let mut one = VersionEdit::new();
    one.delete_file(level(6), 1);
    assert!(!one.is_empty());
    // Setting a field or adding a file twice keeps the last value.
    let mut twice = VersionEdit::new();
    twice.set_log_number(1);
    twice.set_log_number(2);
    twice.add_file(Level::ZERO, file(4, ("a", "b"), (1, 2)));
    twice.add_file(Level::ZERO, file(4, ("c", "d"), (1, 2)));
    assert_eq!(twice.log_number(), Some(2));
    let files: Vec<_> = twice.added_files().map(|(_, f)| f.clone()).collect();
    assert_eq!(files, [file(4, ("c", "d"), (1, 2))]);
}

#[test]
fn an_edits_debug_shows_no_key_bytes() {
    let mut edit = VersionEdit::new();
    edit.add_file(Level::ZERO, file(4, ("secret", "secrets"), (1, 2)));
    let shown = format!("{edit:?}");
    assert!(!shown.contains("secret"), "{shown}");
    assert!(shown.contains("smallest_bytes: 14"), "{shown}");
}

/// A random edit, each field set or not.
fn random_edit(rng: &mut Pcg32) -> VersionEdit {
    let mut edit = VersionEdit::new();
    let coin = |rng: &mut Pcg32| rng.range(0..2) == 1;
    if coin(rng) {
        edit.set_log_number(rng.next_u64());
    }
    if coin(rng) {
        edit.set_next_file_number(rng.next_u64() >> rng.range(0..64));
    }
    if coin(rng) {
        edit.set_last_sequence(seq(rng.range(0..Sequence::MAX.get() + 1)));
    }
    if coin(rng) {
        let mut formats = BTreeMap::new();
        for format in RecordedFormat::ALL {
            if rng.range(0..3) > 0 {
                let shift = rng.range(0..32);
                formats.insert(format, rng.next_u32() >> shift);
            }
        }
        edit.set_formats(formats);
    }
    for _ in 0..rng.range(0..4) {
        edit.delete_file(
            level(u8::try_from(rng.range(0..7)).unwrap()),
            rng.next_u64(),
        );
    }
    for _ in 0..rng.range(0..4) {
        let user_key = |rng: &mut Pcg32| {
            let len = rng.range(0..20);
            (0..len)
                .map(|_| u8::try_from(rng.range(0..256)).unwrap())
                .collect::<Vec<u8>>()
        };
        let a = user_key(rng);
        let b = user_key(rng);
        let low = rng.range(0..Sequence::MAX.get());
        let high = rng.range(low..Sequence::MAX.get() + 1);
        let in_range = |rng: &mut Pcg32| seq(rng.range(low..high + 1));
        let kind = |rng: &mut Pcg32| {
            if rng.range(0..2) == 0 {
                ValueKind::Put
            } else {
                ValueKind::Delete
            }
        };
        let mut smallest = InternalKey::new(&a, in_range(rng), kind(rng));
        let mut largest = InternalKey::new(&b, in_range(rng), kind(rng));
        if smallest > largest {
            std::mem::swap(&mut smallest, &mut largest);
        }
        edit.add_file(
            level(u8::try_from(rng.range(0..7)).unwrap()),
            FileMeta {
                number: rng.next_u64(),
                size: rng.next_u64() >> rng.range(0..64),
                smallest,
                largest,
                smallest_sequence: seq(low),
                largest_sequence: seq(high),
            },
        );
    }
    edit
}

#[test]
fn edits_round_trip_and_have_one_encoding() {
    check(
        "edits_round_trip_and_have_one_encoding",
        500,
        random_edit,
        |edit| {
            let bytes = edit.encode();
            if edit.is_empty() {
                return if decode(&bytes) == Err(ManifestError::Empty) {
                    Ok(())
                } else {
                    Err("an empty edit decoded".into())
                };
            }
            let decoded = decode(&bytes).map_err(|err| err.to_string())?;
            if &decoded != edit {
                return Err(format!("decoded {decoded:?}"));
            }
            if decoded.encode() != bytes {
                return Err("re-encoding changed the bytes".into());
            }
            Ok(())
        },
    );
}

#[test]
fn every_prefix_of_an_edit_fails_or_is_the_edit_it_spells() {
    check(
        "every_prefix_of_an_edit_fails_or_is_the_edit_it_spells",
        100,
        random_edit,
        |edit| {
            let bytes = edit.encode();
            for end in 0..bytes.len() {
                if let Ok(prefix) = decode(&bytes[..end])
                    && prefix.encode() != bytes[..end]
                {
                    return Err(format!("prefix of {end} bytes re-encodes differently"));
                }
            }
            Ok(())
        },
    );
}

#[test]
fn decode_rejects_an_empty_record() {
    assert_eq!(decode(&[]), Err(ManifestError::Empty));
}

#[test]
fn decode_rejects_unknown_fields() {
    for tag in [0, 7, 0xFF] {
        assert_eq!(
            decode(&[0x01, 1, tag, 0]),
            Err(ManifestError::UnknownField { tag, offset: 2 })
        );
    }
}

#[test]
fn decode_rejects_fields_out_of_order_or_repeated() {
    let cases: [(&[u8], u8, u64); 6] = [
        (&[0x01, 1, 0x01, 2], 1, 2),
        (&[0x02, 1, 0x01, 2], 1, 2),
        (&[0x05, 0, 1, 0x04, 0], 4, 3),
        (&[0x05, 0, 2, 0x05, 0, 1], 5, 3),
        (&[0x05, 1, 1, 0x05, 0, 9], 5, 3),
        (&[0x05, 0, 1, 0x05, 0, 1], 5, 3),
    ];
    for (record, tag, offset) in cases {
        assert_eq!(
            decode(record),
            Err(ManifestError::OutOfOrder { tag, offset }),
            "{record:?}"
        );
    }
    // A delete after an add.
    let mut add = VersionEdit::new();
    add.add_file(Level::ZERO, file(4, ("a", "b"), (1, 2)));
    let mut record = add.encode();
    let at = u64::try_from(record.len()).unwrap();
    record.extend([0x05, 0, 1]);
    assert_eq!(
        decode(&record),
        Err(ManifestError::OutOfOrder { tag: 5, offset: at })
    );
    // Adds out of order, or repeated.
    for second in [3, 4] {
        let mut later = VersionEdit::new();
        later.add_file(Level::ZERO, file(second, ("a", "b"), (1, 2)));
        let mut record = add.encode();
        record.extend(later.encode());
        assert_eq!(
            decode(&record),
            Err(ManifestError::OutOfOrder { tag: 6, offset: at })
        );
    }
    // Formats out of order, or repeated.
    for formats in [[0x04, 2, 2, 1, 1, 1], [0x04, 2, 3, 1, 3, 1]] {
        assert_eq!(
            decode(&formats),
            Err(ManifestError::OutOfOrder { tag: 4, offset: 4 })
        );
    }
}

#[test]
fn decode_rejects_levels_past_six() {
    assert_eq!(
        decode(&[0x05, 7, 1]),
        Err(ManifestError::BadLevel {
            found: 7,
            offset: 1
        })
    );
    let mut add = VersionEdit::new();
    add.add_file(Level::MAX, file(4, ("a", "b"), (1, 2)));
    let mut record = add.encode();
    record[1] = 0xFF;
    assert_eq!(
        decode(&record),
        Err(ManifestError::BadLevel {
            found: 0xFF,
            offset: 1
        })
    );
}

#[test]
fn decode_rejects_sequence_numbers_past_the_largest() {
    let past = Sequence::MAX.get() + 1;
    let mut w = ByteWriter::new();
    w.write_u8(0x03);
    varint::write_u64(&mut w, past);
    assert_eq!(
        decode(w.as_slice()),
        Err(ManifestError::SequenceOutOfRange {
            found: past,
            offset: 1
        })
    );
    // An added file's largest sequence number.
    let mut w = ByteWriter::new();
    w.write_bytes(&[0x06, 0, 4, 100, 1]);
    varint::write_u64(&mut w, u64::MAX);
    assert_eq!(
        decode(w.as_slice()),
        Err(ManifestError::SequenceOutOfRange {
            found: u64::MAX,
            offset: 5
        })
    );
    // `Sequence::MAX` itself is fine.
    let mut w = ByteWriter::new();
    w.write_u8(0x03);
    varint::write_u64(&mut w, Sequence::MAX.get());
    assert_eq!(
        decode(w.as_slice()).unwrap().last_sequence(),
        Some(Sequence::MAX)
    );
}

#[test]
fn decode_rejects_unknown_formats() {
    for tag in [0, 7] {
        assert_eq!(
            decode(&[0x04, 2, 1, 1, tag, 1]),
            Err(ManifestError::UnknownFormat { tag, offset: 4 })
        );
    }
}

#[test]
fn decode_rejects_malformed_fields() {
    let ends: [(&[u8], u64); 4] = [
        // A varint cut short.
        (&[0x01, 0x80], 1),
        // A field with no payload.
        (&[0x01], 1),
        // More formats than the bytes left can hold.
        (&[0x04, 2, 1, 1], 2),
        // A key longer than the bytes left.
        (&[0x06, 0, 4, 100, 1, 2, 30, 1], 7),
    ];
    for (record, at) in ends {
        let err = decode(record);
        assert!(
            matches!(
                err,
                Err(ManifestError::Malformed(CoreError::UnexpectedEnd { offset, .. })) if offset == at
            ),
            "{record:?}: {err:?}"
        );
    }
    // A varint with a needless zero byte.
    assert_eq!(
        decode(&[0x01, 0x81, 0x00]),
        Err(ManifestError::Malformed(CoreError::VarintNonMinimal {
            offset: 1
        }))
    );
    // A format's version past `u32::MAX`.
    assert_eq!(
        decode(&[0x04, 1, 1, 0x80, 0x80, 0x80, 0x80, 0x10]),
        Err(ManifestError::Malformed(CoreError::VarintOverflow {
            offset: 3,
            bits: 32
        }))
    );
}

/// The record of an edit that adds file 4 at level 0 with these keys and
/// sequence numbers, written as given, unchecked.
fn add_record(smallest: &[u8], largest: &[u8], sequences: (u64, u64)) -> Vec<u8> {
    let mut w = ByteWriter::new();
    w.write_bytes(&[0x06, 0, 4, 100]);
    varint::write_u64(&mut w, sequences.0);
    varint::write_u64(&mut w, sequences.1);
    for key in [smallest, largest] {
        varint::write_len(&mut w, key.len());
        w.write_bytes(key);
    }
    w.into_vec()
}

#[test]
fn decode_rejects_keys_that_are_not_internal_keys() {
    let good = InternalKey::new(b"a", seq(1), ValueKind::Put);
    // Shorter than a trailer.
    assert_eq!(
        decode(&add_record(&[0; 7], good.as_bytes(), (1, 1))),
        Err(ManifestError::NotInternalKey { offset: 6 })
    );
    // An unknown kind in the trailer.
    let mut bad_kind = good.as_bytes().to_vec();
    *bad_kind.last_mut().unwrap() ^= 0x55;
    assert_eq!(
        decode(&add_record(good.as_bytes(), &bad_kind, (1, 1))),
        Err(ManifestError::NotInternalKey { offset: 16 })
    );
}

#[test]
fn decode_rejects_files_whose_keys_and_sequences_disagree() {
    let key = |user: &[u8], n| InternalKey::new(user, seq(n), ValueKind::Put);
    let cases = [
        // The smallest key after the largest.
        (key(b"b", 5), key(b"a", 5), (5, 5)),
        // The same user key, older first.
        (key(b"a", 4), key(b"a", 5), (4, 5)),
        // A key's sequence number outside the file's range.
        (key(b"a", 6), key(b"b", 5), (5, 5)),
        (key(b"a", 5), key(b"b", 4), (5, 5)),
        // A range whose smallest is past its largest.
        (key(b"a", 5), key(b"b", 5), (6, 5)),
    ];
    for (smallest, largest, sequences) in cases {
        assert_eq!(
            decode(&add_record(
                smallest.as_bytes(),
                largest.as_bytes(),
                sequences
            )),
            Err(ManifestError::BadFile {
                number: 4,
                offset: 1
            }),
            "{smallest:?} {largest:?} {sequences:?}"
        );
    }
    // One key may be both the smallest and the largest.
    let only = key(b"a", 5);
    assert!(decode(&add_record(only.as_bytes(), only.as_bytes(), (5, 5))).is_ok());
}

#[test]
fn decode_checks_each_user_key_against_the_limit() {
    let mut limits = Limits::default();
    limits.max_key_bytes = 3;
    let fits = InternalKey::new(b"abc", seq(1), ValueKind::Put);
    let over = InternalKey::new(b"abcd", seq(1), ValueKind::Put);
    assert!(
        VersionEdit::decode(
            &add_record(fits.as_bytes(), fits.as_bytes(), (1, 1)),
            &limits
        )
        .is_ok()
    );
    let err = VersionEdit::decode(
        &add_record(fits.as_bytes(), over.as_bytes(), (1, 1)),
        &limits,
    )
    .unwrap_err();
    assert_eq!(
        err,
        ManifestError::TooLarge {
            what: Measure::Key,
            max: 3,
            found: 4,
            offset: 18
        }
    );
    assert!(err.is_limit());
    assert!(!ManifestError::Empty.is_limit());
}

#[test]
fn manifest_errors_say_what_is_wrong_without_key_bytes() {
    let cases = [
        (ManifestError::Empty, "a version edit has no fields".to_string()),
        (
            ManifestError::Malformed(CoreError::TrailingBytes {
                offset: 3,
                count: 1,
            }),
            "a version edit is malformed, at an offset within its record".to_string(),
        ),
        (
            ManifestError::UnknownField { tag: 7, offset: 3 },
            "the field at offset 3 of a version edit has tag 7; this build reads 1 to 6".to_string(),
        ),
        (
            ManifestError::OutOfOrder { tag: 1, offset: 2 },
            "the field with tag 1 at offset 2 of a version edit is out of order or repeated"
                .to_string(),
        ),
        (
            ManifestError::BadLevel { found: 7, offset: 4 },
            "level 7, at offset 4 of a version edit, is past the last level, 6".to_string(),
        ),
        (
            ManifestError::SequenceOutOfRange {
                found: 1 << 56,
                offset: 1,
            },
            format!(
                "sequence number {}, at offset 1 of a version edit, is past the largest, {}",
                1_u64 << 56,
                (1_u64 << 56) - 1
            ),
        ),
        (
            ManifestError::UnknownFormat { tag: 9, offset: 4 },
            "format 9, at offset 4 of a version edit, isn't one this build knows".to_string(),
        ),
        (
            ManifestError::NotInternalKey { offset: 6 },
            "the key at offset 6 of a version edit isn't an internal key".to_string(),
        ),
        (
            ManifestError::BadFile { number: 4, offset: 1 },
            "SST file 4, added at offset 1 of a version edit, has keys and sequence numbers that disagree".to_string(),
        ),
        (
            ManifestError::TooLarge {
                what: Measure::Key,
                max: 3,
                found: 4,
                offset: 17,
            },
            "a key of 4 bytes at offset 17 of a version edit is over the limit of 3 bytes"
                .to_string(),
        ),
        (
            ManifestError::NoSuchFile {
                level: level(1),
                number: 5,
            },
            "a version edit deletes SST file 5 from level 1, where it isn't live".to_string(),
        ),
        (
            ManifestError::DuplicateFile {
                level: level(2),
                number: 5,
            },
            "a version edit adds SST file 5 at level 2, but a live file has that number".to_string(),
        ),
        (
            ManifestError::SequencePastLast {
                number: 4,
                largest: seq(12),
                last: seq(11),
            },
            "a version edit adds SST file 4, which holds sequence number 12, past the last one recorded, 11".to_string(),
        ),
        (
            ManifestError::Overlap {
                level: level(3),
                number: 6,
            },
            "a version edit adds SST file 6 at level 3, where it shares a key with another file"
                .to_string(),
        ),
        (
            ManifestError::UnsupportedFormat {
                format: RecordedFormat::Sst,
                found: 2,
            },
            "the database uses SST file format version 2; this build reads version 1".to_string(),
        ),
        (
            ManifestError::MissingFormat {
                format: RecordedFormat::Keycode,
            },
            "the manifest's `formats` leaves out the keycode format".to_string(),
        ),
        (
            ManifestError::MissingField(Field::LastSequence),
            "no version edit sets `last_sequence`".to_string(),
        ),
    ];
    for (err, message) in cases {
        assert_eq!(err.to_string(), message);
        assert_eq!(
            err.source().is_some(),
            matches!(err, ManifestError::Malformed(_)),
            "{err:?}"
        );
    }
    let fields: Vec<_> = [
        Field::LogNumber,
        Field::NextFileNumber,
        Field::LastSequence,
        Field::Formats,
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    assert_eq!(
        fields,
        [
            "`log_number`",
            "`next_file_number`",
            "`last_sequence`",
            "`formats`"
        ]
    );
}

// Snapshots.

/// A version set with files at three levels and every counter set.
fn populated() -> VersionSet {
    let mut set = VersionSet::new();
    let mut edit = VersionEdit::new();
    edit.set_log_number(12);
    edit.set_next_file_number(15);
    edit.set_last_sequence(seq(40));
    edit.add_file(Level::ZERO, file(13, ("a", "c"), (31, 40)));
    edit.add_file(Level::ZERO, file(11, ("b", "d"), (21, 30)));
    edit.add_file(level(5), file(2, ("e", "f"), (1, 20)));
    set.apply(&edit).unwrap();
    set
}

#[test]
fn a_snapshot_rebuilds_the_same_version_set() {
    let set = populated();
    let edits = snapshot_edits(&set);
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].formats(), Some(&RecordedFormat::current()));
    let mut rebuilt = VersionSet::new();
    rebuilt.apply(&edits[0]).unwrap();
    assert_eq!(rebuilt, set);

    let empty = snapshot_edits(&VersionSet::new());
    assert_eq!(empty.len(), 1);
    assert_eq!(empty[0].added_files().count(), 0);
    assert_eq!(empty[0].next_file_number(), Some(1));
}

/// A version set of `count` level-0 files, each with two keys of the
/// largest size the default limits allow.
fn many_large_files(count: u64) -> VersionSet {
    let max = Limits::default().max_key_bytes;
    let mut set = VersionSet::new();
    let mut edit = VersionEdit::new();
    edit.set_last_sequence(seq(count));
    for number in 1..=count {
        let user = |tag: u8| {
            let mut key = vec![tag; max];
            key[..8].copy_from_slice(&number.to_be_bytes());
            key
        };
        edit.add_file(
            Level::ZERO,
            FileMeta {
                number,
                size: 1,
                smallest: InternalKey::new(&user(0), seq(number), ValueKind::Put),
                largest: InternalKey::new(&user(1), seq(number), ValueKind::Put),
                smallest_sequence: seq(number),
                largest_sequence: seq(number),
            },
        );
    }
    set.apply(&edit).unwrap();
    set
}

#[test]
fn a_large_snapshot_splits_into_edits_of_one_mebibyte_at_most() {
    let set = many_large_files(150);
    let edits = snapshot_edits(&set);
    assert_eq!(edits.len(), 3);
    let mut rebuilt = VersionSet::new();
    for edit in &edits {
        assert!(
            edit.encode().len() <= SNAPSHOT_EDIT_BYTES,
            "{}",
            edit.encode().len()
        );
        rebuilt.apply(edit).unwrap();
    }
    assert_eq!(rebuilt, set);
    // Only the first carries the counters and the formats.
    assert!(edits[0].formats().is_some());
    assert!(edits[1..].iter().all(|edit| edit.formats().is_none()
        && edit.log_number().is_none()
        && edit.next_file_number().is_none()
        && edit.last_sequence().is_none()));
}

// The writer and the reader.

#[test]
fn a_new_manifest_replays_to_the_version_set_it_was_made_from() {
    let vfs = new_vfs();
    let set = populated();
    let writer = ManifestWriter::create(&vfs, dir(), 16, DB, &set).unwrap();
    assert_eq!(writer.number(), 16);
    assert_eq!(writer.path(), dir().join("MANIFEST-000016"));
    let size = writer.size();
    assert_eq!(vfs.file_size(writer.path()).unwrap(), size);
    // `join` puts the OS's separator in the path, `\` on Windows, so the
    // expected path is joined the same way.
    assert_eq!(
        format!("{writer:?}"),
        format!(
            "ManifestWriter {{ path: {:?}, number: 16, size: {size}, .. }}",
            dir().join("MANIFEST-000016")
        )
    );
    let replayed = read_manifest(&vfs, writer.path(), DB, &Limits::default()).unwrap();
    assert_eq!(
        replayed,
        ManifestReplay {
            versions: set,
            edits: 1,
            torn: None
        }
    );
}

#[test]
fn appended_edits_replay_in_order() {
    let vfs = new_vfs();
    let mut set = VersionSet::new();
    let mut writer = ManifestWriter::create(&vfs, dir(), 2, DB, &set).unwrap();
    let mut flush = VersionEdit::new();
    flush.set_log_number(3);
    flush.set_next_file_number(5);
    flush.set_last_sequence(seq(10));
    flush.add_file(Level::ZERO, file(4, ("a", "z"), (1, 10)));
    let mut compact = VersionEdit::new();
    compact.delete_file(Level::ZERO, 4);
    compact.add_file(level(1), file(4, ("a", "z"), (1, 10)));
    for edit in [&flush, &compact] {
        let before = writer.size();
        writer.append(edit).unwrap();
        assert!(writer.size() > before);
        set.apply(edit).unwrap();
    }
    let replayed = read_manifest(&vfs, writer.path(), DB, &Limits::default()).unwrap();
    assert_eq!(replayed.versions, set);
    assert_eq!(replayed.edits, 3);
    assert_eq!(replayed.torn, None);
    assert_eq!(replayed.versions.current().level_of(4), Some(level(1)));
}

#[test]
fn a_large_manifest_replays_across_its_snapshot_edits() {
    let vfs = new_vfs();
    let set = many_large_files(150);
    let writer = ManifestWriter::create(&vfs, dir(), 200, DB, &set).unwrap();
    let replayed = read_manifest(&vfs, writer.path(), DB, &Limits::default()).unwrap();
    assert_eq!(replayed.versions, set);
    assert_eq!(replayed.edits, 3);
}

#[test]
fn create_never_replaces_a_manifest() {
    let vfs = new_vfs();
    ManifestWriter::create(&vfs, dir(), 2, DB, &VersionSet::new()).unwrap();
    assert_eq!(
        io_kind(ManifestWriter::create(
            &vfs,
            dir(),
            2,
            DB,
            &VersionSet::new()
        )),
        VfsErrorKind::Io(io::ErrorKind::AlreadyExists)
    );
}

#[test]
fn create_syncs_the_file_and_the_directory() {
    for op in [OpKind::SyncData, OpKind::SyncDir, OpKind::Append] {
        let vfs = FaultVfs::new(new_vfs(), DirProfile::Unix);
        vfs.fail_at(op, 1, io::ErrorKind::Other);
        let result = ManifestWriter::create(&vfs, dir(), 2, DB, &VersionSet::new());
        assert_eq!(
            io_kind(result),
            VfsErrorKind::Io(io::ErrorKind::Other),
            "{op:?}"
        );
    }
}

#[test]
fn append_reports_a_failed_sync() {
    let vfs = FaultVfs::new(new_vfs(), DirProfile::Unix);
    let mut writer = ManifestWriter::create(&vfs, dir(), 2, DB, &VersionSet::new()).unwrap();
    vfs.fail_at(OpKind::SyncData, 1, io::ErrorKind::Other);
    let mut edit = VersionEdit::new();
    edit.set_log_number(3);
    assert_eq!(
        io_kind(writer.append(&edit)),
        VfsErrorKind::Io(io::ErrorKind::Other)
    );
}

#[test]
fn append_refuses_an_edit_past_the_framings_limit() {
    let vfs = new_vfs();
    let mut writer = ManifestWriter::create(&vfs, dir(), 2, DB, &VersionSet::new()).unwrap();
    let size = writer.size();
    let half = framing::MAX_RECORD_BYTES / 2;
    let mut edit = VersionEdit::new();
    edit.add_file(
        Level::ZERO,
        FileMeta {
            number: 4,
            size: 1,
            smallest: InternalKey::new(&vec![0; half], seq(1), ValueKind::Put),
            largest: InternalKey::new(&vec![1; half], seq(1), ValueKind::Put),
            smallest_sequence: seq(1),
            largest_sequence: seq(1),
        },
    );
    let found = edit.encode().len();
    match writer.append(&edit) {
        Err(StorageError::Limit {
            what: Measure::Manifest,
            max,
            found: reported,
            location: None,
        }) => {
            assert_eq!(max, u64::try_from(framing::MAX_RECORD_BYTES).unwrap());
            assert_eq!(reported, u64::try_from(found).unwrap());
        }
        other => panic!("not a limit error: {other:?}"),
    }
    assert_eq!(writer.size(), size);
    assert_eq!(vfs.file_size(writer.path()).unwrap(), size);
}

#[test]
fn replay_drops_a_torn_last_edit_and_logs_it() {
    let vfs = new_vfs();
    let mut writer = ManifestWriter::create(&vfs, dir(), 2, DB, &VersionSet::new()).unwrap();
    let synced = writer.size();
    let mut edit = VersionEdit::new();
    edit.set_log_number(7);
    writer.append(&edit).unwrap();
    let path = writer.path().to_path_buf();
    drop(writer);
    let whole = read(&vfs, &path);
    let cut = &whole[..whole.len() - 1];
    put_file(&vfs, &path, cut);
    let cut_len = u64::try_from(cut.len()).unwrap();

    let (result, logs) = log::capture(|| read_manifest(&vfs, &path, DB, &Limits::default()));
    let replayed = result.unwrap();
    assert_eq!(
        replayed.torn,
        Some(TornEdit {
            offset: synced,
            bytes: cut_len - synced
        })
    );
    assert_eq!(replayed.edits, 1);
    assert_eq!(replayed.versions.log_number(), 0);
    let logs: Vec<_> = logs
        .iter()
        .map(|entry| (entry.level, entry.target.as_str(), entry.message.clone()))
        .collect();
    assert_eq!(
        logs,
        [(
            LogLevel::Warn,
            "softshell_storage::manifest",
            format!(
                "manifest {} ends in a torn edit at offset {synced}: replay dropped its last {} bytes",
                path.display(),
                cut_len - synced
            )
        )]
    );
}

#[test]
fn replay_reports_damage_before_the_last_block_as_corruption() {
    let vfs = new_vfs();
    // Big enough to span several blocks.
    let set = many_large_files(10);
    let writer = ManifestWriter::create(&vfs, dir(), 2, DB, &set).unwrap();
    let path = writer.path().to_path_buf();
    drop(writer);
    let mut bytes = read(&vfs, &path);
    assert!(bytes.len() > 2 * BLOCK_BYTES);
    bytes[BLOCK_BYTES + 100] ^= 1;
    let (file, offset, detail) = corruption_of(replay(&path, &bytes, DB, &Limits::default()));
    assert_eq!(file, path);
    assert_eq!(offset, u64::try_from(BLOCK_BYTES).unwrap());
    assert_eq!(detail, CorruptionDetail::Framing(Damage::BadChecksum));
}

#[test]
fn replay_reports_any_damage_to_the_header_as_corruption() {
    let path = dir().join("MANIFEST-000002");
    let bytes = framed(&[&header(), &first_edit()]);
    // Cut inside the header: a torn tail anywhere else.
    assert_eq!(
        corruption_of(replay_bytes(&bytes[..10])),
        (path.clone(), 0, CorruptionDetail::Framing(Damage::CutOff))
    );
    assert_eq!(
        corruption_of(replay_bytes(&[])),
        (path.clone(), 0, CorruptionDetail::MissingHeader)
    );
    let mut bad_magic = header();
    bad_magic[3] = b'X';
    assert_eq!(
        corruption_of(replay_bytes(&framed(&[&bad_magic, &first_edit()]))),
        (
            path.clone(),
            0,
            CorruptionDetail::BadMagic {
                format: Format::Manifest
            }
        )
    );
    let other = ManifestHeader {
        database: Id::from_u128(7),
    }
    .encode();
    assert_eq!(
        corruption_of(replay_bytes(&framed(&[&other, &first_edit()]))),
        (
            path,
            0,
            CorruptionDetail::ForeignDatabase {
                expected: DB,
                found: Id::from_u128(7)
            }
        )
    );
}

#[test]
fn replay_reports_a_bad_edit_at_its_records_offset() {
    let path = dir().join("MANIFEST-000002");
    let first = first_edit();
    let at = u64::try_from(framing::HEADER_BYTES * 2 + HEADER_BYTES + first.len()).unwrap();
    // An edit that doesn't decode.
    assert_eq!(
        corruption_of(replay_bytes(&framed(&[&header(), &first, &[0x09]]))),
        (
            path.clone(),
            at,
            CorruptionDetail::Manifest(ManifestError::UnknownField { tag: 9, offset: 0 })
        )
    );
    // An edit that doesn't apply.
    let mut delete = VersionEdit::new();
    delete.delete_file(Level::ZERO, 9);
    assert_eq!(
        corruption_of(replay_bytes(&framed(&[
            &header(),
            &first,
            &delete.encode()
        ]))),
        (
            path.clone(),
            at,
            CorruptionDetail::Manifest(ManifestError::NoSuchFile {
                level: Level::ZERO,
                number: 9
            })
        )
    );
    // Formats of a later build.
    let mut later = VersionEdit::new();
    let mut formats = RecordedFormat::current();
    formats.insert(RecordedFormat::Manifest, 2);
    later.set_formats(formats);
    assert_eq!(
        corruption_of(replay_bytes(&framed(&[&header(), &first, &later.encode()]))),
        (
            path,
            at,
            CorruptionDetail::Manifest(ManifestError::UnsupportedFormat {
                format: RecordedFormat::Manifest,
                found: 2
            })
        )
    );
}

#[test]
fn replay_needs_every_field_set() {
    let path = dir().join("MANIFEST-000002");
    let full = snapshot_edits(&VersionSet::new()).remove(0);
    let fields = [
        Field::LogNumber,
        Field::NextFileNumber,
        Field::LastSequence,
        Field::Formats,
    ];
    for (skip, field) in fields.into_iter().enumerate() {
        let mut edit = VersionEdit::new();
        if skip != 0 {
            edit.set_log_number(full.log_number().unwrap());
        }
        if skip != 1 {
            edit.set_next_file_number(full.next_file_number().unwrap());
        }
        if skip != 2 {
            edit.set_last_sequence(full.last_sequence().unwrap());
        }
        if skip != 3 {
            edit.set_formats(full.formats().unwrap().clone());
        }
        let bytes = framed(&[&header(), &edit.encode()]);
        assert_eq!(
            corruption_of(replay_bytes(&bytes)),
            (
                path.clone(),
                u64::try_from(bytes.len()).unwrap(),
                CorruptionDetail::Manifest(ManifestError::MissingField(field))
            )
        );
    }
    // A header alone sets nothing.
    assert_eq!(
        corruption_of(replay_bytes(&framed(&[&header()]))).2,
        CorruptionDetail::Manifest(ManifestError::MissingField(Field::LogNumber))
    );
    // Fields may come from different edits.
    let mut counters = full.clone();
    counters.set_formats(BTreeMap::new());
    let mut split = VersionEdit::new();
    split.set_log_number(0);
    let mut rest = VersionEdit::new();
    rest.set_next_file_number(1);
    rest.set_last_sequence(Sequence::ZERO);
    rest.set_formats(RecordedFormat::current());
    let replayed = replay_bytes(&framed(&[&header(), &split.encode(), &rest.encode()])).unwrap();
    assert_eq!(replayed.versions, VersionSet::new());
    assert_eq!(replayed.edits, 2);
}

#[test]
fn replay_reports_a_key_over_the_limit_as_a_limit_error() {
    let path = dir().join("MANIFEST-000002");
    let first = first_edit();
    let mut add = VersionEdit::new();
    add.set_last_sequence(seq(1));
    add.add_file(Level::ZERO, file(4, ("abcd", "abcd"), (1, 1)));
    let bytes = framed(&[&header(), &first, &add.encode()]);
    let mut limits = Limits::default();
    limits.max_key_bytes = 3;
    let at = u64::try_from(framing::HEADER_BYTES * 2 + HEADER_BYTES + first.len()).unwrap();
    match replay(&path, &bytes, DB, &limits) {
        Err(StorageError::Limit {
            what: Measure::Key,
            max: 3,
            found: 4,
            location: Some(location),
        }) => assert_eq!(
            location,
            Location {
                file: path,
                offset: at
            }
        ),
        other => panic!("not a limit error: {other:?}"),
    }
}

#[test]
fn read_manifest_reports_a_missing_file_as_corruption() {
    let vfs = new_vfs();
    let path = dir().join("MANIFEST-000009");
    assert_eq!(
        corruption_of(read_manifest(&vfs, &path, DB, &Limits::default())),
        (path, 0, CorruptionDetail::MissingFile)
    );
}

#[test]
fn read_manifest_refuses_a_file_past_the_largest_before_reading_it() {
    let vfs = new_vfs();
    let path = dir().join("MANIFEST-000002");
    let mut file = vfs.create_new(&path).unwrap();
    let chunk = vec![0; 1 << 20];
    let mut len = 0;
    while len < MAX_MANIFEST_BYTES {
        file.append(&chunk).unwrap();
        len += u64::try_from(chunk.len()).unwrap();
    }
    file.append(&[0]).unwrap();
    drop(file);
    match read_manifest(&vfs, &path, DB, &Limits::default()) {
        Err(StorageError::Limit {
            what: Measure::Manifest,
            max: MAX_MANIFEST_BYTES,
            found,
            location: Some(location),
        }) => {
            assert_eq!(found, MAX_MANIFEST_BYTES + 1);
            assert_eq!(
                location,
                Location {
                    file: path,
                    offset: 0
                }
            );
        }
        other => panic!("not a limit error: {other:?}"),
    }
}

// CURRENT.

#[test]
fn current_is_three_lines_with_a_checksum() {
    let bytes = encode_current(2);
    let body = b"softshell CURRENT 1\nMANIFEST-000002\n";
    let mut expected = body.to_vec();
    expected.extend(format!("crc32c={:08x}\n", crc32c(body)).bytes());
    assert_eq!(bytes, expected);
    assert_eq!(decode_current(&bytes), Ok(2));
    let longest = encode_current(u64::MAX);
    assert_eq!(longest.len(), 66);
    assert!(longest.len() <= MAX_CURRENT_BYTES);
    assert_eq!(decode_current(&longest), Ok(u64::MAX));
}

/// A `CURRENT` file of `first` and `second` lines, with a correct
/// checksum line.
fn current_of(first: &str, second: &[u8]) -> Vec<u8> {
    let mut body = format!("{first}\n").into_bytes();
    body.extend(second);
    body.push(b'\n');
    let mut bytes = body.clone();
    bytes.extend(format!("crc32c={:08x}\n", crc32c(&body)).bytes());
    bytes
}

#[test]
fn current_checks_the_first_line_first() {
    for first in [
        "",
        "softshell CURRENT",
        "softshell CURRENT ",
        "softshell CURRENT 01",
        "softshell CURRENT +1",
        "softshell CURRENT 1 ",
        "softshell current 1",
        "softshell CURRENT 4294967296",
    ] {
        assert_eq!(
            decode_current(&current_of(first, b"MANIFEST-000002")),
            Err(CurrentError::FirstLine),
            "{first:?}"
        );
    }
    // No line at all.
    assert_eq!(decode_current(b""), Err(CurrentError::FirstLine));
    assert_eq!(
        decode_current(b"softshell CURRENT 1"),
        Err(CurrentError::FirstLine)
    );
    // A later version, whatever follows.
    let mut later = b"softshell CURRENT 2\n".to_vec();
    later.extend([b'x'; 300]);
    assert_eq!(
        decode_current(&later),
        Err(CurrentError::UnsupportedVersion { found: 2 })
    );
    assert_eq!(
        decode_current(b"softshell CURRENT 0\n"),
        Err(CurrentError::UnsupportedVersion { found: 0 })
    );
}

#[test]
fn current_must_be_three_lines_of_at_most_128_bytes() {
    let good = encode_current(2);
    let mut long = good.clone();
    long.resize(MAX_CURRENT_BYTES + 1, b'\n');
    assert_eq!(decode_current(&long), Err(CurrentError::Layout));
    let mut four = good.clone();
    four.push(b'\n');
    assert_eq!(decode_current(&four), Err(CurrentError::Layout));
    assert_eq!(
        decode_current(&good[..good.len() - 1]),
        Err(CurrentError::Layout)
    );
    assert_eq!(
        decode_current(b"softshell CURRENT 1\nMANIFEST-000002\n"),
        Err(CurrentError::Layout)
    );
    assert_eq!(
        decode_current(b"softshell CURRENT 1\nMANIFEST-000002"),
        Err(CurrentError::Layout)
    );
}

#[test]
fn current_checks_the_checksum_line_then_the_checksum() {
    let body = "softshell CURRENT 1\nMANIFEST-000002\n";
    for line in [
        "crc32c=1234567",
        "crc32c=123456789",
        "crc32c=ABCDEF01",
        "crc32c=1234567g",
        "crc32c 12345678",
        "CRC32C=12345678",
        "",
    ] {
        let bytes = format!("{body}{line}\n");
        assert_eq!(
            decode_current(bytes.as_bytes()),
            Err(CurrentError::ChecksumLine),
            "{line:?}"
        );
    }
    let computed = crc32c(body.as_bytes());
    let stored = computed ^ 1;
    let bytes = format!("{body}crc32c={stored:08x}\n");
    assert_eq!(
        decode_current(bytes.as_bytes()),
        Err(CurrentError::ChecksumMismatch { stored, computed })
    );
    // A damaged name is caught by the checksum before the name.
    let mut damaged = encode_current(2);
    damaged[25] = b'?';
    assert!(matches!(
        decode_current(&damaged),
        Err(CurrentError::ChecksumMismatch { .. })
    ));
}

#[test]
fn current_names_a_manifest_as_manifest_name_writes_it() {
    for name in [
        &b"MANIFEST-2"[..],
        b"MANIFEST-0000002",
        b"000002.sst",
        b"",
        b"MANIFEST-\xFF00002",
    ] {
        assert_eq!(
            decode_current(&current_of("softshell CURRENT 1", name)),
            Err(CurrentError::ManifestName),
            "{name:?}"
        );
    }
}

#[test]
fn current_errors_say_what_is_wrong() {
    let cases = [
        (
            CurrentError::FirstLine,
            "the first line isn't `softshell CURRENT` and a version number",
        ),
        (
            CurrentError::UnsupportedVersion { found: 2 },
            "the file is CURRENT format version 2; this build reads version 1",
        ),
        (
            CurrentError::Layout,
            "the file isn't three lines of at most 128 bytes in all",
        ),
        (
            CurrentError::ChecksumLine,
            "the third line isn't `crc32c=` and eight lowercase hexadecimal digits",
        ),
        (
            CurrentError::ChecksumMismatch {
                stored: 0xAB,
                computed: 0x0102_0304,
            },
            "the stored checksum 000000ab doesn't match 01020304, the checksum of the first two lines",
        ),
        (
            CurrentError::ManifestName,
            "the second line isn't a manifest's file name",
        ),
    ];
    for (err, message) in cases {
        assert_eq!(err.to_string(), message);
        assert!(err.source().is_none());
    }
}

#[test]
fn write_current_replaces_current_durably() {
    let vfs = new_vfs();
    let path = dir().join(CURRENT_FILE);
    assert_eq!(
        corruption_of(read_current(&vfs, dir())),
        (path.clone(), 0, CorruptionDetail::MissingFile)
    );
    write_current(&vfs, dir(), 2).unwrap();
    assert_eq!(read_current(&vfs, dir()).unwrap(), 2);
    write_current(&vfs, dir(), 9).unwrap();
    assert_eq!(read_current(&vfs, dir()).unwrap(), 9);
    assert_eq!(read(&vfs, &path), encode_current(9));
    assert_eq!(
        vfs.list_dir(&dir().join("tmp")).unwrap(),
        Vec::<std::ffi::OsString>::new()
    );
    // A stale `tmp/CURRENT` stops the write: open empties `tmp/` first.
    put_file(&vfs, &dir().join("tmp").join(CURRENT_FILE), b"stale");
    assert_eq!(
        io_kind(write_current(&vfs, dir(), 10)),
        VfsErrorKind::Io(io::ErrorKind::AlreadyExists)
    );
    assert_eq!(read_current(&vfs, dir()).unwrap(), 9);
}

#[test]
fn read_current_reports_a_bad_file_as_corruption_and_reads_little() {
    let vfs = new_vfs();
    let path = dir().join(CURRENT_FILE);
    put_file(
        &vfs,
        &path,
        b"softshell CURRENT 1\nMANIFEST-000002\ncrc32c=00000000\n",
    );
    assert!(matches!(
        corruption_of(read_current(&vfs, dir())),
        (file, 0, CorruptionDetail::Current(CurrentError::ChecksumMismatch { .. })) if file == path
    ));
    // A huge file is read only as far as the limit.
    let mut huge = encode_current(2);
    huge.resize(1 << 20, b'x');
    put_file(&vfs, &path, &huge);
    assert_eq!(
        corruption_of(read_current(&vfs, dir())),
        (path, 0, CorruptionDetail::Current(CurrentError::Layout))
    );
}

// IDENTITY.

#[test]
fn identity_is_the_magic_the_version_the_id_and_a_checksum() {
    let id = Id::from_u128(0x0102_0304_0506_0708_090A_0B0C_0D0E_0F10);
    let bytes = encode_identity(id);
    let mut expected = b"SIDN\x01\x00\x00\x00".to_vec();
    expected.extend(1..=16_u8);
    let checksum = mask(crc32c(&expected));
    expected.extend(checksum.to_le_bytes());
    assert_eq!(bytes.as_slice(), expected);
    assert_eq!(decode_identity(&bytes), Ok(id));
}

#[test]
fn identity_checks_the_magic_the_version_the_length_then_the_checksum() {
    let good = encode_identity(DB);
    let mut magic = good;
    magic[0] = b's';
    assert_eq!(
        decode_identity(&magic),
        Err(CorruptionDetail::BadMagic {
            format: Format::Identity
        })
    );
    let mut later = good.to_vec();
    later[4] = 2;
    later.extend([0; 20]);
    assert_eq!(
        decode_identity(&later),
        Err(CorruptionDetail::UnsupportedVersion {
            format: Format::Identity,
            found: 2
        })
    );
    assert!(matches!(
        decode_identity(&good[..IDENTITY_BYTES - 1]),
        Err(CorruptionDetail::MalformedFile(CoreError::UnexpectedEnd {
            offset: 24,
            ..
        }))
    ));
    assert!(matches!(
        decode_identity(&[]),
        Err(CorruptionDetail::MalformedFile(CoreError::UnexpectedEnd {
            offset: 0,
            ..
        }))
    ));
    let mut long = good.to_vec();
    long.push(0);
    assert!(matches!(
        decode_identity(&long),
        Err(CorruptionDetail::MalformedFile(
            CoreError::TrailingBytes { .. }
        ))
    ));
    for at in [8, 23, 24, 27] {
        let mut flipped = good;
        flipped[at] ^= 0x10;
        assert_eq!(
            decode_identity(&flipped),
            Err(CorruptionDetail::BadChecksum),
            "{at}"
        );
    }
}

#[test]
fn write_identity_then_read_identity_gives_the_id() {
    let vfs = new_vfs();
    let path = dir().join(IDENTITY_FILE);
    assert_eq!(
        corruption_of(read_identity(&vfs, dir())),
        (path.clone(), 0, CorruptionDetail::MissingFile)
    );
    write_identity(&vfs, dir(), DB).unwrap();
    assert_eq!(read_identity(&vfs, dir()).unwrap(), DB);
    assert_eq!(read(&vfs, &path), encode_identity(DB));
    // A huge file is read only as far as 64 bytes.
    let mut huge = encode_identity(DB).to_vec();
    huge.resize(1 << 20, 0);
    put_file(&vfs, &path, &huge);
    assert!(matches!(
        corruption_of(read_identity(&vfs, dir())),
        (file, 0, CorruptionDetail::MalformedFile(CoreError::TrailingBytes { .. })) if file == path
    ));
}
