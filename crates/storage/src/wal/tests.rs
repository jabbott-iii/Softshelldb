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
    reason = "test code indexes with known-good values"
)]

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

use softshell_codec::framing::{self, BLOCK_BYTES, Damage, FilePosition};
use softshell_core::error::CoreError;
use softshell_core::id::Id;
use softshell_core::limits::Limits;
use softshell_core::log::{self, Level};
use softshell_core::rng::Pcg32;
use softshell_core::testing::check_sized;
use softshell_platform::error::VfsErrorKind;
use softshell_platform::fault::{DirProfile, FaultVfs, Tear};
use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::{OpKind, Vfs};

use super::*;
use crate::batch::MAX_BATCH_BYTES;

/// The database the tests replay.
const DB: Id = Id::from_u128(0x5EA5_4E11);

/// Another database.
const OTHER: Id = Id::from_u128(0x0BAD);

/// What a replay returns, the batches it applied, and its last sequence
/// number.
type Replayed = (
    Result<Option<TornTail>, StorageError>,
    Vec<(Sequence, WriteBatch)>,
    Sequence,
);

fn dir() -> &'static Path {
    Path::new("db")
}

fn path(number: u64) -> PathBuf {
    dir().join(segment_name(number))
}

fn seq(n: u64) -> Sequence {
    Sequence::new(n).unwrap()
}

fn header(number: u64) -> SegmentHeader {
    SegmentHeader {
        database: DB,
        number,
    }
}

/// A `MemVfs` with the database's directory.
fn mem() -> MemVfs {
    let vfs = MemVfs::new();
    vfs.create_dir_all(dir()).unwrap();
    vfs
}

/// `count` puts of `k0`, `k1`, … with values of `value_len` bytes.
fn puts(count: usize, value_len: usize) -> WriteBatch {
    let mut batch = WriteBatch::new(MAX_BATCH_BYTES, &Limits::default());
    for i in 0..count {
        batch
            .put(format!("k{i}").as_bytes(), &vec![b'v'; value_len])
            .unwrap();
    }
    batch
}

/// `records`, framed the way a segment frames them.
fn framed(records: &[&[u8]]) -> Vec<u8> {
    let mut writer = framing::Writer::new();
    let mut out = Vec::new();
    for record in records {
        writer.append(record, &mut out).unwrap();
    }
    out
}

/// Replaces the file at `path` with `bytes`.
fn put_file(vfs: &dyn Vfs, path: &Path, bytes: &[u8]) {
    if vfs.file_size(path).is_ok() {
        vfs.remove(path).unwrap();
    }
    vfs.create_new(path).unwrap().append(bytes).unwrap();
}

fn read(vfs: &dyn Vfs, path: &Path) -> Vec<u8> {
    let file = vfs.open_read(path).unwrap();
    let mut bytes = vec![0; usize::try_from(file.len()).unwrap()];
    file.read_exact_at(0, &mut bytes).unwrap();
    bytes
}

/// Writes segment `number` of `database` with `batches`, and syncs it.
fn write_segment(vfs: &dyn Vfs, database: Id, number: u64, batches: &[(u64, &WriteBatch)]) {
    let mut wal = SegmentWriter::create(vfs, dir(), SegmentHeader { database, number }).unwrap();
    for (first, batch) in batches {
        wal.append(seq(*first), batch).unwrap();
    }
    wal.sync().unwrap();
}

/// Replays `segments` of database `DB` after `after`, under `limits`.
fn replay_with(vfs: &dyn Vfs, after: u64, limits: Limits, segments: &[u64]) -> Replayed {
    let mut replayer = Replayer::new(DB, seq(after), limits);
    let mut applied = Vec::new();
    let segments: BTreeSet<u64> = segments.iter().copied().collect();
    let result = replayer.replay(vfs, dir(), &segments, |first, batch| {
        applied.push((first, batch));
        Ok(())
    });
    (result, applied, replayer.last_sequence())
}

fn replay(vfs: &dyn Vfs, segments: &[u64]) -> Replayed {
    replay_with(vfs, 0, Limits::default(), segments)
}

/// The file, offset, and detail of a corruption error.
fn corruption(result: Result<Option<TornTail>, StorageError>) -> (PathBuf, u64, CorruptionDetail) {
    match result {
        Err(StorageError::Corruption {
            file,
            offset,
            detail,
        }) => (file, offset, detail),
        other => panic!("not corruption: {other:?}"),
    }
}

/// The I/O error's operation and kind.
fn io_error<T: fmt::Debug>(result: Result<T, StorageError>) -> (OpKind, VfsErrorKind) {
    match result {
        Err(StorageError::Io(err)) => (err.op(), err.kind()),
        other => panic!("not an I/O error: {other:?}"),
    }
}

fn invalid_input(result: Result<(), StorageError>) -> InvalidInput {
    match result {
        Err(StorageError::InvalidInput(input)) => input,
        other => panic!("not invalid input: {other:?}"),
    }
}

#[test]
fn a_header_is_the_magic_version_database_and_number() {
    let header = SegmentHeader {
        database: Id::from_u128(0x0011_2233_4455_6677_8899_AABB_CCDD_EEFF),
        number: 0x0102_0304_0506_0708,
    };
    let encoded = header.encode();
    assert_eq!(
        encoded,
        [
            b'S', b'W', b'A', b'L', // magic
            1, 0, 0, 0, // version, u32 LE
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, // database ID,
            0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, // big-endian
            8, 7, 6, 5, 4, 3, 2, 1, // segment number, u64 LE
        ]
    );
    assert_eq!(SegmentHeader::decode(&encoded), Ok(header));
    assert_eq!((MAGIC, VERSION, SEGMENT_HEADER_BYTES), (*b"SWAL", 1, 32));
}

#[test]
fn segment_names_have_at_least_six_digits() {
    assert_eq!(segment_name(0), "000000.wal");
    assert_eq!(segment_name(42), "000042.wal");
    assert_eq!(segment_name(999_999), "999999.wal");
    assert_eq!(segment_name(1_000_000), "1000000.wal");
    assert_eq!(segment_name(u64::MAX), "18446744073709551615.wal");
}

#[test]
fn a_header_is_checked_for_its_magic_then_its_version_then_its_length() {
    let good = header(1).encode();
    let with = |at: usize, bytes: &[u8]| {
        let mut record = good.to_vec();
        record[at..at + bytes.len()].copy_from_slice(bytes);
        record
    };
    let malformed = CorruptionDetail::MalformedHeader;
    let unsupported = |found| CorruptionDetail::UnsupportedVersion {
        format: Format::Wal,
        found,
    };
    let mut longer_v2 = with(4, &2_u32.to_le_bytes());
    longer_v2.extend_from_slice(&[0; 8]);
    let cases = [
        (
            "wrong magic",
            with(0, b"SWAM"),
            CorruptionDetail::BadMagic {
                format: Format::Wal,
            },
        ),
        (
            "another format's magic",
            with(0, b"SMAN"),
            CorruptionDetail::BadMagic {
                format: Format::Wal,
            },
        ),
        (
            "wrong magic and short",
            b"SWX".to_vec(),
            malformed(CoreError::UnexpectedEnd {
                offset: 0,
                needed: 4,
                available: 3,
            }),
        ),
        (
            "wrong magic, then a later version",
            b"XWAL\x02\0\0\0".to_vec(),
            CorruptionDetail::BadMagic {
                format: Format::Wal,
            },
        ),
        ("version 0", with(4, &[0, 0, 0, 0]), unsupported(0)),
        ("version 2", with(4, &[2, 0, 0, 0]), unsupported(2)),
        ("version 2, longer", longer_v2, unsupported(2)),
        (
            "version 2, shorter",
            b"SWAL\x02\0\0\0".to_vec(),
            unsupported(2),
        ),
        (
            "version big-endian",
            with(4, &[0, 0, 0, 1]),
            unsupported(0x0100_0000),
        ),
        (
            "no version",
            b"SWAL\x01".to_vec(),
            malformed(CoreError::UnexpectedEnd {
                offset: 4,
                needed: 4,
                available: 1,
            }),
        ),
        (
            "one byte short",
            good[..31].to_vec(),
            malformed(CoreError::UnexpectedEnd {
                offset: 24,
                needed: 8,
                available: 7,
            }),
        ),
        (
            "one byte long",
            [&good[..], &[0]].concat(),
            malformed(CoreError::TrailingBytes {
                offset: 32,
                count: 1,
            }),
        ),
        (
            "empty",
            Vec::new(),
            malformed(CoreError::UnexpectedEnd {
                offset: 0,
                needed: 4,
                available: 0,
            }),
        ),
    ];
    for (name, record, expected) in cases {
        assert_eq!(SegmentHeader::decode(&record), Err(expected), "{name}");
    }
}

/// Accept (M3.1): a segment from another database is rejected with
/// `ForeignDatabase`, at offset 0, before any batch is applied.
#[test]
fn a_segment_from_another_database_is_rejected() {
    let vfs = mem();
    write_segment(&vfs, OTHER, 1, &[(1, &puts(1, 1))]);
    let (result, applied, last) = replay(&vfs, &[1]);
    assert_eq!(
        corruption(result),
        (
            path(1),
            0,
            CorruptionDetail::ForeignDatabase {
                expected: DB,
                found: OTHER,
            }
        )
    );
    assert_eq!((applied, last), (vec![], Sequence::ZERO));
}

/// Accept (M3.1): a segment whose magic isn't `SWAL` is rejected with
/// `BadMagic`, as the newest segment and as an earlier one.
#[test]
fn a_segment_with_a_wrong_magic_is_rejected() {
    let vfs = mem();
    let mut bad = header(1).encode();
    bad[3] = b'X';
    put_file(
        &vfs,
        &path(1),
        &framed(&[&bad, &puts(1, 1).encode(seq(1)).unwrap()]),
    );
    write_segment(&vfs, DB, 2, &[(1, &puts(1, 1))]);
    for segments in [&[1][..], &[1, 2]] {
        let (result, applied, _) = replay(&vfs, segments);
        assert_eq!(
            corruption(result),
            (
                path(1),
                0,
                CorruptionDetail::BadMagic {
                    format: Format::Wal
                }
            ),
            "{segments:?}"
        );
        assert!(applied.is_empty());
    }
}

/// Accept (M3.1): a segment of another format version is rejected with
/// `UnsupportedVersion`, which names the version, even when the header is
/// longer than version 1's.
#[test]
fn a_segment_of_another_version_is_rejected() {
    let vfs = mem();
    let mut v2 = header(1).encode().to_vec();
    v2[4] = 2;
    v2.extend_from_slice(b"new field");
    put_file(&vfs, &path(1), &framed(&[&v2]));
    let (result, applied, _) = replay(&vfs, &[1]);
    let (file, offset, detail) = corruption(result);
    assert_eq!(
        (file, offset, &detail),
        (
            path(1),
            0,
            &CorruptionDetail::UnsupportedVersion {
                format: Format::Wal,
                found: 2
            }
        )
    );
    assert!(applied.is_empty());
    assert_eq!(
        detail.to_string(),
        "WAL segment format version 2 is not supported; this build reads version 1"
    );
}

#[test]
fn a_malformed_header_is_corruption_with_its_cause() {
    let vfs = mem();
    put_file(&vfs, &path(1), &framed(&[&header(1).encode()[..30]]));
    let (result, _, _) = replay(&vfs, &[1]);
    assert_eq!(
        corruption(result),
        (
            path(1),
            0,
            CorruptionDetail::MalformedHeader(CoreError::UnexpectedEnd {
                offset: 24,
                needed: 8,
                available: 6,
            })
        )
    );
}

#[test]
fn a_segment_must_hold_the_number_its_name_gives() {
    let vfs = mem();
    put_file(&vfs, &path(1), &framed(&[&header(2).encode()]));
    let (result, _, _) = replay(&vfs, &[1]);
    assert_eq!(
        corruption(result),
        (
            path(1),
            0,
            CorruptionDetail::WrongSegment {
                expected: 1,
                found: 2,
            }
        )
    );
}

#[test]
fn an_empty_newest_segment_is_a_torn_tail_and_an_empty_earlier_one_is_corruption() {
    let vfs = mem();
    put_file(&vfs, &path(1), b"");
    let (result, applied, _) = replay(&vfs, &[1]);
    assert_eq!(
        result.unwrap(),
        Some(TornTail {
            segment: 1,
            offset: 0,
            bytes: 0,
        })
    );
    assert!(applied.is_empty());

    write_segment(&vfs, DB, 2, &[(1, &puts(1, 1))]);
    let (result, applied, _) = replay(&vfs, &[1, 2]);
    assert_eq!(
        corruption(result),
        (path(1), 0, CorruptionDetail::MissingHeader)
    );
    assert!(applied.is_empty());
}

#[test]
fn a_header_only_segment_holds_no_batches() {
    let vfs = mem();
    write_segment(&vfs, DB, 3, &[]);
    write_segment(&vfs, DB, 9, &[(1, &puts(1, 1))]);
    let (result, applied, last) = replay(&vfs, &[3, 9]);
    assert_eq!(result.unwrap(), None);
    assert_eq!(applied, [(seq(1), puts(1, 1))]);
    assert_eq!(last, seq(1));
    assert_eq!(read(&vfs, &path(3)), framed(&[&header(3).encode()]));
}

#[test]
fn replay_returns_every_batch_in_order_across_segments() {
    let vfs = mem();
    let (a, b, c, d) = (puts(1, 3), puts(2, 300), puts(3, 0), puts(1, 40_000));
    write_segment(&vfs, DB, 2, &[(8, &a), (9, &b)]);
    write_segment(&vfs, DB, 5, &[(11, &c)]);
    write_segment(&vfs, DB, 6, &[(14, &d), (15, &a)]);
    let (result, applied, last) = replay_with(&vfs, 7, Limits::default(), &[2, 5, 6]);
    assert_eq!(result.unwrap(), None);
    assert_eq!(
        applied,
        [
            (seq(8), a.clone()),
            (seq(9), b),
            (seq(11), c),
            (seq(14), d),
            (seq(15), a)
        ]
    );
    assert_eq!(last, seq(15));
}

#[test]
fn a_segment_is_its_framed_header_then_each_batch() {
    let vfs = mem();
    let (a, b) = (puts(2, 5), puts(1, 40_000));
    let mut wal = SegmentWriter::create(&vfs, dir(), header(7)).unwrap();
    assert_eq!((wal.number(), wal.path()), (7, path(7).as_path()));
    assert_eq!(read(&vfs, &path(7)), framed(&[&header(7).encode()]));
    wal.append(seq(3), &a).unwrap();
    wal.append(seq(5), &b).unwrap();
    assert_eq!(
        read(&vfs, &path(7)),
        framed(&[
            &header(7).encode(),
            &a.encode(seq(3)).unwrap(),
            &b.encode(seq(5)).unwrap()
        ])
    );
}

#[test]
fn writer_debug_shows_where_it_is_and_no_data() {
    let vfs = mem();
    let mut wal = SegmentWriter::create(&vfs, dir(), header(7)).unwrap();
    // `join` puts the OS's separator in the path, `\` on Windows, so the
    // expected path is joined the same way.
    assert_eq!(
        format!("{wal:?}"),
        format!(
            "SegmentWriter {{ path: {:?}, number: 7, offset: 39, last: None, .. }}",
            path(7)
        )
    );
    let mut batch = WriteBatch::new(MAX_BATCH_BYTES, &Limits::default());
    batch.put(b"secret", b"hidden").unwrap();
    wal.append(seq(3), &batch).unwrap();
    // 39, then a fragment header (7) and the record (12 + 1 + 1 + 6 + 1 + 6).
    assert_eq!(
        format!("{wal:?}"),
        format!(
            "SegmentWriter {{ path: {:?}, number: 7, offset: 73, last: Some(Sequence(3)), .. }}",
            path(7)
        )
    );
}

#[test]
fn create_refuses_a_segment_that_exists() {
    let vfs = mem();
    write_segment(&vfs, DB, 1, &[(1, &puts(1, 1))]);
    let before = read(&vfs, &path(1));
    assert_eq!(
        io_error(SegmentWriter::create(&vfs, dir(), header(1))),
        (
            OpKind::CreateNew,
            VfsErrorKind::Io(io::ErrorKind::AlreadyExists)
        )
    );
    assert_eq!(read(&vfs, &path(1)), before);
}

#[test]
fn append_refuses_a_batch_it_cannot_number_and_writes_nothing() {
    let vfs = mem();
    let mut wal = SegmentWriter::create(&vfs, dir(), header(1)).unwrap();
    let size = || vfs.file_size(&path(1)).unwrap();
    let header_only = size();
    let empty = WriteBatch::new(100, &Limits::default());
    let (one, two) = (puts(1, 1), puts(2, 1));

    assert_eq!(
        invalid_input(wal.append(seq(1), &empty)),
        InvalidInput::EmptyBatch
    );
    assert_eq!(
        invalid_input(wal.append(Sequence::ZERO, &one)),
        InvalidInput::SequenceOutOfRange {
            first: Sequence::ZERO,
            count: 1
        }
    );
    assert_eq!(
        invalid_input(wal.append(Sequence::MAX, &two)),
        InvalidInput::SequenceOutOfRange {
            first: Sequence::MAX,
            count: 2
        }
    );
    assert_eq!(size(), header_only);

    // A segment's first batch may start anywhere.
    wal.append(seq(5), &two).unwrap();
    let one_batch = size();
    for (first, expected) in [(8, 7), (6, 7), (1, 7)] {
        assert_eq!(
            invalid_input(wal.append(seq(first), &one)),
            InvalidInput::SequenceGap {
                expected: seq(expected),
                found: seq(first),
            }
        );
    }
    assert_eq!(
        invalid_input(wal.append(seq(7), &empty)),
        InvalidInput::EmptyBatch
    );
    assert_eq!(size(), one_batch);

    wal.append(seq(7), &one).unwrap();
    wal.sync().unwrap();
    let (result, applied, _) = replay_with(&vfs, 4, Limits::default(), &[1]);
    assert_eq!(result.unwrap(), None);
    assert_eq!(applied, [(seq(5), two), (seq(7), one)]);
}

#[test]
fn nothing_follows_a_batch_that_ends_at_the_largest_sequence_number() {
    let vfs = mem();
    let one = puts(1, 1);
    let mut wal = SegmentWriter::create(&vfs, dir(), header(1)).unwrap();
    wal.append(Sequence::MAX, &one).unwrap();
    let size = vfs.file_size(&path(1)).unwrap();
    assert_eq!(
        invalid_input(wal.append(Sequence::MAX, &one)),
        InvalidInput::SequenceOutOfRange {
            first: Sequence::MAX,
            count: 1
        }
    );
    assert_eq!(vfs.file_size(&path(1)).unwrap(), size);
    let (result, applied, last) =
        replay_with(&vfs, Sequence::MAX.get() - 1, Limits::default(), &[1]);
    assert_eq!(result.unwrap(), None);
    assert_eq!(applied, [(Sequence::MAX, one)]);
    assert_eq!(last, Sequence::MAX);
}

#[test]
fn the_first_batch_must_follow_the_sequence_number_replay_starts_after() {
    let vfs = mem();
    write_segment(&vfs, DB, 1, &[(1, &puts(1, 1))]);
    for (after, expected) in [(5, 6), (1, 2)] {
        let (result, applied, last) = replay_with(&vfs, after, Limits::default(), &[1]);
        assert_eq!(
            corruption(result),
            (
                path(1),
                39,
                CorruptionDetail::SequenceGap {
                    expected,
                    found: seq(1)
                }
            ),
            "{after}"
        );
        assert_eq!((applied, last), (vec![], seq(after)));
    }
}

#[test]
fn a_gap_inside_a_segment_is_corruption_at_the_batch_after_it() {
    let vfs = mem();
    let one = puts(1, 1);
    let first = one.encode(seq(1)).unwrap();
    let skipped = one.encode(seq(3)).unwrap();
    put_file(
        &vfs,
        &path(1),
        &framed(&[&header(1).encode(), &first, &skipped]),
    );
    let (result, applied, last) = replay(&vfs, &[1]);
    let second_record = 39 + 7 + u64::try_from(first.len()).unwrap();
    assert_eq!(
        corruption(result),
        (
            path(1),
            second_record,
            CorruptionDetail::SequenceGap {
                expected: 2,
                found: seq(3)
            }
        )
    );
    assert_eq!((applied, last), (vec![(seq(1), one)], seq(1)));
}

#[test]
fn a_replayer_that_forgets_its_anchor_takes_the_next_batch_wherever_it_starts() {
    let vfs = mem();
    write_segment(&vfs, DB, 1, &[(5, &puts(1, 1)), (6, &puts(2, 1))]);
    let bytes = read(&vfs, &path(1));
    let read_with = |forget: bool| {
        let mut replayer = Replayer::new(DB, seq(1), Limits::default());
        if forget {
            replayer.forget_anchor();
        }
        let mut applied = Vec::new();
        let result =
            replayer.read_segment(&path(1), 1, &bytes, FilePosition::Earlier, |first, _| {
                applied.push(first);
                Ok(())
            });
        (
            result.map(|torn| torn.is_none()),
            applied,
            replayer.last_sequence(),
        )
    };
    // Anchored after 1, a first batch at 5 is a gap.
    let (result, applied, last) = read_with(false);
    assert_eq!(
        corruption(result.map(|_| None)),
        (
            path(1),
            39,
            CorruptionDetail::SequenceGap {
                expected: 2,
                found: seq(5)
            }
        )
    );
    assert_eq!((applied, last), (vec![], seq(1)));
    // Unanchored, it starts at 5, and the anchor holds again after it.
    let (result, applied, last) = read_with(true);
    assert!(result.unwrap(), "the segment reads to its end");
    assert_eq!((applied, last), (vec![seq(5), seq(6)], seq(7)));
}

#[test]
fn a_batch_repeated_in_the_next_segment_is_corruption() {
    let vfs = mem();
    let two = puts(2, 1);
    write_segment(&vfs, DB, 1, &[(1, &two)]);
    write_segment(&vfs, DB, 2, &[(2, &two)]);
    let (result, applied, last) = replay(&vfs, &[1, 2]);
    assert_eq!(
        corruption(result),
        (
            path(2),
            39,
            CorruptionDetail::SequenceGap {
                expected: 3,
                found: seq(2)
            }
        )
    );
    assert_eq!((applied, last), (vec![(seq(1), two)], seq(2)));
}

#[test]
fn a_key_or_value_over_the_replayers_limits_is_a_limit_error_with_its_location() {
    let vfs = mem();
    let mut batch = WriteBatch::new(MAX_BATCH_BYTES, &Limits::default());
    batch.put(&[b'k'; 20], b"").unwrap();
    batch.put(b"k", &[b'v'; 400]).unwrap();
    write_segment(&vfs, DB, 1, &[(1, &puts(1, 1)), (2, &batch)]);
    let second_record = 39 + 7 + u64::try_from(puts(1, 1).encoded_len()).unwrap();

    let mut limits = Limits::default();
    limits.max_key_bytes = 19;
    let (result, applied, last) = replay_with(&vfs, 0, limits, &[1]);
    match result {
        Err(StorageError::Limit {
            what: Measure::Key,
            max: 19,
            found: 20,
            location: Some(location),
        }) => assert_eq!(
            location,
            Location {
                file: path(1),
                offset: second_record,
            }
        ),
        other => panic!("{other:?}"),
    }
    assert_eq!((applied.len(), last), (1, seq(1)));

    let mut limits = Limits::default();
    limits.max_document_bytes = 399;
    let (result, _, _) = replay_with(&vfs, 0, limits, &[1]);
    assert!(
        matches!(
            &result,
            Err(StorageError::Limit {
                what: Measure::Value,
                max: 399,
                found: 400,
                location: Some(Location { offset, .. }),
            }) if *offset == second_record
        ),
        "{result:?}"
    );
}

#[test]
fn a_batch_record_that_does_not_decode_is_corruption() {
    let delete = [0, 1, b'k'];
    let record = |first: u64, count: u32, ops: &[u8]| {
        [&first.to_le_bytes()[..], &count.to_le_bytes(), ops].concat()
    };
    let cases = [
        (
            Vec::new(),
            BatchError::Malformed(CoreError::UnexpectedEnd {
                offset: 0,
                needed: 8,
                available: 0,
            }),
        ),
        (record(1, 0, &[]), BatchError::Empty),
        (
            record(0, 1, &delete),
            BatchError::SequenceOutOfRange { first: 0, count: 1 },
        ),
        (
            record(1, 1, &[9, 0]),
            BatchError::UnknownKind {
                offset: 12,
                found: 9,
            },
        ),
        (
            record(1, 1, &[0, 1, b'k', 0]),
            BatchError::Malformed(CoreError::TrailingBytes {
                offset: 15,
                count: 1,
            }),
        ),
    ];
    for (bad, expected) in cases {
        let vfs = mem();
        put_file(&vfs, &path(1), &framed(&[&header(1).encode(), &bad]));
        let (result, applied, _) = replay(&vfs, &[1]);
        assert_eq!(
            corruption(result),
            (path(1), 39, CorruptionDetail::Batch(expected))
        );
        assert!(applied.is_empty());
    }
}

#[test]
fn an_error_from_apply_stops_the_replay() {
    let vfs = mem();
    let one = puts(1, 1);
    write_segment(&vfs, DB, 1, &[(1, &one), (2, &one), (3, &one)]);
    // Replay would report this segment as foreign if it reached it.
    write_segment(&vfs, OTHER, 2, &[(4, &one)]);
    let mut replayer = Replayer::new(DB, Sequence::ZERO, Limits::default());
    let mut calls = Vec::new();
    let result = replayer.replay(&vfs, dir(), &BTreeSet::from([1, 2]), |first, _| {
        calls.push(first.get());
        if first == seq(2) {
            Err(StorageError::InvalidInput(InvalidInput::EmptyBatch))
        } else {
            Ok(())
        }
    });
    assert!(
        matches!(
            result,
            Err(StorageError::InvalidInput(InvalidInput::EmptyBatch))
        ),
        "{result:?}"
    );
    assert_eq!(calls, [1, 2]);
    assert_eq!(replayer.last_sequence(), seq(1));
}

#[test]
fn replay_reports_a_segment_it_cannot_read() {
    let vfs = mem();
    let (result, _, _) = replay(&vfs, &[4]);
    assert_eq!(
        io_error(result),
        (OpKind::OpenRead, VfsErrorKind::Io(io::ErrorKind::NotFound))
    );
}

#[test]
fn replay_of_no_segments_applies_nothing() {
    let vfs = mem();
    let (result, applied, last) = replay_with(&vfs, 12, Limits::default(), &[]);
    assert_eq!(result.unwrap(), None);
    assert_eq!((applied, last), (vec![], seq(12)));
}

#[test]
fn a_torn_tail_ends_the_newest_segment_and_is_logged() {
    let vfs = mem();
    let one = puts(1, 10);
    let mut wal = SegmentWriter::create(&vfs, dir(), header(1)).unwrap();
    wal.append(seq(1), &one).unwrap();
    wal.append(seq(2), &one).unwrap();
    wal.sync().unwrap();
    let synced = vfs.file_size(&path(1)).unwrap();
    wal.append(seq(3), &one).unwrap();
    drop(wal);
    let whole = read(&vfs, &path(1));
    let cut = &whole[..whole.len() - 1];
    put_file(&vfs, &path(1), cut);
    let cut_len = u64::try_from(cut.len()).unwrap();

    let ((result, applied, last), logs) = log::capture(|| replay(&vfs, &[1]));
    assert_eq!(
        result.unwrap(),
        Some(TornTail {
            segment: 1,
            offset: synced,
            bytes: cut_len - synced,
        })
    );
    assert_eq!(applied, [(seq(1), one.clone()), (seq(2), one.clone())]);
    assert_eq!(last, seq(2));
    let logs: Vec<_> = logs
        .iter()
        .map(|entry| (entry.level, entry.target.as_str(), entry.message.as_str()))
        .collect();
    let message = format!(
        "WAL segment {} ends in a torn tail at offset {synced}: replay dropped its last {} bytes",
        path(1).display(),
        cut_len - synced
    );
    assert_eq!(
        logs,
        [(Level::Warn, "softshell_storage::wal", message.as_str())]
    );

    // The same damage before a newer segment is corruption.
    write_segment(&vfs, DB, 2, &[(3, &one)]);
    let ((result, applied, last), logs) = log::capture(|| replay(&vfs, &[1, 2]));
    assert_eq!(
        corruption(result),
        (path(1), synced, CorruptionDetail::Framing(Damage::CutOff))
    );
    assert_eq!((applied.len(), last), (2, seq(2)));
    assert!(logs.is_empty());
}

#[test]
fn damage_before_the_last_block_is_corruption_even_in_the_newest_segment() {
    let vfs = mem();
    // The first batch fills most of block 0, and the second ends in block 1.
    write_segment(&vfs, DB, 1, &[(1, &puts(1, 30_000)), (2, &puts(1, 5_000))]);
    let mut bytes = read(&vfs, &path(1));
    assert!(bytes.len() > BLOCK_BYTES);
    bytes[39 + 7 + 100] ^= 1;
    put_file(&vfs, &path(1), &bytes);
    let (result, applied, _) = replay(&vfs, &[1]);
    assert_eq!(
        corruption(result),
        (path(1), 39, CorruptionDetail::Framing(Damage::BadChecksum))
    );
    assert!(applied.is_empty());

    // The same flip in the last block is a torn tail.
    let mut bytes = read(&vfs, &path(1));
    bytes[39 + 7 + 100] ^= 1;
    let last_record = bytes.len() - 100;
    bytes[last_record] ^= 1;
    put_file(&vfs, &path(1), &bytes);
    let (result, applied, _) = replay(&vfs, &[1]);
    let torn = result.unwrap().unwrap();
    assert_eq!((torn.segment, applied.len()), (1, 1));
    assert_eq!(
        torn.offset + torn.bytes,
        u64::try_from(bytes.len()).unwrap()
    );
}

/// Every cut of a segment whose batches cross blocks and leave padding,
/// read as the newest segment, replays the whole batches before the cut and
/// reports the rest as a torn tail; read as an earlier one, it is
/// corruption after the same batches.
#[test]
fn every_cut_of_a_segment_replays_the_whole_batches_before_it() {
    // Header (39 bytes), then a record of 7 + 32,719 bytes that ends 3
    // bytes before block 0 does, so padding follows it; then a record over
    // three blocks (FIRST, MIDDLE, LAST), and a small one.
    let batches = [(1, puts(1, 32_700)), (2, puts(4, 20_000)), (6, puts(2, 3))];
    let mut writer = framing::Writer::new();
    let mut file = Vec::new();
    writer.append(&header(1).encode(), &mut file).unwrap();
    let mut ends = vec![usize::try_from(writer.offset()).unwrap()];
    for (first, batch) in &batches {
        writer
            .append(&batch.encode(seq(*first)).unwrap(), &mut file)
            .unwrap();
        ends.push(usize::try_from(writer.offset()).unwrap());
    }
    assert_eq!(ends[1], BLOCK_BYTES - 3);
    assert!(file.len() > 3 * BLOCK_BYTES);

    let mut cuts = BTreeSet::from([0, file.len()]);
    let blocks = (1..=file.len() / BLOCK_BYTES).map(|n| n * BLOCK_BYTES);
    for mark in ends.iter().copied().chain(blocks) {
        for d in 0..=8 {
            cuts.insert(mark.saturating_sub(d));
            cuts.insert((mark + d).min(file.len()));
        }
    }
    cuts.extend((0..file.len()).step_by(997));

    for cut in cuts {
        let bytes = &file[..cut];
        let torn_at = ends
            .iter()
            .copied()
            .filter(|&end| end <= cut)
            .max()
            .unwrap_or(0);
        let whole: Vec<_> = batches
            .iter()
            .zip(&ends[1..])
            .filter(|&(_, &end)| end <= cut)
            .map(|((first, batch), _)| (seq(*first), batch.clone()))
            .collect();
        let expected = (!ends.contains(&cut)).then(|| TornTail {
            segment: 1,
            offset: u64::try_from(torn_at).unwrap(),
            bytes: u64::try_from(cut - torn_at).unwrap(),
        });

        let mut applied = Vec::new();
        let mut replayer = Replayer::new(DB, Sequence::ZERO, Limits::default());
        let result =
            replayer.read_segment(&path(1), 1, bytes, FilePosition::Last, |first, batch| {
                applied.push((first, batch));
                Ok(())
            });
        assert_eq!(result.unwrap(), expected, "last, cut at {cut}");
        assert_eq!(applied, whole, "last, cut at {cut}");

        let mut applied = Vec::new();
        let mut replayer = Replayer::new(DB, Sequence::ZERO, Limits::default());
        let result =
            replayer.read_segment(&path(1), 1, bytes, FilePosition::Earlier, |first, batch| {
                applied.push((first, batch));
                Ok(())
            });
        match expected {
            None => assert_eq!(result.unwrap(), None, "earlier, cut at {cut}"),
            Some(_) if cut == 0 => assert_eq!(
                corruption(result),
                (path(1), 0, CorruptionDetail::MissingHeader)
            ),
            Some(torn) => {
                let (file_path, offset, detail) = corruption(result);
                assert_eq!(
                    (file_path, detail),
                    (path(1), CorruptionDetail::Framing(Damage::CutOff)),
                    "earlier, cut at {cut}"
                );
                assert!(
                    (torn.offset..=u64::try_from(cut).unwrap()).contains(&offset),
                    "earlier, cut at {cut}: offset {offset}"
                );
            }
        }
        assert_eq!(applied, whole, "earlier, cut at {cut}");
    }
}

/// Batches in random sizes, split among segments at random.
fn random_log(rng: &mut Pcg32, size: u32) -> Vec<Vec<WriteBatch>> {
    let segments = rng.range(1..4);
    (0..segments)
        .map(|_| {
            (0..rng.range(0..u64::from(size) + 1))
                .map(|_| {
                    let mut batch = WriteBatch::new(MAX_BATCH_BYTES, &Limits::default());
                    for i in 0..rng.range(1..5) {
                        let key = format!("key{i}");
                        if rng.range(0..3) == 0 {
                            batch.delete(key.as_bytes()).unwrap();
                        } else {
                            let len = match rng.range(0..4) {
                                0 => rng.range(0..20_000),
                                _ => rng.range(0..200),
                            };
                            let value = vec![b'x'; usize::try_from(len).unwrap()];
                            batch.put(key.as_bytes(), &value).unwrap();
                        }
                    }
                    batch
                })
                .collect()
        })
        .collect()
}

#[test]
fn replay_returns_what_the_writer_wrote() {
    check_sized(
        "segments replay to the batches written to them, in order",
        40,
        random_log,
        |log| {
            let vfs = mem();
            let mut next = seq(1);
            let mut written = Vec::new();
            let mut numbers = BTreeSet::new();
            for (i, batches) in log.iter().enumerate() {
                let number = u64::try_from(i).unwrap() * 2 + 1;
                numbers.insert(number);
                let mut wal = SegmentWriter::create(&vfs, dir(), header(number))
                    .map_err(|err| err.to_string())?;
                for batch in batches {
                    wal.append(next, batch).map_err(|err| err.to_string())?;
                    written.push((next, batch.clone()));
                    next = seq(batch.last_sequence(next).ok_or("range")?.get() + 1);
                }
            }
            let mut replayer = Replayer::new(DB, Sequence::ZERO, Limits::default());
            let mut applied = Vec::new();
            let torn = replayer
                .replay(&vfs, dir(), &numbers, |first, batch| {
                    applied.push((first, batch));
                    Ok(())
                })
                .map_err(|err| err.to_string())?;
            if torn.is_some() {
                return Err(format!("a torn tail: {torn:?}"));
            }
            if applied != written {
                return Err(format!(
                    "{} batches replayed, not the {} written",
                    applied.len(),
                    written.len()
                ));
            }
            let last = written
                .last()
                .and_then(|(first, batch)| batch.last_sequence(*first))
                .unwrap_or(Sequence::ZERO);
            if replayer.last_sequence() != last {
                return Err("the wrong last sequence number".to_owned());
            }
            Ok(())
        },
    );
}

#[test]
fn a_new_segment_survives_a_crash_before_its_first_sync() {
    let vfs = FaultVfs::new(MemVfs::new(), DirProfile::Unix);
    vfs.create_dir_all(dir()).unwrap();
    let mut wal = SegmentWriter::create(&vfs, dir(), header(1)).unwrap();
    wal.append(seq(1), &puts(1, 1)).unwrap();
    vfs.crash(Tear::DropAll).unwrap();
    drop(wal);
    // `create` synced the directory, so the name survives with no bytes.
    assert_eq!(vfs.file_size(&path(1)).unwrap(), 0);
    let (result, applied, _) = replay(&vfs, &[1]);
    assert_eq!(
        result.unwrap(),
        Some(TornTail {
            segment: 1,
            offset: 0,
            bytes: 0,
        })
    );
    assert!(applied.is_empty());
}

#[test]
fn a_synced_batch_survives_a_crash_that_tears_the_next() {
    let vfs = FaultVfs::new(MemVfs::new(), DirProfile::Unix);
    vfs.create_dir_all(dir()).unwrap();
    let (small, large) = (puts(1, 10), puts(1, 3_000));
    let mut wal = SegmentWriter::create(&vfs, dir(), header(1)).unwrap();
    wal.append(seq(1), &small).unwrap();
    wal.sync().unwrap();
    let synced = vfs.file_size(&path(1)).unwrap();
    wal.append(seq(2), &large).unwrap();
    let full = vfs.file_size(&path(1)).unwrap();
    vfs.crash(Tear::KeepAlignedPrefix {
        align: Tear::SECTOR,
    })
    .unwrap();
    drop(wal);
    // The torn write keeps whole sectors, which end inside the batch.
    let kept = full / u64::from(Tear::SECTOR) * u64::from(Tear::SECTOR);
    assert!(synced < kept && kept < full);
    assert_eq!(vfs.file_size(&path(1)).unwrap(), kept);

    let (result, applied, last) = replay(&vfs, &[1]);
    assert_eq!(
        result.unwrap(),
        Some(TornTail {
            segment: 1,
            offset: synced,
            bytes: kept - synced,
        })
    );
    assert_eq!((applied, last), (vec![(seq(1), small)], seq(1)));
}

#[test]
fn create_fails_when_the_directory_sync_fails() {
    let vfs = FaultVfs::new(MemVfs::new(), DirProfile::Unix);
    vfs.create_dir_all(dir()).unwrap();
    vfs.fail_at(OpKind::SyncDir, 1, io::ErrorKind::Other);
    assert_eq!(
        io_error(SegmentWriter::create(&vfs, dir(), header(1))),
        (OpKind::SyncDir, VfsErrorKind::Io(io::ErrorKind::Other))
    );
}

#[test]
fn append_and_sync_report_io_errors() {
    let vfs = FaultVfs::new(MemVfs::new(), DirProfile::Unix);
    vfs.create_dir_all(dir()).unwrap();
    let mut wal = SegmentWriter::create(&vfs, dir(), header(1)).unwrap();
    vfs.fail_at(OpKind::Append, 1, io::ErrorKind::StorageFull);
    assert_eq!(
        io_error(wal.append(seq(1), &puts(1, 1))),
        (OpKind::Append, VfsErrorKind::Io(io::ErrorKind::StorageFull))
    );
    vfs.fail_at(OpKind::SyncData, 1, io::ErrorKind::Other);
    assert_eq!(
        io_error(wal.sync()),
        (OpKind::SyncData, VfsErrorKind::Io(io::ErrorKind::Other))
    );
}
