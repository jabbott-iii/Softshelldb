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

//! Reads over every kind of source, levels 1–6 included, which flushes
//! alone don't make until compaction comes with roadmap task M4.1: the
//! tests write the SST files and build the version by hand.

#![expect(
    clippy::indexing_slicing,
    reason = "test code indexes with known-good values"
)]

use std::collections::BTreeMap;
use std::io;

use softshell_platform::error::VfsErrorKind;
use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::OpKind;

use super::*;
use crate::batch::WriteBatch;
use crate::db::StorageOptions;
use crate::key::ValueKind;
use crate::manifest::VersionEdit;
use crate::sst::{TableOptions, TableWriter};
use crate::version::VersionSet;

fn dir() -> &'static Path {
    Path::new("db")
}

fn seq(n: u64) -> Sequence {
    Sequence::new(n).unwrap()
}

fn level(n: u8) -> Level {
    Level::new(n).unwrap()
}

/// One version a test writes: its user key, its sequence number, and a
/// put's value, or `None` for a tombstone.
type Write = (&'static str, u64, Option<&'static str>);

/// Writes `versions`, which are in internal-key order, to SST file
/// `number`.
fn table(vfs: &dyn Vfs, number: u64, versions: &[Write]) -> FileMeta {
    let limits = Limits::default();
    let mut writer =
        TableWriter::create(vfs, dir(), number, TableOptions::default(), &limits).unwrap();
    for (key, sequence, value) in versions {
        writer
            .add(key.as_bytes(), seq(*sequence), value.map(str::as_bytes))
            .unwrap();
    }
    FileMeta::from_table(number, &writer.finish().unwrap())
}

/// A memtable holding `versions`, whose sequence numbers follow each other
/// from the first.
fn memtable(versions: &[Write]) -> MemTable {
    let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    for (key, _, value) in versions {
        match value {
            Some(value) => batch.put(key.as_bytes(), value.as_bytes()).unwrap(),
            None => batch.delete(key.as_bytes()).unwrap(),
        }
    }
    let mut memtable = MemTable::new();
    memtable.apply(seq(versions[0].1), &batch).unwrap();
    memtable
}

/// What a read at a snapshot needs, and every version it holds.
struct Fixture {
    vfs: MemVfs,
    limits: Limits,
    /// Caches of the default sizes, which only this fixture's reads use.
    caches: Caches,
    memtables: Vec<MemTable>,
    version: Arc<Version>,
    versions: Vec<Write>,
}

impl Fixture {
    /// `files`, each a level and its versions, written to files numbered
    /// from 10, and `memtables`, newest first.
    fn new(files: &[(u8, &[Write])], memtables: &[&[Write]]) -> Self {
        let vfs = MemVfs::new();
        vfs.create_dir_all(dir()).unwrap();
        let mut set = VersionSet::new();
        let mut edit = VersionEdit::new();
        let mut versions = Vec::new();
        for (number, (at, written)) in (10..).zip(files) {
            edit.add_file(level(*at), table(&vfs, number, written));
            versions.extend_from_slice(written);
        }
        for written in memtables {
            versions.extend_from_slice(written);
        }
        let last = versions.iter().map(|(_, sequence, _)| *sequence).max();
        edit.set_last_sequence(seq(last.unwrap_or(0)));
        set.apply(&edit).unwrap();
        Self {
            vfs,
            limits: Limits::default(),
            caches: Caches::from_options(&StorageOptions::default()),
            memtables: memtables.iter().map(|written| memtable(written)).collect(),
            version: Arc::clone(set.current()),
            versions,
        }
    }

    fn tables(&self) -> Tables<'_> {
        Tables {
            vfs: &self.vfs,
            dir: dir(),
            limits: &self.limits,
            caches: &self.caches,
        }
    }

    fn get(&self, key: &str, at: u64) -> Result<Option<Vec<u8>>, StorageError> {
        get(
            self.tables(),
            &self.memtables,
            &self.version,
            key.as_bytes(),
            seq(at),
        )
    }

    fn iter(
        &self,
        range: &KeyRange,
        at: u64,
        direction: Direction,
    ) -> Result<StorageIter<'_>, StorageError> {
        StorageIter::new(
            self.tables(),
            &self.memtables,
            &self.version,
            range,
            seq(at),
            direction,
        )
    }

    /// Every key's value at `at`, as the versions say.
    fn model(&self, at: u64) -> BTreeMap<Vec<u8>, Vec<u8>> {
        let mut newest: BTreeMap<&str, (u64, Option<&str>)> = BTreeMap::new();
        for &(key, sequence, value) in &self.versions {
            if sequence <= at && newest.get(key).is_none_or(|(older, _)| *older < sequence) {
                newest.insert(key, (sequence, value));
            }
        }
        newest
            .into_iter()
            .filter_map(|(key, (_, value))| Some((key.into(), value?.into())))
            .collect()
    }

    /// The model's keys and values in `range`, walked in `direction`.
    fn expected(&self, range: &KeyRange, at: u64, direction: Direction) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut pairs: Vec<_> = self
            .model(at)
            .into_iter()
            .filter(|(key, _)| range.contains(key.as_slice()))
            .collect();
        if direction == Direction::Reverse {
            pairs.reverse();
        }
        pairs
    }
}

/// Sources of every kind, with keys from `a` to `z`. Each source holds
/// only versions older than every newer source's, as flushes and
/// compactions leave them: level 2 holds 1–7, level 1 8–12, level 0 13–17,
/// the immutable memtable 18–19, and the active memtable 20–21.
fn every_level() -> Fixture {
    Fixture::new(
        &[
            (
                2,
                &[
                    ("a", 1, Some("a1")),
                    ("b", 2, Some("b2")),
                    ("d", 3, Some("d3")),
                    ("f", 4, Some("f4")),
                ],
            ),
            (
                2,
                &[
                    ("m", 5, Some("m5")),
                    ("n", 6, Some("n6")),
                    ("p", 7, Some("p7")),
                ],
            ),
            (
                1,
                &[("b", 9, Some("b9")), ("c", 8, Some("c8")), ("d", 10, None)],
            ),
            (1, &[("n", 11, None), ("q", 12, Some("q12"))]),
            (0, &[("a", 13, Some("a13")), ("z", 14, Some("z14"))]),
            (
                0,
                &[
                    ("a", 16, None),
                    ("a", 15, Some("a15")),
                    ("m", 17, Some("m17")),
                ],
            ),
        ],
        &[
            &[("c", 20, Some("c20")), ("f", 21, None)],
            &[("c", 18, None), ("e", 19, Some("e19"))],
        ],
    )
}

/// Ranges with every kind of bound, a prefix, a range of one key, and
/// ranges that hold no key.
fn ranges() -> Vec<KeyRange> {
    let key = |key: &'static str| key.as_bytes();
    vec![
        KeyRange::all(),
        KeyRange::prefix(b""),
        KeyRange::prefix(b"a"),
        KeyRange::prefix(b"n"),
        KeyRange::new(Bound::Included(key("b")), Bound::Excluded(key("n"))),
        KeyRange::new(Bound::Excluded(key("b")), Bound::Included(key("p"))),
        KeyRange::new(Bound::Included(key("c")), Bound::Included(key("c"))),
        KeyRange::new(Bound::Unbounded, Bound::Excluded(key("m"))),
        KeyRange::new(Bound::Excluded(key("m")), Bound::Unbounded),
        KeyRange::new(Bound::Included(key("g")), Bound::Included(key("l"))),
        KeyRange::new(Bound::Included(key("z")), Bound::Excluded(key("a"))),
    ]
}

fn collect(iter: StorageIter<'_>) -> Vec<(Vec<u8>, Vec<u8>)> {
    iter.collect::<Result<_, _>>().unwrap()
}

fn assert_not_found<T: fmt::Debug>(result: Result<T, StorageError>, number: u64) {
    match result {
        Err(StorageError::Io(error)) => {
            assert_eq!(error.op(), OpKind::OpenRead);
            assert_eq!(error.path(), dir().join(table_name(number)));
            assert_eq!(error.kind(), VfsErrorKind::Io(io::ErrorKind::NotFound));
        }
        other => panic!("expected a missing file, got {other:?}"),
    }
}

#[test]
fn a_prefix_range_ends_at_the_first_key_after_its_keys() {
    let cases: [(&[u8], Bound<&[u8]>); 6] = [
        (b"ab", Bound::Excluded(b"ac")),
        (b"a\xFF", Bound::Excluded(b"b")),
        (b"a\xFE\xFF\xFF", Bound::Excluded(b"a\xFF")),
        (b"\x00", Bound::Excluded(b"\x01")),
        (b"\xFF\xFF", Bound::Unbounded),
        (b"", Bound::Unbounded),
    ];
    for (prefix, end) in cases {
        let range = KeyRange::prefix(prefix);
        assert_eq!(range.start_bound(), Bound::Included(prefix), "{prefix:?}");
        assert_eq!(range.end_bound(), end, "{prefix:?}");
    }
    let range = KeyRange::prefix(b"a\xFF");
    assert!(range.contains(&b"a\xFF"[..]));
    assert!(range.contains(&b"a\xFF\xFF\x00"[..]));
    assert!(!range.contains(&b"a"[..]));
    assert!(!range.contains(&b"a\xFE\xFF"[..]));
    assert!(!range.contains(&b"b"[..]));
    assert!(KeyRange::prefix(b"").contains(&b""[..]));
}

#[test]
fn a_key_range_holds_the_keys_between_its_bounds() {
    assert_eq!(KeyRange::default(), KeyRange::all());
    assert_eq!(KeyRange::all().start_bound(), Bound::Unbounded);
    assert_eq!(KeyRange::all().end_bound(), Bound::Unbounded);
    assert!(KeyRange::all().contains(&b""[..]));

    let range = KeyRange::new(Bound::Excluded(&b"a"[..]), Bound::Included(&b"c"[..]));
    assert_eq!(range.start_bound(), Bound::Excluded(&b"a"[..]));
    assert_eq!(range.end_bound(), Bound::Included(&b"c"[..]));
    assert!(!range.contains(&b"a"[..]));
    assert!(range.contains(&b"a\x00"[..]));
    assert!(range.contains(&b"c"[..]));
    assert!(!range.contains(&b"c\x00"[..]));
}

#[test]
fn a_key_range_shows_no_key_bytes() {
    let range = KeyRange::new(
        Bound::Included(&b"secret"[..]),
        Bound::Excluded(&b"hidden!"[..]),
    );
    assert_eq!(
        format!("{range:?}"),
        "KeyRange { start_bytes: Included(6), end_bytes: Excluded(7) }"
    );
    assert_eq!(
        format!("{:?}", KeyRange::all()),
        "KeyRange { start_bytes: Unbounded, end_bytes: Unbounded }"
    );
}

#[test]
fn a_range_overlaps_a_file_only_when_they_share_keys() {
    let file = |smallest: &str, largest: &str| FileMeta {
        number: 1,
        size: 1,
        smallest: InternalKey::new(smallest.as_bytes(), seq(2), ValueKind::Put),
        largest: InternalKey::new(largest.as_bytes(), seq(1), ValueKind::Put),
        smallest_sequence: seq(1),
        largest_sequence: seq(2),
    };
    use Bound::{Excluded, Included, Unbounded};

    let c_to_f = file("c", "f");
    let range = |start: Bound<&str>, end: Bound<&str>| {
        KeyRange::new(start.map(str::as_bytes), end.map(str::as_bytes))
    };
    let cases = [
        (range(Unbounded, Unbounded), true),
        (range(Included("a"), Included("b")), false),
        (range(Included("a"), Included("c")), true),
        (range(Included("a"), Excluded("c")), false),
        (range(Included("f"), Unbounded), true),
        (range(Excluded("f"), Unbounded), false),
        (range(Included("g"), Unbounded), false),
        (range(Unbounded, Excluded("c\x00")), true),
        (range(Included("d"), Included("e")), true),
        (range(Included("a"), Included("z")), true),
    ];
    for (range, overlaps) in cases {
        assert_eq!(range.overlaps(&c_to_f), overlaps, "{range:?}");
    }
}

#[test]
fn get_finds_each_key_in_the_newest_source_that_holds_it() {
    let fixture = every_level();
    let keys = [
        "", "a", "b", "c", "d", "e", "f", "g", "m", "n", "o", "p", "q", "r", "z", "zz",
    ];
    for at in 0..=22 {
        let model = fixture.model(at);
        for key in keys {
            assert_eq!(
                fixture.get(key, at).unwrap(),
                model.get(key.as_bytes()).cloned(),
                "{key} at {at}"
            );
        }
    }
    // Spot checks against the layout, so the model can't hide a mistake in
    // both.
    assert_eq!(fixture.get("p", 21).unwrap(), Some(b"p7".to_vec()));
    assert_eq!(fixture.get("q", 21).unwrap(), Some(b"q12".to_vec()));
    assert_eq!(fixture.get("a", 15).unwrap(), Some(b"a15".to_vec()));
    assert_eq!(fixture.get("a", 21).unwrap(), None);
    assert_eq!(fixture.get("c", 19).unwrap(), None);
    assert_eq!(fixture.get("c", 17).unwrap(), Some(b"c8".to_vec()));
    assert_eq!(fixture.get("d", 9).unwrap(), Some(b"d3".to_vec()));
    assert_eq!(fixture.get("d", 10).unwrap(), None);
}

#[test]
fn iter_merges_every_source_in_both_directions() {
    let fixture = every_level();
    for at in 0..=22 {
        for range in ranges() {
            for direction in [Direction::Forward, Direction::Reverse] {
                let found = collect(fixture.iter(&range, at, direction).unwrap());
                assert_eq!(
                    found,
                    fixture.expected(&range, at, direction),
                    "{range:?} at {at} {direction:?}"
                );
            }
        }
    }
    let keys: Vec<_> = collect(
        fixture
            .iter(&KeyRange::all(), 21, Direction::Forward)
            .unwrap(),
    )
    .into_iter()
    .map(|(key, _)| String::from_utf8(key).unwrap())
    .collect();
    assert_eq!(keys, ["b", "c", "e", "m", "p", "q", "z"]);
}

#[test]
fn a_file_outside_the_range_is_never_opened() {
    let fixture = every_level();
    // File 11, level 2's second file, holds `m` to `p`.
    fixture.vfs.remove(&dir().join(table_name(11))).unwrap();

    assert_eq!(fixture.get("a", 21).unwrap(), None);
    assert_eq!(fixture.get("g", 21).unwrap(), None);
    // Found in a newer source, so level 2 isn't searched.
    assert_eq!(fixture.get("m", 21).unwrap(), Some(b"m17".to_vec()));
    assert_eq!(fixture.get("n", 21).unwrap(), None);
    // Past every file of level 2.
    assert_eq!(fixture.get("q", 21).unwrap(), Some(b"q12".to_vec()));
    assert_not_found(fixture.get("p", 21), 11);

    let below_m = KeyRange::new(Bound::Unbounded, Bound::Excluded(&b"m"[..]));
    for direction in [Direction::Forward, Direction::Reverse] {
        let found = collect(fixture.iter(&below_m, 21, direction).unwrap());
        assert_eq!(found, fixture.expected(&below_m, 21, direction));
    }
    let past_p = KeyRange::new(Bound::Excluded(&b"p"[..]), Bound::Unbounded);
    let found = collect(fixture.iter(&past_p, 21, Direction::Reverse).unwrap());
    assert_eq!(found, fixture.expected(&past_p, 21, Direction::Reverse));
}

#[test]
fn a_level_opens_its_next_file_only_when_the_walk_reaches_it() {
    let fixture = every_level();
    fixture.vfs.remove(&dir().join(table_name(11))).unwrap();

    // Forward, level 2 opens file 10 first, and file 11 only once the walk
    // passes `f`: the error comes as an item, after the keys before it.
    let mut iter = fixture
        .iter(&KeyRange::all(), 21, Direction::Forward)
        .unwrap();
    let mut keys = Vec::new();
    let error = loop {
        match iter.next() {
            Some(Ok((key, _))) => keys.push(String::from_utf8(key).unwrap()),
            Some(Err(error)) => break error,
            None => panic!("the walk never reached file 11"),
        }
    };
    assert_eq!(keys, ["b", "c", "e"]);
    assert_not_found(Err::<(), _>(error), 11);
    assert!(iter.next().is_none());
    assert!(iter.next().is_none());

    // In reverse, file 11 is level 2's first, so `iter` itself fails.
    assert_not_found(fixture.iter(&KeyRange::all(), 21, Direction::Reverse), 11);
}

#[test]
fn a_version_found_twice_is_read_once() {
    // A memtable and a file holding the same versions, as a panic between
    // a flush's two changes could leave them.
    let versions: &[Write] = &[("a", 1, Some("a1")), ("b", 2, None), ("c", 3, Some("c3"))];
    let fixture = Fixture::new(&[(0, versions)], &[versions]);
    assert_eq!(fixture.get("a", 3).unwrap(), Some(b"a1".to_vec()));
    assert_eq!(fixture.get("b", 3).unwrap(), None);
    for direction in [Direction::Forward, Direction::Reverse] {
        let found = collect(fixture.iter(&KeyRange::all(), 3, direction).unwrap());
        let mut expected = vec![
            (b"a".to_vec(), b"a1".to_vec()),
            (b"c".to_vec(), b"c3".to_vec()),
        ];
        if direction == Direction::Reverse {
            expected.reverse();
        }
        assert_eq!(found, expected, "{direction:?}");
    }
}

#[test]
fn an_iterator_shows_no_key_bytes() {
    let fixture = every_level();
    let iter = fixture
        .iter(&KeyRange::prefix(b"secret"), 21, Direction::Reverse)
        .unwrap();
    assert_eq!(
        format!("{iter:?}"),
        "StorageIter { sources: 3, direction: Reverse, at: Sequence(21), done: false, .. }"
    );
}
