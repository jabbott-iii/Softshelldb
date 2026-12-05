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

use std::num::NonZeroUsize;

use softshell_core::crc32c;
use softshell_core::rng::Pcg32;
use softshell_core::testing::check_sized;

use super::*;

use FilePosition::{Earlier, Last};

/// `len` bytes from a generator seeded with `seed`.
fn bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut rng = Pcg32::new(seed, 7);
    (0..len).map(|_| rng.next_u32().to_le_bytes()[0]).collect()
}

/// A header with the given fields, as the spec lays it out.
fn header(crc: u32, length: u16, kind: u8) -> Vec<u8> {
    let mut header = crc.to_le_bytes().to_vec();
    header.extend_from_slice(&length.to_le_bytes());
    header.push(kind);
    header
}

/// A fragment of `kind` holding `payload`, with its masked CRC-32C of the
/// type and the payload, built from the spec rather than the writer.
fn fragment(kind: u8, payload: &[u8]) -> Vec<u8> {
    let crc = crc32c::mask(crc32c::crc32c(&[&[kind][..], payload].concat()));
    let length = u16::try_from(payload.len()).unwrap();
    [header(crc, length, kind), payload.to_vec()].concat()
}

/// `records` framed by one writer, from the start of a file.
fn frame(records: &[&[u8]]) -> Vec<u8> {
    let mut writer = Writer::new();
    let mut file = Vec::new();
    for record in records {
        writer.append(record, &mut file).unwrap();
        assert_eq!(writer.offset(), file.len() as u64);
    }
    file
}

/// What reading `file` at `position` gives: the records before the reader
/// stopped, the error it stopped at, if any, and its offset then.
fn read(file: &[u8], position: FilePosition) -> (Vec<Vec<u8>>, Option<FramingError>, u64) {
    let mut reader = Reader::new(file, position);
    let mut records = Vec::new();
    let mut error = None;
    for item in reader.by_ref() {
        match item {
            Ok(record) => records.push(record.into_owned()),
            Err(err) => error = Some(err),
        }
    }
    assert!(reader.next().is_none(), "the reader returns nothing more");
    (records, error, reader.offset())
}

/// Asserts that `file` reads at `position` as `records`, then `kind` at
/// `offset`, with the reader's offset just past the records.
#[track_caller]
fn assert_stops(
    file: &[u8],
    position: FilePosition,
    records: &[&[u8]],
    offset: u64,
    kind: &FramingErrorKind,
) {
    let (read, error, end) = read(file, position);
    assert_eq!(read, records, "{position:?}");
    let error = error.unwrap_or_else(|| panic!("{position:?}: no error"));
    assert_eq!(
        (error.offset(), error.kind()),
        (offset, kind),
        "{position:?}"
    );
    assert_eq!(end, frame(records).len() as u64, "{position:?}");
}

/// Asserts that `file` reads as `records` then `damage` at `offset`: a
/// torn tail in the last file and corruption in an earlier one.
#[track_caller]
fn assert_torn(file: &[u8], records: &[&[u8]], offset: u64, damage: &Damage) {
    assert_stops(
        file,
        Last,
        records,
        offset,
        &FramingErrorKind::TornTail(damage.clone()),
    );
    assert_stops(
        file,
        Earlier,
        records,
        offset,
        &FramingErrorKind::Corruption(damage.clone()),
    );
}

/// Asserts that `file` reads as `records` then `damage` at `offset`, as
/// corruption in any file.
#[track_caller]
fn assert_corrupt(file: &[u8], records: &[&[u8]], offset: u64, damage: &Damage) {
    let kind = FramingErrorKind::Corruption(damage.clone());
    assert_stops(file, Last, records, offset, &kind);
    assert_stops(file, Earlier, records, offset, &kind);
}

/// `file` with the byte at `at` replaced by `byte`.
fn with_byte(file: &[u8], at: usize, byte: u8) -> Vec<u8> {
    let mut file = file.to_vec();
    file[at] = byte;
    file
}

/// The payload room of a block that starts with a fragment.
const FULL_ROOM: usize = BLOCK_BYTES - HEADER_BYTES;

/// A case for the writer: its name, the records to frame, and the bytes
/// they frame to.
type WriteCase<'a> = (&'a str, Vec<&'a [u8]>, Vec<u8>);

#[test]
fn writes_each_kind_of_fragment_as_the_spec_lays_out() {
    let a = bytes(FULL_ROOM * 2 + 5, 1);
    let next = b"next".as_slice();
    let cases: Vec<WriteCase<'_>> = vec![
        ("no records", vec![], vec![]),
        ("an empty record", vec![b""], fragment(FULL, b"")),
        ("one byte", vec![b"x"], fragment(FULL, b"x")),
        (
            "two records in one block",
            vec![b"edit", b"more"],
            [fragment(FULL, b"edit"), fragment(FULL, b"more")].concat(),
        ),
        (
            "a record that fills the block, then one at the next block",
            vec![&a[..FULL_ROOM], b"x"],
            [fragment(FULL, &a[..FULL_ROOM]), fragment(FULL, b"x")].concat(),
        ),
        (
            "one byte too long for the block: FIRST and LAST",
            vec![&a[..=FULL_ROOM]],
            [
                fragment(FIRST, &a[..FULL_ROOM]),
                fragment(LAST, &a[FULL_ROOM..=FULL_ROOM]),
            ]
            .concat(),
        ),
        (
            "three blocks: FIRST, MIDDLE, and LAST",
            vec![&a[..]],
            [
                fragment(FIRST, &a[..FULL_ROOM]),
                fragment(MIDDLE, &a[FULL_ROOM..FULL_ROOM * 2]),
                fragment(LAST, &a[FULL_ROOM * 2..]),
            ]
            .concat(),
        ),
        (
            "six bytes left: padding, then the next block",
            vec![&a[..FULL_ROOM - 6], next],
            [
                fragment(FULL, &a[..FULL_ROOM - 6]),
                vec![0; 6],
                fragment(FULL, next),
            ]
            .concat(),
        ),
        (
            "one byte left: padding, then the next block",
            vec![&a[..FULL_ROOM - 1], next],
            [
                fragment(FULL, &a[..FULL_ROOM - 1]),
                vec![0],
                fragment(FULL, next),
            ]
            .concat(),
        ),
        (
            "seven bytes left: an empty FIRST, then the LAST",
            vec![&a[..FULL_ROOM - 7], next],
            [
                fragment(FULL, &a[..FULL_ROOM - 7]),
                fragment(FIRST, b""),
                fragment(LAST, next),
            ]
            .concat(),
        ),
        (
            "seven bytes left: an empty record fills them",
            vec![&a[..FULL_ROOM - 7], b""],
            [fragment(FULL, &a[..FULL_ROOM - 7]), fragment(FULL, b"")].concat(),
        ),
    ];
    for (name, records, expected) in cases {
        let file = frame(&records);
        assert!(file == expected, "{name}: the bytes differ");
        let (read, error, offset) = read(&file, Last);
        assert_eq!(
            (read, error, offset),
            (
                records.iter().map(|r| r.to_vec()).collect(),
                None,
                file.len() as u64
            ),
            "{name}"
        );
    }
}

#[test]
fn append_counts_only_its_own_bytes() {
    let mut writer = Writer::new();
    let mut out = vec![9, 9];
    writer.append(b"a", &mut out).unwrap();
    assert_eq!(out, [&[9, 9][..], &fragment(FULL, b"a")].concat());
    assert_eq!(writer.offset(), 8);
    assert_eq!(Writer::default(), Writer::new());
}

#[test]
fn a_record_of_one_fragment_is_borrowed_from_the_file() {
    let long = bytes(FULL_ROOM + 1, 2);
    let file = frame(&[b"short", &long]);
    let mut reader = Reader::new(&file, Last);
    assert!(matches!(reader.next(), Some(Ok(Cow::Borrowed(b"short")))));
    assert!(matches!(reader.next(), Some(Ok(Cow::Owned(record))) if record == long));
    assert_eq!(reader.next(), None);
    assert_eq!(reader.next(), None);
}

#[test]
fn records_up_to_the_limit_are_framed_and_read() {
    let largest = vec![0x5A; MAX_RECORD_BYTES];
    let file = frame(&[&largest]);
    let mut reader = Reader::new(&file, Last);
    assert!(matches!(reader.next(), Some(Ok(Cow::Owned(record))) if record == largest));
    assert_eq!(reader.next(), None);

    let mut writer = Writer::new();
    let mut out = b"kept".to_vec();
    let too_large = vec![0; MAX_RECORD_BYTES + 1];
    let err = writer.append(&too_large, &mut out).unwrap_err();
    assert_eq!(err.found(), MAX_RECORD_BYTES + 1);
    assert_eq!(
        err.to_string(),
        "a record of 67108865 bytes is over the limit of 67108864 bytes"
    );
    assert_eq!((out.as_slice(), writer.offset()), (&b"kept"[..], 0));
}

#[test]
fn rejects_a_record_whose_fragments_pass_the_limit() {
    // A FIRST and 2,047 MIDDLEs hold 67,094,528 bytes, within the limit;
    // the next MIDDLE brings the record to 67,127,289.
    let payload = vec![0xA5; FULL_ROOM];
    let middle = fragment(MIDDLE, &payload);
    let mut file = fragment(FIRST, &payload);
    for _ in 0..2048 {
        file.extend_from_slice(&middle);
    }
    let found = FULL_ROOM * 2049;
    assert_eq!(found, 67_127_289);
    assert_corrupt(
        &file,
        &[],
        (BLOCK_BYTES * 2048) as u64,
        &Damage::TooLarge { found },
    );
}

#[test]
fn a_bad_checksum_is_a_torn_tail_only_in_the_last_block_of_the_last_file() {
    let long = bytes(40_000, 3);
    let file = frame(&[b"a", &long, b"b"]);
    // "a" at 0, the FIRST at 8, the LAST at 32,768, and "b" at 40,022.
    assert_eq!(file.len(), 40_030);
    let damage = Damage::BadChecksum;
    // In the last block.
    assert_torn(
        &with_byte(&file, 40_029, b'c'),
        &[b"a", &long],
        40_022,
        &damage,
    );
    assert_torn(&with_byte(&file, 40_000, 0), &[b"a"], 32_768, &damage);
    // In the first block, which isn't the last.
    assert_corrupt(&with_byte(&file, 7, b'c'), &[], 0, &damage);
    assert_corrupt(&with_byte(&file, 100, !file[100]), &[b"a"], 8, &damage);
    // A torn write that changes the type changes the checksum too.
    assert_torn(
        &with_byte(&file, 40_028, LAST),
        &[b"a", &long],
        40_022,
        &damage,
    );
}

#[test]
fn a_zeroed_tail_is_a_bad_checksum() {
    // Some filesystems show zeros where a crash lost appended bytes. A
    // header of zeros gives type 0 with no payload, but its checksum isn't
    // zero, so it reads as a bad checksum, which a torn write can leave.
    assert_ne!(checksum(0, b""), 0);
    let file = frame(&[b"kept"]);
    let zeros = [file.clone(), vec![0; 100]].concat();
    assert_torn(&zeros, &[b"kept"], 11, &Damage::BadChecksum);
    // Zeros that reach past the last block's start begin in a block that
    // isn't the last, so they are corruption.
    let zeros = [file, vec![0; BLOCK_BYTES]].concat();
    assert_corrupt(&zeros, &[b"kept"], 11, &Damage::BadChecksum);
}

#[test]
fn a_file_cut_short_is_a_torn_tail_where_the_cut_record_starts() {
    let long = bytes(FULL_ROOM + 100, 4);
    let file = frame(&[b"edit", &long]);
    // "edit" at 0, the FIRST at 11, and the LAST at 32,768.
    let cuts: [(&str, usize, &[&[u8]], u64); 6] = [
        ("inside the first header", 3, &[], 0),
        ("after the first header", 7, &[], 0),
        ("inside the FIRST's header", 15, &[b"edit"], 11),
        ("inside the FIRST's payload", 20_000, &[b"edit"], 11),
        (
            "after the FIRST, where the LAST was due",
            BLOCK_BYTES,
            &[b"edit"],
            32_768,
        ),
        ("inside the LAST", BLOCK_BYTES + 50, &[b"edit"], 32_768),
    ];
    for (name, len, records, offset) in cuts {
        assert_eq!(read(&file[..len], Last).0, records, "{name}");
        assert_torn(&file[..len], records, offset, &Damage::CutOff);
    }
}

#[test]
fn a_file_cut_inside_or_after_the_padding_is_a_torn_tail() {
    let a = bytes(FULL_ROOM - 6, 5);
    let file = frame(&[&a, b"next"]);
    let padding = (FULL_ROOM - 6 + HEADER_BYTES) as u64;
    assert_eq!(padding, 32_762);
    // The file ends with whole records only before the padding.
    assert_eq!(read(&file[..32_762], Last), (vec![a.clone()], None, 32_762));
    assert_torn(&file[..32_765], &[&a], padding, &Damage::CutOff);
    // The padding is whole, but the writer never ends a file after it.
    assert_torn(
        &file[..BLOCK_BYTES],
        &[&a],
        BLOCK_BYTES as u64,
        &Damage::CutOff,
    );
}

#[test]
fn padding_must_be_zeros() {
    let a = bytes(FULL_ROOM - 6, 6);
    let file = frame(&[&a, b"next"]);
    for at in 32_762..BLOCK_BYTES {
        let damaged = with_byte(&file, at, 1);
        assert_corrupt(&damaged, &[&a], 32_762, &Damage::NonZeroPadding);
        // Cut after it, the padding is in the last block.
        assert_torn(&damaged[..=at], &[&a], 32_762, &Damage::NonZeroPadding);
    }
}

#[test]
fn a_length_past_the_block_is_damage_where_the_header_is() {
    let file = frame(&[b"edit", b"more"]);
    // "more" starts at 11, so 32,757 bytes of its block are left: the
    // header and a payload of 32,750.
    let at_most = [&file[..11], &header(0, 32_750, FULL)].concat();
    assert_torn(&at_most, &[b"edit"], 11, &Damage::CutOff);
    let past = [&file[..11], &header(0, 32_751, FULL)].concat();
    assert_torn(&past, &[b"edit"], 11, &Damage::PastBlock { length: 32_751 });
    let past = [&file[..11], &header(0, u16::MAX, FULL)].concat();
    assert_torn(
        &past,
        &[b"edit"],
        11,
        &Damage::PastBlock { length: u16::MAX },
    );
    // Before the last block, it is corruption.
    let two_blocks = [past.clone(), vec![0; BLOCK_BYTES]].concat();
    assert_corrupt(
        &two_blocks,
        &[b"edit"],
        11,
        &Damage::PastBlock { length: u16::MAX },
    );
}

#[test]
fn an_unknown_type_is_corruption_even_at_the_tail() {
    for kind in [0, 5, 6, 127, 255] {
        let file = [frame(&[b"edit"]), fragment(kind, b"x")].concat();
        assert_corrupt(&file, &[b"edit"], 11, &Damage::UnknownType { found: kind });
    }
}

#[test]
fn fragments_out_of_order_are_corruption_even_at_the_tail() {
    let fill = bytes(FULL_ROOM, 7);
    let first = fragment(FIRST, &fill);
    let cases: [(&str, Vec<u8>, u64, u8); 5] = [
        ("a MIDDLE first", fragment(MIDDLE, &fill), 0, MIDDLE),
        ("a LAST first", fragment(LAST, b"x"), 0, LAST),
        (
            "a LAST after a whole record",
            [frame(&[b"edit"]), fragment(LAST, b"x")].concat(),
            11,
            LAST,
        ),
        (
            "a FULL before the LAST",
            [first.clone(), fragment(FULL, b"x")].concat(),
            32_768,
            FULL,
        ),
        (
            "a FIRST before the LAST",
            [first.clone(), fragment(FIRST, &fill)].concat(),
            32_768,
            FIRST,
        ),
    ];
    for (name, file, offset, found) in cases {
        let records: &[&[u8]] = if offset == 11 { &[b"edit"] } else { &[] };
        assert_eq!(read(&file, Last).0, records, "{name}");
        assert_corrupt(&file, records, offset, &Damage::OutOfOrder { found });
    }
}

#[test]
fn a_first_or_middle_must_fill_its_block() {
    let fill = bytes(FULL_ROOM, 8);
    let short_first = [fragment(FIRST, b"abc"), fragment(LAST, b"def")].concat();
    assert_corrupt(&short_first, &[], 0, &Damage::ShortFragment);
    // One byte short of the block.
    let short_first = [
        fragment(FIRST, &fill[..FULL_ROOM - 1]),
        vec![0],
        fragment(LAST, b"x"),
    ]
    .concat();
    assert_corrupt(&short_first, &[], 0, &Damage::ShortFragment);
    let short_middle = [
        fragment(FIRST, &fill),
        fragment(MIDDLE, b"abc"),
        fragment(LAST, b"def"),
    ]
    .concat();
    assert_corrupt(&short_middle, &[], 32_768, &Damage::ShortFragment);
}

#[test]
fn a_last_must_hold_a_byte() {
    let fill = bytes(FULL_ROOM, 9);
    let file = [fragment(FIRST, &fill), fragment(LAST, b"")].concat();
    assert_corrupt(&file, &[], 32_768, &Damage::EmptyLast);
    // The writer frames the same record as one FULL fragment.
    assert_eq!(frame(&[&fill]), fragment(FULL, &fill));
}

#[test]
fn errors_name_the_offset_and_the_damage_but_no_bytes() {
    let cases = [
        (Damage::CutOff, "the file ends partway through a record"),
        (
            Damage::BadChecksum,
            "the checksum doesn't match the fragment's type and payload",
        ),
        (
            Damage::PastBlock { length: 40_000 },
            "a payload length of 40000 runs past the end of the block",
        ),
        (
            Damage::NonZeroPadding,
            "the padding at the end of the block isn't zeros",
        ),
        (
            Damage::UnknownType { found: 9 },
            "a fragment of unknown type 9",
        ),
        (
            Damage::OutOfOrder { found: FULL },
            "a FULL fragment before the unfinished record's LAST",
        ),
        (
            Damage::OutOfOrder { found: FIRST },
            "a FIRST fragment before the unfinished record's LAST",
        ),
        (
            Damage::OutOfOrder { found: MIDDLE },
            "a MIDDLE fragment with no record unfinished",
        ),
        (
            Damage::OutOfOrder { found: LAST },
            "a LAST fragment with no record unfinished",
        ),
        (
            Damage::OutOfOrder { found: 9 },
            "a fragment of type 9 out of order",
        ),
        (
            Damage::ShortFragment,
            "a FIRST or MIDDLE fragment ends before its block does",
        ),
        (Damage::EmptyLast, "a LAST fragment holds no bytes"),
        (
            Damage::TooLarge { found: 67_127_289 },
            "a record's fragments hold 67127289 bytes, over the limit of 67108864",
        ),
    ];
    for (damage, text) in cases {
        assert_eq!(damage.to_string(), text);
        let torn = FramingError {
            kind: FramingErrorKind::TornTail(damage.clone()),
            offset: 70,
        };
        assert_eq!(
            torn.to_string(),
            format!("framed file at offset 70: torn tail: {text}")
        );
        assert_eq!(torn.kind().damage(), &damage);
        let corrupt = FramingError {
            kind: FramingErrorKind::Corruption(damage.clone()),
            offset: 0,
        };
        assert_eq!(
            corrupt.to_string(),
            format!("framed file at offset 0: corruption: {text}")
        );
        assert_eq!(corrupt.kind().damage(), &damage);
        assert!(corrupt.source().is_none());
    }
}

/// One piece of a framed file: a fragment, or the padding before the
/// fragment that starts the next block, which belongs to that fragment's
/// record.
#[derive(Clone, Copy, Debug)]
struct Unit {
    start: usize,
    end: usize,
    padding: bool,
    record: usize,
}

/// A framed file, its records, and its units, laid out by hand.
struct Layout {
    records: Vec<Vec<u8>>,
    file: Vec<u8>,
    units: Vec<Unit>,
}

impl Layout {
    /// The records framed by the writer, and `units`, each `(start, end,
    /// padding, record)`, which must cover the file.
    fn new(records: Vec<Vec<u8>>, units: &[(usize, usize, bool, usize)]) -> Self {
        let refs: Vec<&[u8]> = records.iter().map(Vec::as_slice).collect();
        let file = frame(&refs);
        let units: Vec<Unit> = units
            .iter()
            .map(|&(start, end, padding, record)| Unit {
                start,
                end,
                padding,
                record,
            })
            .collect();
        let mut at = 0;
        for unit in &units {
            assert_eq!(unit.start, at, "the units cover the file in order");
            at = unit.end;
        }
        assert_eq!(at, file.len(), "the units cover the file");
        Self {
            records,
            file,
            units,
        }
    }

    /// Where record `index` ends.
    fn end_of(&self, index: usize) -> usize {
        self.units
            .iter()
            .filter(|unit| unit.record == index)
            .map(|unit| unit.end)
            .max()
            .unwrap()
    }

    /// How many records end at or before `at`.
    fn whole_before(&self, at: usize) -> usize {
        (0..self.records.len())
            .take_while(|&index| self.end_of(index) <= at)
            .count()
    }

    /// The start of the file's last block.
    fn last_block(&self) -> usize {
        (self.file.len() - 1) / BLOCK_BYTES * BLOCK_BYTES
    }

    /// Each offset, up to the file's length, within `window` bytes of the
    /// start or end of a unit, in order.
    fn near_edges(&self, window: usize) -> Vec<usize> {
        let mut offsets: Vec<usize> = self
            .units
            .iter()
            .flat_map(|unit| [unit.start, unit.end])
            .flat_map(|edge| edge.saturating_sub(window)..=edge + window)
            .filter(|&at| at <= self.file.len())
            .collect();
        offsets.sort_unstable();
        offsets.dedup();
        offsets
    }
}

/// A file of two blocks, laid out so that flipping each of its bytes in
/// turn costs little: seven records of 4,089 bytes, each a FULL fragment
/// of 4,096; a record that is a FIRST fragment for the rest of the first
/// block and a LAST of 100 bytes; an empty record; and one of 20 bytes.
fn two_blocks() -> Layout {
    let mut records: Vec<Vec<u8>> = (0..7).map(|seed| bytes(4_089, 20 + seed)).collect();
    records.extend([bytes(4_189, 27), Vec::new(), bytes(20, 28)]);
    let mut units: Vec<(usize, usize, bool, usize)> = (0..7)
        .map(|index| (4_096 * index, 4_096 * (index + 1), false, index))
        .collect();
    units.extend([
        (28_672, 32_768, false, 7),
        (32_768, 32_875, false, 7),
        (32_875, 32_882, false, 8),
        (32_882, 32_909, false, 9),
    ]);
    Layout::new(records, &units)
}

/// Three files that hold the rest of the kinds of fragment and padding.
fn more_layouts() -> Vec<Layout> {
    vec![
        // FULL, then FIRST, MIDDLE, and LAST, then an empty FULL and one
        // more, over three blocks.
        Layout::new(
            vec![
                bytes(10, 10),
                bytes(32_744 + FULL_ROOM + 100, 11),
                Vec::new(),
                bytes(20, 12),
            ],
            &[
                (0, 17, false, 0),
                (17, 32_768, false, 1),
                (32_768, 65_536, false, 1),
                (65_536, 65_643, false, 1),
                (65_643, 65_650, false, 2),
                (65_650, 65_677, false, 3),
            ],
        ),
        // Six bytes of padding.
        Layout::new(
            vec![bytes(FULL_ROOM - 6, 13), bytes(5, 14), bytes(3, 15)],
            &[
                (0, 32_762, false, 0),
                (32_762, 32_768, true, 1),
                (32_768, 32_780, false, 1),
                (32_780, 32_790, false, 2),
            ],
        ),
        // An empty FIRST in the last seven bytes of a block.
        Layout::new(
            vec![bytes(FULL_ROOM - 7, 16), bytes(12, 17), bytes(1, 18)],
            &[
                (0, 32_761, false, 0),
                (32_761, 32_768, false, 1),
                (32_768, 32_787, false, 1),
                (32_787, 32_795, false, 2),
            ],
        ),
    ]
}

/// Calls `check` with each of `items`, spread over the machine's threads,
/// because each call reads a file of up to three blocks and the tests
/// aren't optimized.
fn each_in_parallel(items: &[usize], check: impl Fn(usize) + Sync) {
    let threads = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
    std::thread::scope(|scope| {
        for first in 0..threads {
            let check = &check;
            scope.spawn(move || {
                for &item in items.iter().skip(first).step_by(threads) {
                    check(item);
                }
            });
        }
    });
}

/// Reads `file` at `position`, checking each record against `expected` in
/// turn, and returns how many it read, the error it stopped at, and its
/// offset then.
fn read_against(
    file: &[u8],
    position: FilePosition,
    expected: &[Vec<u8>],
) -> (usize, Option<FramingError>, u64) {
    let mut reader = Reader::new(file, position);
    let mut count = 0;
    let mut error = None;
    for item in reader.by_ref() {
        match item {
            Ok(record) => {
                assert!(
                    expected.get(count).is_some_and(|e| *e == *record),
                    "record {count} differs"
                );
                count += 1;
            }
            Err(err) => error = Some(err),
        }
    }
    (count, error, reader.offset())
}

/// Checks the file of `layout` cut to `cut` bytes. Whole records read
/// back. A cut at the end of a record is a clean end; any other is a torn
/// tail in the last file and corruption in an earlier one, at the start of
/// the first piece of the cut record that the cut runs through, or at the
/// cut when that record's pieces so far are whole.
fn check_cut(layout: &Layout, cut: usize) {
    let whole = layout.whole_before(cut);
    let valid = whole.checked_sub(1).map_or(0, |last| layout.end_of(last));
    let expected = (cut != valid).then(|| {
        layout
            .units
            .iter()
            .filter(|unit| unit.record == whole)
            .find(|unit| unit.end > cut)
            .map_or(cut, |unit| unit.start) as u64
    });
    for position in [Last, Earlier] {
        let (count, error, offset) = read_against(&layout.file[..cut], position, &layout.records);
        let found = error.map(|err| (err.offset(), err.kind().clone()));
        let class = match position {
            Last => FramingErrorKind::TornTail(Damage::CutOff),
            Earlier => FramingErrorKind::Corruption(Damage::CutOff),
        };
        assert_eq!(
            (count, found, offset),
            (whole, expected.map(|at| (at, class)), valid as u64),
            "cut at {cut} of {}, {position:?}",
            layout.file.len()
        );
    }
}

/// Checks the file of `layout` with the byte at `at` flipped. The reader
/// returns the records before the damaged one, never a wrong record, and
/// then the damage at the start of the fragment or padding that holds the
/// byte: a torn tail in the last block of the last file, and corruption
/// anywhere else.
fn check_flip(layout: &Layout, at: usize) {
    let file = &layout.file;
    let unit = layout
        .units
        .iter()
        .find(|unit| unit.start <= at && at < unit.end)
        .unwrap();
    let flipped = with_byte(file, at, !file[at]);
    let damage = if unit.padding {
        Damage::NonZeroPadding
    } else if matches!(at - unit.start, 4 | 5) {
        let length = u16::from_le_bytes([flipped[unit.start + 4], flipped[unit.start + 5]]);
        let size = HEADER_BYTES + usize::from(length);
        if size > BLOCK_BYTES - unit.start % BLOCK_BYTES {
            Damage::PastBlock { length }
        } else if unit.start + size > file.len() {
            Damage::CutOff
        } else {
            Damage::BadChecksum
        }
    } else {
        Damage::BadChecksum
    };
    let whole = layout.whole_before(unit.start);
    let valid = whole.checked_sub(1).map_or(0, |last| layout.end_of(last)) as u64;
    // Before the last block, both positions read the same.
    let in_last_block = unit.start >= layout.last_block();
    let positions: &[FilePosition] = if in_last_block {
        &[Last, Earlier]
    } else {
        &[Last]
    };
    for &position in positions {
        let kind = if position == Last && in_last_block {
            FramingErrorKind::TornTail(damage.clone())
        } else {
            FramingErrorKind::Corruption(damage.clone())
        };
        let (count, error, offset) = read_against(&flipped, position, &layout.records);
        let found = error.map(|err| (err.offset(), err.kind().clone()));
        assert_eq!(
            (count, found, offset),
            (whole, Some((unit.start as u64, kind)), valid),
            "byte {at} of {}, {position:?}",
            file.len()
        );
    }
}

#[test]
fn torn_tail_only_at_the_end_of_the_last_file() {
    // Every cut within 16 bytes of the start or end of a fragment or of
    // padding, which takes in each byte of every header and all padding,
    // and every cut at a multiple of 512 bytes, the sector size a torn
    // write keeps (`Tear::SECTOR` in `softshell-platform`). A cut further
    // inside a payload reads as the cuts at 512-byte multiples do.
    for layout in std::iter::once(two_blocks()).chain(more_layouts()) {
        let mut cuts = layout.near_edges(16);
        cuts.extend((0..=layout.file.len()).step_by(512));
        cuts.sort_unstable();
        cuts.dedup();
        each_in_parallel(&cuts, |cut| check_cut(&layout, cut));
    }
}

#[test]
fn every_flipped_byte_is_caught_where_its_fragment_starts() {
    // Flip each byte of a two-block file in turn, and in three more files,
    // each byte within 16 of the start or end of a fragment or of padding:
    // every header, all padding, and the edges of each payload.
    let layout = two_blocks();
    let every: Vec<usize> = (0..layout.file.len()).collect();
    each_in_parallel(&every, |at| check_flip(&layout, at));
    for layout in more_layouts() {
        let mut near: Vec<usize> = layout.near_edges(16);
        near.retain(|&at| at < layout.file.len());
        each_in_parallel(&near, |at| check_flip(&layout, at));
    }
}

/// Records for the property test: up to six, mostly short, some a few
/// blocks long, and some sized to end near a block's end.
fn records(rng: &mut Pcg32, size: u32) -> Vec<Vec<u8>> {
    let count = rng.range(0..u64::from(size / 16 + 1).min(7));
    (0..count)
        .map(|_| {
            let len = match rng.range(0..4) {
                0 => rng.range(0..16),
                1 => rng.range(0..u64::from(size) * 32 + 1),
                2 => rng.range(0..(BLOCK_BYTES * 3) as u64),
                _ => FULL_ROOM as u64 - rng.range(0..16),
            };
            bytes(usize::try_from(len).unwrap(), rng.next_u64())
        })
        .collect()
}

#[test]
fn framing_round_trips() {
    check_sized(
        "framed records read back in order, and frame to the same bytes",
        200,
        records,
        |records| {
            let refs: Vec<&[u8]> = records.iter().map(Vec::as_slice).collect();
            let file = frame(&refs);
            if frame(&refs) != file {
                return Err("two writers frame the records differently".to_owned());
            }
            for position in [Last, Earlier] {
                let (read, error, offset) = read(&file, position);
                if let Some(err) = error {
                    return Err(format!("{position:?}: {err}"));
                }
                if read != *records {
                    return Err(format!("{position:?}: other records read back"));
                }
                if offset != file.len() as u64 {
                    return Err(format!("{position:?}: the reader ends at {offset}"));
                }
            }
            Ok(())
        },
    );
}
