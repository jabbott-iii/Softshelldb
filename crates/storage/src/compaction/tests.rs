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
use std::ops::Bound;
use std::path::Path;
use std::time::{Duration, Instant};

use softshell_core::limits::Limits;
use softshell_core::rng::Pcg32;
use softshell_core::testing::check_sized;
use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::Vfs;

use super::*;
use crate::batch::WriteBatch;
use crate::cache::Caches;
use crate::commit::SyncPolicy;
use crate::db::{Snapshot, Storage};
use crate::manifest::VersionEdit;
use crate::sst::table_name;
use crate::version::VersionSet;

fn seq(n: u64) -> Sequence {
    Sequence::new(n).unwrap()
}

fn level(n: u8) -> Level {
    Level::new(n).unwrap()
}

fn dir() -> &'static Path {
    Path::new("db")
}

/// A file's metadata: its user keys run from `keys.0` to `keys.1`, and its
/// sequence numbers from `sequences.0` to `sequences.1`.
fn meta(number: u64, keys: (&str, &str), sequences: (u64, u64), size: u64) -> FileMeta {
    FileMeta {
        number,
        size,
        smallest: InternalKey::new(keys.0.as_bytes(), seq(sequences.1), ValueKind::Put),
        largest: InternalKey::new(keys.1.as_bytes(), seq(sequences.0), ValueKind::Put),
        smallest_sequence: seq(sequences.0),
        largest_sequence: seq(sequences.1),
    }
}

/// A version holding `files`, each at its level.
fn version(files: Vec<(u8, FileMeta)>) -> Arc<Version> {
    let mut set = VersionSet::new();
    let mut edit = VersionEdit::new();
    edit.set_last_sequence(seq(1000));
    for (at, file) in files {
        edit.add_file(level(at), file);
    }
    set.apply(&edit).unwrap();
    Arc::clone(set.current())
}

/// A file of 100 bytes with sequence numbers 1–10.
fn small(number: u64, keys: (&str, &str)) -> FileMeta {
    meta(number, keys, (1, 10), 100)
}

fn settings(trigger: usize, l1: u64) -> Settings {
    Settings {
        target_file_bytes: 0,
        l1_target_bytes: NonZeroU64::new(l1).unwrap(),
        l0_compaction_trigger: NonZeroUsize::new(trigger).unwrap(),
    }
}

/// No snapshot, no filter, and a visible sequence number past every file.
fn open_horizon() -> Horizon {
    Horizon::new(seq(1000), [], Vec::new())
}

fn filter(prefix: &str, dropped_at: u64) -> Filter {
    Filter {
        prefix: prefix.as_bytes().to_vec(),
        dropped_at: seq(dropped_at),
    }
}

fn numbers(files: &[Arc<FileMeta>]) -> Vec<u64> {
    files.iter().map(|file| file.number).collect()
}

/// The level, input numbers, and next-level numbers of a merge.
fn merge_of(work: Option<Work>) -> (u8, Vec<u64>, Vec<u64>) {
    match work {
        Some(Work::Merge {
            level,
            inputs,
            next,
        }) => (level.get(), numbers(&inputs), numbers(&next)),
        other => panic!("expected a merge, got {other:?}"),
    }
}

fn no_cursors() -> [Option<Vec<u8>>; LEVELS] {
    Default::default()
}

#[test]
fn level_targets_grow_tenfold_and_saturate() {
    let sizes = settings(4, 100);
    let targets: Vec<u64> = (1..=6).map(|n| sizes.target(level(n))).collect();
    assert_eq!(
        targets,
        [100, 1_000, 10_000, 100_000, 1_000_000, 10_000_000]
    );
    let huge = settings(4, u64::MAX / 2);
    assert_eq!(huge.target(level(1)), u64::MAX / 2);
    assert_eq!(huge.target(level(2)), u64::MAX);
    assert_eq!(below(level(5)), Some(level(6)));
    assert_eq!(below(Level::MAX), None);
}

#[test]
fn stripes_group_the_versions_that_the_same_views_see() {
    let horizon = Horizon::new(seq(100), [seq(50), seq(10), seq(50)], Vec::new());
    assert_eq!(horizon.oldest(), seq(10));
    let stripes: Vec<Option<usize>> = [5, 10, 11, 50, 51, 100, 101]
        .into_iter()
        .map(|n| horizon.stripe(seq(n)))
        .collect();
    assert_eq!(
        stripes,
        [Some(0), Some(0), Some(1), Some(1), Some(2), Some(2), None]
    );
    // A snapshot past the floor, such as a writer view, adds a view, and
    // versions past the floor are still in no stripe.
    let horizon = Horizon::new(seq(100), [seq(150)], Vec::new());
    assert_eq!(horizon.oldest(), seq(100));
    assert_eq!(horizon.stripe(seq(120)), None);
    assert_eq!(open_horizon().oldest(), seq(1000));
}

#[test]
fn a_filter_applies_once_every_view_is_past_its_drop() {
    let horizon = Horizon::new(seq(30), [], vec![filter("a", 20)]);
    assert!(horizon.filtered(b"ab", seq(19)));
    assert!(horizon.filtered(b"a", seq(1)));
    assert!(!horizon.filtered(b"ab", seq(20)));
    assert!(!horizon.filtered(b"b", seq(5)));
    let held = Horizon::new(seq(30), [seq(19)], vec![filter("a", 20)]);
    assert!(!held.filtered(b"ab", seq(5)));
    let at_drop = Horizon::new(seq(30), [seq(20)], vec![filter("a", 20)]);
    assert!(at_drop.filtered(b"ab", seq(5)));
}

#[test]
fn a_file_is_removable_only_when_every_version_in_it_is_filtered() {
    let horizon = Horizon::new(seq(30), [], vec![filter("a", 20)]);
    assert!(horizon.removable(&meta(1, ("a1", "a9"), (1, 19), 10)));
    assert!(!horizon.removable(&meta(2, ("a1", "b"), (1, 19), 10)));
    assert!(!horizon.removable(&meta(3, ("0", "a9"), (1, 19), 10)));
    assert!(!horizon.removable(&meta(4, ("a1", "a9"), (1, 20), 10)));
    let held = Horizon::new(seq(30), [seq(10)], vec![filter("a", 20)]);
    assert!(!held.removable(&meta(5, ("a1", "a9"), (1, 9), 10)));
    assert!(!open_horizon().removable(&meta(6, ("a1", "a9"), (1, 9), 10)));
}

/// The versions `(user key, sequence, kind)` that a merge into `output`
/// over `version` keeps, given in internal-key order.
fn kept(
    horizon: &Horizon,
    version: &Version,
    output: u8,
    versions: &[(&str, u64, ValueKind)],
) -> Vec<(String, u64)> {
    let mut retention = Retention::new(horizon, version, level(output));
    versions
        .iter()
        .filter(|(key, sequence, kind)| {
            retention.keep(&InternalKey::new(key.as_bytes(), seq(*sequence), *kind))
        })
        .map(|(key, sequence, _)| ((*key).to_owned(), *sequence))
        .collect()
}

const PUT: ValueKind = ValueKind::Put;
const DELETE: ValueKind = ValueKind::Delete;

#[test]
fn a_newer_version_hides_older_ones_in_its_stripe() {
    let horizon = Horizon::new(seq(100), [], Vec::new());
    let versions = [
        ("k", 90, PUT),
        ("k", 80, PUT),
        ("k", 70, DELETE),
        ("k", 60, PUT),
        ("m", 50, PUT),
    ];
    assert_eq!(
        kept(&horizon, &Version::default(), 1, &versions),
        [("k".to_owned(), 90), ("m".to_owned(), 50)]
    );
}

#[test]
fn a_snapshot_between_two_versions_keeps_the_older_one() {
    let horizon = Horizon::new(seq(100), [seq(75)], Vec::new());
    let versions = [
        ("k", 90, PUT),
        ("k", 80, PUT),
        ("k", 70, PUT),
        ("k", 60, PUT),
    ];
    assert_eq!(
        kept(&horizon, &Version::default(), 1, &versions),
        [("k".to_owned(), 90), ("k".to_owned(), 70)]
    );
}

#[test]
fn every_version_past_the_floor_is_kept() {
    let horizon = Horizon::new(seq(50), [], Vec::new());
    let versions = [
        ("k", 90, PUT),
        ("k", 80, DELETE),
        ("k", 40, PUT),
        ("k", 30, PUT),
    ];
    assert_eq!(
        kept(&horizon, &Version::default(), 1, &versions),
        [
            ("k".to_owned(), 90),
            ("k".to_owned(), 80),
            ("k".to_owned(), 40)
        ]
    );
}

#[test]
fn a_tombstone_every_view_sees_is_dropped_when_no_deeper_level_holds_its_key() {
    let horizon = Horizon::new(seq(100), [], Vec::new());
    let versions = [("k", 70, DELETE), ("k", 60, PUT), ("m", 50, DELETE)];
    let elsewhere = version(vec![(2, small(1, ("n", "z")))]);
    assert_eq!(kept(&horizon, &elsewhere, 1, &versions), []);
}

#[test]
fn a_tombstone_stays_while_a_deeper_level_may_hold_its_key() {
    let horizon = Horizon::new(seq(100), [], Vec::new());
    let versions = [("k", 70, DELETE), ("k", 60, PUT)];
    for at in 2..=6 {
        let deeper = version(vec![(at, small(1, ("j", "l")))]);
        assert_eq!(
            kept(&horizon, &deeper, 1, &versions),
            [("k".to_owned(), 70)],
            "a file at level {at}"
        );
    }
    // A file at the output level itself is among the merge's inputs.
    let same = version(vec![(1, small(1, ("j", "l")))]);
    assert_eq!(kept(&horizon, &same, 1, &versions), []);
}

#[test]
fn a_tombstone_newer_than_a_snapshot_is_kept() {
    let horizon = Horizon::new(seq(100), [seq(65)], Vec::new());
    let versions = [("k", 70, DELETE), ("k", 60, PUT)];
    assert_eq!(
        kept(&horizon, &Version::default(), 1, &versions),
        [("k".to_owned(), 70), ("k".to_owned(), 60)]
    );
}

#[test]
fn a_filter_drops_the_versions_older_than_its_drop() {
    let horizon = Horizon::new(seq(100), [], vec![filter("a", 50)]);
    let versions = [
        ("a1", 60, PUT),
        ("a2", 40, PUT),
        ("a2", 30, PUT),
        ("b", 40, PUT),
    ];
    assert_eq!(
        kept(&horizon, &Version::default(), 1, &versions),
        [("a1".to_owned(), 60), ("b".to_owned(), 40)]
    );
}

#[test]
fn nothing_is_due_below_the_trigger_and_the_targets() {
    let files = version(vec![
        (0, small(1, ("a", "b"))),
        (0, small(2, ("a", "b"))),
        (0, small(3, ("a", "b"))),
        (1, meta(4, ("a", "b"), (1, 10), 99)),
        (2, meta(5, ("a", "b"), (1, 10), 999)),
    ]);
    let chosen = choose(
        &files,
        &BTreeSet::new(),
        &mut no_cursors(),
        &settings(4, 100),
        &open_horizon(),
    );
    assert_eq!(chosen, None);
}

#[test]
fn a_level_is_due_once_its_score_reaches_one() {
    let at_trigger = version(vec![(0, small(1, ("a", "b"))), (0, small(2, ("c", "d")))]);
    let chosen = choose(
        &at_trigger,
        &BTreeSet::new(),
        &mut no_cursors(),
        &settings(2, 100),
        &open_horizon(),
    );
    assert_eq!(merge_of(chosen), (0, vec![1], vec![]));
    let at_target = version(vec![(1, meta(1, ("a", "b"), (1, 10), 100))]);
    let chosen = choose(
        &at_target,
        &BTreeSet::new(),
        &mut no_cursors(),
        &settings(2, 100),
        &open_horizon(),
    );
    assert_eq!(merge_of(chosen), (1, vec![1], vec![]));
}

/// Level 0 oldest first: 1 [c, e], 2 [a, b], 3 [d, g], 4 [f, h], 5 [x, z];
/// level 1: 6 [a, c], 7 [g, k], 8 [m, p].
fn level_zero_tree() -> Arc<Version> {
    version(vec![
        (0, small(1, ("c", "e"))),
        (0, small(2, ("a", "b"))),
        (0, small(3, ("d", "g"))),
        (0, small(4, ("f", "h"))),
        (0, small(5, ("x", "z"))),
        (1, small(6, ("a", "c"))),
        (1, small(7, ("g", "k"))),
        (1, small(8, ("m", "p"))),
    ])
}

#[test]
fn level_zero_takes_the_oldest_file_and_every_file_overlapping_the_range_taken() {
    let chosen = choose(
        &level_zero_tree(),
        &BTreeSet::new(),
        &mut no_cursors(),
        &settings(4, 1 << 40),
        &open_horizon(),
    );
    assert_eq!(merge_of(chosen), (0, vec![1, 3, 4], vec![6, 7]));
}

#[test]
fn a_busy_file_blocks_the_level_zero_compaction_that_needs_it() {
    for busy in [2, 7] {
        let chosen = choose(
            &level_zero_tree(),
            &BTreeSet::from([busy]),
            &mut no_cursors(),
            &settings(4, 1 << 40),
            &open_horizon(),
        );
        assert_eq!(chosen, None, "file {busy} busy");
    }
    // A busy level-1 file that the compaction doesn't need blocks nothing.
    let chosen = choose(
        &level_zero_tree(),
        &BTreeSet::from([8]),
        &mut no_cursors(),
        &settings(4, 1 << 40),
        &open_horizon(),
    );
    assert_eq!(merge_of(chosen), (0, vec![1, 3, 4], vec![6, 7]));
}

#[test]
fn the_highest_score_goes_first() {
    // Level 0 scores 4 / 4, level 1 300 / 100, and level 2 2,000 / 1,000.
    let files = version(vec![
        (0, small(1, ("a", "b"))),
        (0, small(2, ("a", "b"))),
        (0, small(3, ("a", "b"))),
        (0, small(4, ("a", "b"))),
        (1, small(5, ("a", "b"))),
        (1, small(6, ("c", "d"))),
        (1, small(7, ("e", "f"))),
        (2, meta(8, ("a", "z"), (1, 10), 2_000)),
    ]);
    let chosen = choose(
        &files,
        &BTreeSet::new(),
        &mut no_cursors(),
        &settings(4, 100),
        &open_horizon(),
    );
    assert_eq!(merge_of(chosen), (1, vec![5], vec![8]));
    // With level 1's file and level 2's busy, level 0 is next, and its
    // compaction needs level 1's files too.
    let chosen = choose(
        &files,
        &BTreeSet::from([5, 8]),
        &mut no_cursors(),
        &settings(4, 100),
        &open_horizon(),
    );
    assert_eq!(chosen, None);
}

#[test]
fn a_deeper_level_goes_round_robin() {
    let files = version(vec![
        (1, small(1, ("a", "b"))),
        (1, small(2, ("c", "d"))),
        (1, small(3, ("e", "f"))),
        (2, small(4, ("b", "c"))),
    ]);
    let sizes = settings(4, 100);
    let mut cursors = no_cursors();
    let mut picks = Vec::new();
    for _ in 0..4 {
        picks.push(merge_of(choose(
            &files,
            &BTreeSet::new(),
            &mut cursors,
            &sizes,
            &open_horizon(),
        )));
    }
    assert_eq!(
        picks,
        [
            (1, vec![1], vec![4]),
            (1, vec![2], vec![4]),
            (1, vec![3], vec![]),
            (1, vec![1], vec![4]),
        ]
    );
    assert_eq!(cursors[1].as_deref(), Some(&b"b"[..]));
    // A busy file, or one whose next-level files are busy, is passed over.
    let mut cursors = no_cursors();
    let chosen = choose(
        &files,
        &BTreeSet::from([4]),
        &mut cursors,
        &sizes,
        &open_horizon(),
    );
    assert_eq!(merge_of(chosen), (1, vec![3], vec![]));
}

#[test]
fn level_six_is_never_compacted() {
    let files = version(vec![(6, meta(1, ("a", "z"), (1, 10), u64::MAX / 2))]);
    let chosen = choose(
        &files,
        &BTreeSet::new(),
        &mut no_cursors(),
        &settings(1, 1),
        &open_horizon(),
    );
    assert_eq!(chosen, None);
    let files = version(vec![
        (5, meta(1, ("a", "c"), (1, 10), u64::MAX / 2)),
        (6, small(2, ("b", "d"))),
    ]);
    let chosen = choose(
        &files,
        &BTreeSet::new(),
        &mut no_cursors(),
        &settings(1, 1),
        &open_horizon(),
    );
    assert_eq!(merge_of(chosen), (5, vec![1], vec![2]));
}

#[test]
fn files_a_filter_made_dead_are_removed_first() {
    let files = version(vec![
        (0, small(1, ("a", "b"))),
        (0, small(2, ("a", "b"))),
        (3, small(3, ("p1", "p9"))),
        (4, small(4, ("p", "q"))),
    ]);
    let horizon = Horizon::new(seq(100), [], vec![filter("p", 11)]);
    let chosen = choose(
        &files,
        &BTreeSet::new(),
        &mut no_cursors(),
        &settings(2, 1 << 40),
        &horizon,
    );
    match chosen {
        Some(Work::Remove(removed)) => {
            let removed: Vec<(u8, u64)> = removed
                .iter()
                .map(|(at, file)| (at.get(), file.number))
                .collect();
            assert_eq!(removed, [(3, 3)]);
        }
        other => panic!("expected a removal, got {other:?}"),
    }
    // A busy file waits for the compaction that holds it.
    let chosen = choose(
        &files,
        &BTreeSet::from([3]),
        &mut no_cursors(),
        &settings(2, 1 << 40),
        &horizon,
    );
    assert_eq!(merge_of(chosen), (0, vec![1, 2], vec![]));
}

fn key_range(start: &str, end: &str) -> KeyRange {
    KeyRange::new(
        Bound::Included(start.as_bytes()),
        Bound::Included(end.as_bytes()),
    )
}

#[test]
fn a_range_compaction_takes_every_file_of_the_level_in_the_range() {
    let files = version(vec![
        (0, small(1, ("c", "e"))),
        (0, small(2, ("a", "b"))),
        (1, small(3, ("a", "b"))),
        (1, small(4, ("c", "d"))),
        (1, small(5, ("e", "f"))),
        (1, small(6, ("x", "y"))),
        (2, small(7, ("b", "c"))),
        (2, small(8, ("f", "g"))),
    ]);
    let pick = |at: u8, range: &KeyRange, busy: &[u64]| {
        let busy: BTreeSet<u64> = busy.iter().copied().collect();
        pick_range(&files, &busy, level(at), range)
    };
    let merge = |picked: RangePick| match picked {
        RangePick::Work(work) => merge_of(Some(work)),
        other => panic!("expected a merge, got {other:?}"),
    };
    // Files 4 and 5 cover c to f, so level 2's files 7 [b, c] and 8 [f, g]
    // both overlap them.
    assert_eq!(
        merge(pick(1, &key_range("c", "e"), &[])),
        (1, vec![4, 5], vec![7, 8])
    );
    assert_eq!(
        merge(pick(0, &key_range("a", "a"), &[])),
        (0, vec![2], vec![3])
    );
    assert_eq!(
        merge(pick(0, &KeyRange::all(), &[])),
        (0, vec![1, 2], vec![3, 4, 5])
    );
    assert_eq!(pick(1, &key_range("m", "n"), &[]), RangePick::Nothing);
    assert_eq!(pick(6, &KeyRange::all(), &[]), RangePick::Nothing);
    assert_eq!(pick(1, &key_range("c", "e"), &[8]), RangePick::Busy);
    // Any busy level-0 file holds back every level-0 compaction.
    assert_eq!(pick(0, &key_range("a", "a"), &[1]), RangePick::Busy);
}

#[test]
fn a_rewrite_takes_one_file_of_the_level_in_the_range_that_isnt_skipped() {
    let files = version(vec![
        (1, small(4, ("c", "d"))),
        (2, small(1, ("a", "b"))),
        (2, small(2, ("c", "d"))),
        (2, small(3, ("e", "f"))),
    ]);
    let pick = |busy: &[u64], skip: &[u64], range: &KeyRange| {
        let busy: BTreeSet<u64> = busy.iter().copied().collect();
        let skip: BTreeSet<u64> = skip.iter().copied().collect();
        match pick_rewrite(&files, &busy, level(2), range, &skip) {
            RangePick::Work(Work::Rewrite { level, file }) => {
                format!("rewrite {} at {}", file.number, level.get())
            }
            RangePick::Work(other) => panic!("expected a rewrite, got {other:?}"),
            RangePick::Nothing => "nothing".to_owned(),
            RangePick::Busy => "busy".to_owned(),
        }
    };
    let middle = key_range("c", "e");
    assert_eq!(pick(&[], &[], &middle), "rewrite 2 at 2");
    assert_eq!(pick(&[], &[2], &middle), "rewrite 3 at 2");
    assert_eq!(pick(&[2], &[], &middle), "rewrite 3 at 2");
    assert_eq!(pick(&[2, 3], &[], &middle), "busy");
    assert_eq!(pick(&[2], &[3], &middle), "busy");
    assert_eq!(pick(&[], &[2, 3], &middle), "nothing");
    assert_eq!(pick(&[], &[], &key_range("m", "n")), "nothing");
    assert_eq!(pick(&[], &[], &KeyRange::all()), "rewrite 1 at 2");
}

/// One version for [`table`]: a user key, a sequence number, and a value,
/// or `None` for a tombstone.
type Entry<'a> = (&'a [u8], u64, Option<&'a [u8]>);

/// Writes SST file `number` holding `versions`, in internal-key order.
fn table(vfs: &dyn Vfs, number: u64, versions: &[Entry<'_>]) -> Arc<FileMeta> {
    let mut writer = TableWriter::create(
        vfs,
        dir(),
        number,
        TableOptions::default(),
        &Limits::default(),
    )
    .unwrap();
    for (key, sequence, value) in versions {
        writer.add(key, seq(*sequence), *value).unwrap();
    }
    Arc::new(FileMeta::from_table(number, &writer.finish().unwrap()))
}

/// Default limits that live as long as the test.
static LIMITS: std::sync::LazyLock<Limits> = std::sync::LazyLock::new(Limits::default);

/// Caches turned off, because tests running at once give their files the
/// same numbers, and one test's cached file would serve another's read.
static NO_CACHES: std::sync::LazyLock<Caches> = std::sync::LazyLock::new(|| Caches::new(0, 0));

fn tables(vfs: &dyn Vfs) -> Tables<'_> {
    Tables {
        vfs,
        dir: dir(),
        limits: &LIMITS,
        caches: &NO_CACHES,
    }
}

/// Every version in the files, in order, as `(user key, sequence)`.
fn contents(vfs: &dyn Vfs, files: &[FileMeta]) -> Vec<(Vec<u8>, u64)> {
    files
        .iter()
        .flat_map(|file| {
            tables(vfs)
                .open(file)
                .unwrap()
                .iter()
                .map(|entry| {
                    let entry = entry.unwrap();
                    (entry.user_key().to_vec(), entry.sequence().get())
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

#[test]
fn outputs_split_only_between_two_user_keys() {
    let vfs = MemVfs::new();
    let value = [7_u8; 1500];
    // Three keys, with many versions each, kept by a floor below them all.
    let mut versions: Vec<Entry<'_>> = Vec::new();
    for (key, base) in [(&b"a"[..], 100), (b"b", 200), (b"c", 300)] {
        for n in (0..20).rev() {
            versions.push((key, base + n, Some(&value[..])));
        }
    }
    let input = table(&vfs, 1, &versions);
    let mut next_number = 10;
    let outputs = merge(
        tables(&vfs),
        level(1),
        &[&input],
        &Version::default(),
        &Horizon::new(Sequence::ZERO, [], Vec::new()),
        0,
        || {
            next_number += 1;
            Ok(next_number)
        },
    )
    .unwrap();
    // A target of 0 starts a new file at each new user key, and never
    // between two versions of one key.
    let ranges: Vec<(Vec<u8>, Vec<u8>, u64)> = outputs
        .iter()
        .map(|file| {
            (
                file.smallest.user_key().to_vec(),
                file.largest.user_key().to_vec(),
                file.number,
            )
        })
        .collect();
    assert_eq!(
        ranges,
        [
            (b"a".to_vec(), b"a".to_vec(), 11),
            (b"b".to_vec(), b"b".to_vec(), 12),
            (b"c".to_vec(), b"c".to_vec(), 13),
        ]
    );
    let expected: Vec<(Vec<u8>, u64)> = versions
        .iter()
        .map(|(key, sequence, _)| (key.to_vec(), *sequence))
        .collect();
    assert_eq!(contents(&vfs, &outputs), expected);
}

#[test]
fn a_merge_keeps_the_newest_version_of_each_key_from_every_input() {
    let vfs = MemVfs::new();
    let older = table(
        &vfs,
        1,
        &[
            (b"a", 1, Some(b"1")),
            (b"b", 2, Some(b"2")),
            (b"c", 3, Some(b"3")),
        ],
    );
    let newer = table(&vfs, 2, &[(b"b", 5, None), (b"c", 4, Some(b"4"))]);
    let mut next_number = 10;
    let outputs = merge(
        tables(&vfs),
        level(1),
        &[&newer, &older],
        &Version::default(),
        &open_horizon(),
        1 << 20,
        || {
            next_number += 1;
            Ok(next_number)
        },
    )
    .unwrap();
    assert_eq!(numbers_of(&outputs), [11]);
    assert_eq!(
        contents(&vfs, &outputs),
        [(b"a".to_vec(), 1), (b"c".to_vec(), 4)]
    );
}

fn numbers_of(files: &[FileMeta]) -> Vec<u64> {
    files.iter().map(|file| file.number).collect()
}

#[test]
fn a_merge_that_drops_every_version_writes_no_file() {
    let vfs = MemVfs::new();
    let input = table(&vfs, 1, &[(b"a", 2, None), (b"a", 1, Some(b"x"))]);
    let outputs = merge(
        tables(&vfs),
        level(1),
        &[&input],
        &Version::default(),
        &open_horizon(),
        0,
        || panic!("no file is needed"),
    )
    .unwrap();
    assert_eq!(outputs, []);
}

#[test]
fn a_merge_never_reads_a_file_a_filter_made_dead() {
    let vfs = MemVfs::new();
    let kept = table(&vfs, 1, &[(b"b", 3, Some(b"x"))]);
    // File 2 doesn't exist: opening it would fail.
    let dead = Arc::new(meta(2, ("a1", "a9"), (1, 2), 100));
    let mut next_number = 10;
    let outputs = merge(
        tables(&vfs),
        level(1),
        &[&dead, &kept],
        &Version::default(),
        &Horizon::new(seq(100), [], vec![filter("a", 50)]),
        0,
        || {
            next_number += 1;
            Ok(next_number)
        },
    )
    .unwrap();
    assert_eq!(contents(&vfs, &outputs), [(b"b".to_vec(), 3)]);
    let missing = merge(
        tables(&vfs),
        level(1),
        &[&Arc::new(meta(2, ("a1", "a9"), (1, 2), 100))],
        &Version::default(),
        &open_horizon(),
        0,
        || Ok(99),
    );
    assert!(matches!(missing, Err(StorageError::Io(_))), "{missing:?}");
}

#[test]
fn a_work_lists_its_files_with_their_levels() {
    let work = Work::Merge {
        level: level(2),
        inputs: vec![Arc::new(small(1, ("a", "b")))],
        next: vec![
            Arc::new(small(2, ("a", "b"))),
            Arc::new(small(3, ("c", "d"))),
        ],
    };
    let files: Vec<(u8, u64)> = work
        .files()
        .iter()
        .map(|(at, file)| (at.get(), file.number))
        .collect();
    assert_eq!(files, [(2, 1), (3, 2), (3, 3)]);
    assert_eq!(work.output(), Some(level(3)));
    let rewrite = Work::Rewrite {
        level: Level::MAX,
        file: Arc::new(small(4, ("a", "b"))),
    };
    let files: Vec<(u8, u64)> = rewrite
        .files()
        .iter()
        .map(|(at, file)| (at.get(), file.number))
        .collect();
    assert_eq!(files, [(6, 4)]);
    assert_eq!(rewrite.output(), Some(Level::MAX));
    let remove = Work::Remove(vec![(level(1), Arc::new(small(5, ("a", "b"))))]);
    assert_eq!(remove.output(), None);
    let shown = format!("{:?}", filter("secret", 3));
    assert_eq!(shown, "Filter { prefix_bytes: 6, dropped_at: Sequence(3) }");
}

/// An operation of a `compaction_invariants` workload.
#[derive(Debug)]
enum Op {
    /// Puts, or deletes with `None`, in one commit.
    Write(Vec<(Vec<u8>, Option<Vec<u8>>)>),
    /// Takes a snapshot and keeps it.
    Snapshot,
    /// Drops the kept snapshot at this index, modulo their number.
    Release(usize),
    Flush,
    /// Compacts the keys from one byte to another.
    Compact(u8, u8),
}

#[derive(Debug)]
struct Workload {
    options: StorageOptions,
    ops: Vec<Op>,
}

fn pick<T: Copy>(rng: &mut Pcg32, from: &[T]) -> T {
    from[usize::try_from(rng.range(0..u64::try_from(from.len()).unwrap())).unwrap()]
}

fn workload(rng: &mut Pcg32, size: u32) -> Workload {
    let options = StorageOptions {
        background: BackgroundMode::Inline,
        memtable_bytes: pick(rng, &[0, 64, 256, 1024]),
        target_file_bytes: pick(rng, &[0, 128, 1024]),
        l1_target_bytes: NonZeroU64::new(pick(rng, &[1, 256, 2048])).unwrap(),
        l0_compaction_trigger: NonZeroUsize::new(pick(rng, &[1, 2, 4])).unwrap(),
        ..StorageOptions::default()
    };
    let ops = (0..size * 2 + 10)
        .map(|_| match rng.range(0..16) {
            0 | 1 => Op::Snapshot,
            2 => Op::Release(usize::try_from(rng.next_u32()).unwrap()),
            3 => Op::Flush,
            4 => Op::Compact(pick(rng, b"ac"), pick(rng, b"dz")),
            _ => Op::Write(
                (0..rng.range(1..5))
                    .map(|_| {
                        let key = vec![pick(rng, b"abcdefgh"), pick(rng, b"xyz")];
                        let value = (rng.range(0..4) != 0).then(|| vec![7; 40]);
                        (key, value)
                    })
                    .collect(),
            ),
        })
        .collect();
    Workload { options, ops }
}

/// Checks invariants 6, 7, and 9 of the storage spec: no two files of a
/// level past 0 share a user key, no file holds a sequence number past
/// `last_sequence`, and every file a live version lists is on disk.
fn check_invariants(vfs: &MemVfs, storage: &Storage, snapshots: &[Snapshot]) -> Result<(), String> {
    let versions = storage.tree().versions();
    let current = versions.current();
    for n in 1..=6 {
        for pair in current.files(level(n)).windows(2) {
            if pair[0].largest.user_key() >= pair[1].smallest.user_key() {
                return Err(format!(
                    "level {n}: files {} and {} share a user key",
                    pair[0].number, pair[1].number
                ));
            }
        }
    }
    if let Some((_, file)) = current
        .all_files()
        .find(|(_, file)| file.largest_sequence > versions.last_sequence())
    {
        return Err(format!(
            "file {} holds sequence numbers past the last",
            file.number
        ));
    }
    let pinned = snapshots.iter().map(Snapshot::version);
    for version in std::iter::once(current).chain(pinned) {
        for (at, file) in version.all_files() {
            if vfs.file_size(&dir().join(table_name(file.number))).is_err() {
                return Err(format!(
                    "file {} at {at}, which a live version lists, is gone",
                    file.number
                ));
            }
        }
    }
    let (busy, _) = storage.tree().compaction_state();
    if !busy.is_empty() {
        return Err(format!("files {busy:?} are still held"));
    }
    Ok(())
}

/// The SST files in the database directory.
fn files_on_disk(vfs: &MemVfs) -> BTreeSet<u64> {
    vfs.list_dir(dir())
        .unwrap()
        .into_iter()
        .filter_map(|name| {
            name.to_str()?
                .strip_suffix(".sst")
                .and_then(|n| n.parse().ok())
        })
        .collect()
}

#[test]
fn compaction_invariants() {
    check_sized(
        "levels past 0 never overlap, and no file a live version lists is deleted",
        48,
        workload,
        |workload| {
            let vfs = Arc::new(MemVfs::new());
            let storage = Storage::open(vfs.clone(), dir(), workload.options.clone())
                .map_err(|err| err.to_string())?;
            let mut snapshots: Vec<Snapshot> = Vec::new();
            for (n, op) in workload.ops.iter().enumerate() {
                let result = match op {
                    Op::Write(writes) => {
                        let mut batch = WriteBatch::new(1 << 20, &Limits::default());
                        for (key, value) in writes {
                            match value {
                                Some(value) => batch.put(key, value).unwrap(),
                                None => batch.delete(key).unwrap(),
                            }
                        }
                        storage.write(batch, SyncPolicy::Never).map(|_| ())
                    }
                    Op::Snapshot => {
                        snapshots.push(storage.snapshot());
                        Ok(())
                    }
                    Op::Release(index) => {
                        if !snapshots.is_empty() {
                            snapshots.remove(index % snapshots.len());
                        }
                        Ok(())
                    }
                    Op::Flush => storage.flush(),
                    Op::Compact(start, end) => storage.compact_range(KeyRange::new(
                        Bound::Included(&[*start][..]),
                        Bound::Excluded(&[*end][..]),
                    )),
                };
                result.map_err(|err| format!("operation {n}, {op:?}: {err}"))?;
                check_invariants(&vfs, &storage, &snapshots)
                    .map_err(|err| format!("after operation {n}, {op:?}: {err}"))?;
            }
            // Once no snapshot pins an old version, the next flush deletes
            // every file that compactions replaced.
            snapshots.clear();
            storage.flush().map_err(|err| err.to_string())?;
            let listed: BTreeSet<u64> = storage
                .tree()
                .versions()
                .current()
                .all_files()
                .map(|(_, file)| file.number)
                .collect();
            let on_disk = files_on_disk(&vfs);
            if listed != on_disk {
                return Err(format!(
                    "the version lists files {listed:?}, the directory holds {on_disk:?}"
                ));
            }
            let (_, obsolete) = storage.tree().compaction_state();
            if !obsolete.is_empty() {
                return Err(format!("files {obsolete:?} still wait to be deleted"));
            }
            storage.close().map_err(|err| err.to_string())
        },
    );
}

fn put(key: &[u8]) -> WriteBatch {
    let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    batch.put(key, &[1; 64]).unwrap();
    batch
}

#[test]
fn background_threads_compact_level_zero_below_the_trigger() {
    let vfs = Arc::new(MemVfs::new());
    let options = StorageOptions {
        l0_compaction_trigger: NonZeroUsize::new(2).unwrap(),
        compaction_threads: NonZeroUsize::new(2).unwrap(),
        ..StorageOptions::default()
    };
    let storage = Storage::open(vfs.clone(), dir(), options).unwrap();
    let mut keys = BTreeMap::new();
    for n in 0_u32..12 {
        let key = format!("key{:02}", n % 5);
        storage
            .write(put(key.as_bytes()), SyncPolicy::Never)
            .unwrap();
        keys.insert(key, ());
        storage.flush().unwrap();
    }
    // The compaction threads run after the flushes return.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let versions = storage.tree().versions();
        let level_zero = versions.current().files(Level::ZERO).len();
        if level_zero < 2 {
            assert!(!versions.current().files(level(1)).is_empty());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "level 0 still holds {level_zero} files"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let at = storage.snapshot();
    for key in keys.keys() {
        assert_eq!(storage.get(key.as_bytes(), &at).unwrap(), Some(vec![1; 64]));
    }
    storage.close().unwrap();
}
