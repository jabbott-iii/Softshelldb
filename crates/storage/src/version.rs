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

//! Versions: which SST files are live, at which level, and the counters
//! that go with them.
//!
//! A [`Version`] is the set of live SST files at each of the seven
//! levels. It never changes once made: applying a [`VersionEdit`] makes a
//! new one, shared through an `Arc`, so a reader can keep the version it
//! started with while a flush installs the next. A [`VersionSet`] holds the
//! current version and the counters the manifest records: the oldest WAL
//! segment still needed, the next file number, and the last sequence
//! number in any SST.
//!
//! [`VersionSet::apply`] checks each edit before it changes anything,
//! because the manifest it comes from is read from disk: a file added
//! twice, a file deleted that isn't there, an SST holding sequence numbers
//! past the last one recorded, or files that overlap within a level past
//! level 0 is a [`ManifestError`], never a silent change.

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

use std::fmt;
use std::sync::Arc;

use crate::key::{InternalKey, Sequence};
use crate::manifest::{ManifestError, VersionEdit};
use crate::sst::TableInfo;

/// The number of levels: 0, which holds flushed memtables, through 6.
pub const LEVELS: usize = 7;

/// A level of the tree: 0 through 6.
///
/// Level 0 holds flushed memtables, whose key ranges may overlap. Each
/// deeper level holds files whose key ranges don't (ADR-0007, an LSM tree
/// with leveled compaction).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Level(u8);

impl Level {
    /// Level 0, where flushes write.
    pub const ZERO: Self = Self(0);

    /// Level 6, the deepest.
    pub const MAX: Self = Self(6);

    /// Level `level`, or `None` past 6.
    #[must_use]
    pub const fn new(level: u8) -> Option<Self> {
        if level <= Self::MAX.0 {
            Some(Self(level))
        } else {
            None
        }
    }

    /// The level's number.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }

    /// The level's index in a [`Version`]'s levels.
    const fn index(self) -> usize {
        self.0 as usize
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "level {}", self.0)
    }
}

/// What the manifest records about one live SST file.
///
/// Its `Debug` shows the keys' lengths and sequence numbers, never their
/// bytes, so it is safe to log.
#[derive(Clone, PartialEq, Eq)]
pub struct FileMeta {
    /// The file's number: it is `NNNNNN.sst` in the database directory.
    pub number: u64,
    /// The file's size, in bytes.
    pub size: u64,
    /// The smallest internal key in the file.
    pub smallest: InternalKey,
    /// The largest internal key in the file.
    pub largest: InternalKey,
    /// The smallest sequence number of any version in the file.
    pub smallest_sequence: Sequence,
    /// The largest sequence number of any version in the file.
    pub largest_sequence: Sequence,
}

impl FileMeta {
    /// What a version edit records about the SST file `number`, which
    /// [`TableWriter::finish`](crate::sst::TableWriter::finish) described
    /// as `info`.
    #[must_use]
    pub fn from_table(number: u64, info: &TableInfo) -> Self {
        let properties = &info.properties;
        Self {
            number,
            size: info.file_bytes,
            smallest: properties.smallest.clone(),
            largest: properties.largest.clone(),
            smallest_sequence: properties.smallest_sequence,
            largest_sequence: properties.largest_sequence,
        }
    }
}

impl fmt::Debug for FileMeta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileMeta")
            .field("number", &self.number)
            .field("size", &self.size)
            .field("smallest_bytes", &self.smallest.as_bytes().len())
            .field("largest_bytes", &self.largest.as_bytes().len())
            .field("smallest_sequence", &self.smallest_sequence)
            .field("largest_sequence", &self.largest_sequence)
            .finish()
    }
}

/// The live SST files at each level. It never changes once made.
///
/// Level 0 lists its files oldest first, in the order flushes added them,
/// which is the order of their numbers. Each deeper level lists its files
/// by key range, and no two of them hold the same user key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Version {
    levels: [Vec<Arc<FileMeta>>; LEVELS],
}

impl Version {
    /// The files of `level`, in the order the type's docs give.
    #[must_use]
    pub fn files(&self, level: Level) -> &[Arc<FileMeta>] {
        self.levels.get(level.index()).map_or(&[], Vec::as_slice)
    }

    /// Every live file, with its level: level 0 first.
    pub fn all_files(&self) -> impl Iterator<Item = (Level, &Arc<FileMeta>)> {
        (0..=Level::MAX.0).flat_map(move |n| {
            let level = Level(n);
            self.files(level).iter().map(move |file| (level, file))
        })
    }

    /// A version with `levels` as they are, which may break the level
    /// invariants that [`VersionSet::apply`] keeps, for tests of the checks
    /// that find such a version.
    #[cfg(test)]
    pub(crate) const fn from_levels(levels: [Vec<Arc<FileMeta>>; LEVELS]) -> Self {
        Self { levels }
    }

    /// The number of live files at every level together.
    #[must_use]
    pub fn file_count(&self) -> usize {
        self.levels.iter().map(Vec::len).sum()
    }

    /// The level of live file `number`, if it is live.
    #[must_use]
    pub fn level_of(&self, number: u64) -> Option<Level> {
        self.all_files()
            .find(|(_, file)| file.number == number)
            .map(|(level, _)| level)
    }
}

/// The current [`Version`] and the counters the manifest records with it.
///
/// [`apply`](Self::apply) installs an edit, checking it first.
/// [`snapshot_edits`](crate::manifest::snapshot_edits) describes the whole
/// state as edits, which start a new manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionSet {
    current: Arc<Version>,
    log_number: u64,
    next_file_number: u64,
    last_sequence: Sequence,
}

impl VersionSet {
    /// An empty version set: no files, `log_number` 0, `last_sequence` 0,
    /// and `next_file_number` 1. A new database starts from it, so its
    /// first file is number 1.
    #[must_use]
    pub fn new() -> Self {
        Self {
            current: Arc::default(),
            log_number: 0,
            next_file_number: 1,
            last_sequence: Sequence::ZERO,
        }
    }

    /// The current version.
    #[must_use]
    pub fn current(&self) -> &Arc<Version> {
        &self.current
    }

    /// WAL segments numbered below this hold only commits that are in SST
    /// files, so they are no longer needed.
    #[must_use]
    pub const fn log_number(&self) -> u64 {
        self.log_number
    }

    /// The next number for a new file: an SST file, a WAL segment, or a
    /// manifest.
    #[must_use]
    pub const fn next_file_number(&self) -> u64 {
        self.next_file_number
    }

    /// The highest sequence number in any SST file.
    #[must_use]
    pub const fn last_sequence(&self) -> Sequence {
        self.last_sequence
    }

    /// Takes the next file number, and moves the counter past it. The
    /// counter stops at `u64::MAX`, so after 2^64 − 1 files the same number
    /// comes back, and creating a file under it fails because the file
    /// exists; no file is ever overwritten.
    pub const fn take_file_number(&mut self) -> u64 {
        let number = self.next_file_number;
        self.next_file_number = number.saturating_add(1);
        number
    }

    /// Moves the next file number past `number`, if it isn't already, so
    /// no new file takes the number of one found on disk.
    pub fn mark_file_number_used(&mut self, number: u64) {
        self.next_file_number = self.next_file_number.max(number.saturating_add(1));
    }

    /// Moves the last sequence number up to `sequence`, if it is higher.
    pub fn raise_last_sequence(&mut self, sequence: Sequence) {
        self.last_sequence = self.last_sequence.max(sequence);
    }

    /// Applies `edit`: its deletes, then its adds, then its counters, after
    /// checking it, so a rejected edit changes nothing.
    ///
    /// The edit's `formats`, if any, are checked by the manifest reader,
    /// not here.
    ///
    /// # Errors
    ///
    /// - [`ManifestError::NoSuchFile`] when a deleted file isn't live at
    ///   the level the edit gives.
    /// - [`ManifestError::DuplicateFile`] when an added file's number is
    ///   live at any level after the deletes.
    /// - [`ManifestError::SequencePastLast`] when an added file holds a
    ///   sequence number past the last sequence number the edit leaves.
    /// - [`ManifestError::Overlap`] when an added file shares a user key
    ///   with another file of its level, past level 0.
    pub fn apply(&mut self, edit: &VersionEdit) -> Result<(), ManifestError> {
        let mut levels = self.current.levels.clone();
        for (level, number) in edit.deleted_files() {
            let files = levels
                .get_mut(level.index())
                .ok_or(ManifestError::NoSuchFile { level, number })?;
            let at = files
                .iter()
                .position(|file| file.number == number)
                .ok_or(ManifestError::NoSuchFile { level, number })?;
            files.remove(at);
        }
        let last_sequence = edit
            .last_sequence()
            .unwrap_or(self.last_sequence)
            .max(self.last_sequence);
        for (level, file) in edit.added_files() {
            if levels
                .iter()
                .flatten()
                .any(|live| live.number == file.number)
            {
                return Err(ManifestError::DuplicateFile {
                    level,
                    number: file.number,
                });
            }
            if file.largest_sequence > last_sequence {
                return Err(ManifestError::SequencePastLast {
                    number: file.number,
                    largest: file.largest_sequence,
                    last: last_sequence,
                });
            }
            let files = levels
                .get_mut(level.index())
                .ok_or(ManifestError::NoSuchFile {
                    level,
                    number: file.number,
                })?;
            files.push(Arc::new(file.clone()));
        }
        for (index, files) in levels.iter_mut().enumerate() {
            if index == 0 {
                files.sort_by_key(|file| file.number);
            } else {
                files.sort_by(|a, b| a.smallest.cmp(&b.smallest));
                check_no_overlap(index, files)?;
            }
        }
        self.current = Arc::new(Version { levels });
        if let Some(log_number) = edit.log_number() {
            self.log_number = self.log_number.max(log_number);
        }
        if let Some(next) = edit.next_file_number() {
            self.next_file_number = self.next_file_number.max(next);
        }
        self.last_sequence = last_sequence;
        Ok(())
    }
}

impl Default for VersionSet {
    fn default() -> Self {
        Self::new()
    }
}

/// Checks that no two of `files`, sorted by smallest key, at level
/// `index`, share a user key.
fn check_no_overlap(index: usize, files: &[Arc<FileMeta>]) -> Result<(), ManifestError> {
    for pair in files.windows(2) {
        if let [before, after] = pair
            && before.largest.user_key() >= after.smallest.user_key()
        {
            // `index` is a level's index, below `LEVELS`.
            let level = u8::try_from(index)
                .ok()
                .and_then(Level::new)
                .unwrap_or(Level::MAX);
            return Err(ManifestError::Overlap {
                level,
                number: after.number,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::ValueKind;

    fn seq(n: u64) -> Sequence {
        Sequence::new(n).unwrap()
    }

    fn file(number: u64, keys: (&str, &str), sequences: (u64, u64)) -> FileMeta {
        FileMeta {
            number,
            size: number.saturating_add(100),
            smallest: InternalKey::new(keys.0.as_bytes(), seq(sequences.1), ValueKind::Put),
            largest: InternalKey::new(keys.1.as_bytes(), seq(sequences.0), ValueKind::Put),
            smallest_sequence: seq(sequences.0),
            largest_sequence: seq(sequences.1),
        }
    }

    fn level(n: u8) -> Level {
        Level::new(n).unwrap()
    }

    fn numbers(version: &Version, at: Level) -> Vec<u64> {
        version.files(at).iter().map(|file| file.number).collect()
    }

    #[test]
    fn levels_run_from_zero_to_six() {
        assert_eq!(Level::new(0), Some(Level::ZERO));
        assert_eq!(Level::new(6), Some(Level::MAX));
        assert_eq!(Level::new(7), None);
        assert_eq!(Level::new(u8::MAX), None);
        assert_eq!(level(3).get(), 3);
        assert_eq!(level(3).to_string(), "level 3");
    }

    #[test]
    fn an_edit_adds_and_deletes_files_and_raises_the_counters() {
        let mut set = VersionSet::new();
        let mut edit = VersionEdit::new();
        edit.set_log_number(4);
        edit.set_next_file_number(9);
        edit.set_last_sequence(seq(30));
        edit.add_file(Level::ZERO, file(7, ("a", "m"), (11, 20)));
        edit.add_file(Level::ZERO, file(5, ("c", "z"), (1, 10)));
        edit.add_file(level(1), file(8, ("n", "p"), (21, 30)));
        edit.add_file(level(1), file(6, ("a", "b"), (21, 30)));
        set.apply(&edit).unwrap();
        let version = set.current();
        assert_eq!(numbers(version, Level::ZERO), [5, 7]);
        assert_eq!(numbers(version, level(1)), [6, 8]);
        assert_eq!(version.file_count(), 4);
        assert_eq!(version.level_of(8), Some(level(1)));
        assert_eq!(version.level_of(9), None);
        assert_eq!(
            (
                set.log_number(),
                set.next_file_number(),
                set.last_sequence()
            ),
            (4, 9, seq(30))
        );

        // A trivial move: delete from level 1, add the same file at level 2.
        let mut edit = VersionEdit::new();
        edit.delete_file(level(1), 6);
        edit.delete_file(Level::ZERO, 5);
        edit.add_file(level(2), file(6, ("a", "b"), (21, 30)));
        set.apply(&edit).unwrap();
        let version = set.current();
        assert_eq!(numbers(version, Level::ZERO), [7]);
        assert_eq!(numbers(version, level(1)), [8]);
        assert_eq!(numbers(version, level(2)), [6]);
        let order: Vec<_> = version
            .all_files()
            .map(|(at, file)| (at.get(), file.number))
            .collect();
        assert_eq!(order, [(0, 7), (1, 8), (2, 6)]);
        // Counters the edit leaves out keep their values.
        assert_eq!(
            (
                set.log_number(),
                set.next_file_number(),
                set.last_sequence()
            ),
            (4, 9, seq(30))
        );
    }

    #[test]
    fn counters_never_move_back() {
        let mut set = VersionSet::new();
        let mut edit = VersionEdit::new();
        edit.set_log_number(10);
        edit.set_next_file_number(20);
        edit.set_last_sequence(seq(30));
        set.apply(&edit).unwrap();
        let mut back = VersionEdit::new();
        back.set_log_number(1);
        back.set_next_file_number(2);
        back.set_last_sequence(seq(3));
        set.apply(&back).unwrap();
        assert_eq!(
            (
                set.log_number(),
                set.next_file_number(),
                set.last_sequence()
            ),
            (10, 20, seq(30))
        );
    }

    #[test]
    fn a_rejected_edit_changes_nothing() {
        let mut set = VersionSet::new();
        let mut edit = VersionEdit::new();
        edit.set_last_sequence(seq(10));
        edit.add_file(Level::ZERO, file(3, ("a", "b"), (1, 10)));
        set.apply(&edit).unwrap();
        let before = set.clone();

        let mut missing = VersionEdit::new();
        missing.set_log_number(99);
        missing.delete_file(level(1), 3);
        assert_eq!(
            set.apply(&missing),
            Err(ManifestError::NoSuchFile {
                level: level(1),
                number: 3
            })
        );
        let mut twice = VersionEdit::new();
        twice.add_file(level(4), file(3, ("x", "y"), (1, 2)));
        assert_eq!(
            set.apply(&twice),
            Err(ManifestError::DuplicateFile {
                level: level(4),
                number: 3
            })
        );
        let mut past = VersionEdit::new();
        past.set_last_sequence(seq(11));
        past.add_file(Level::ZERO, file(4, ("a", "b"), (5, 12)));
        assert_eq!(
            set.apply(&past),
            Err(ManifestError::SequencePastLast {
                number: 4,
                largest: seq(12),
                last: seq(11)
            })
        );
        assert_eq!(set, before);
    }

    #[test]
    fn files_past_level_zero_must_not_share_a_user_key() {
        let mut set = VersionSet::new();
        let mut edit = VersionEdit::new();
        edit.set_last_sequence(seq(10));
        edit.add_file(level(3), file(1, ("a", "f"), (1, 2)));
        edit.add_file(level(3), file(2, ("g", "k"), (1, 2)));
        // Level 0 may overlap.
        edit.add_file(Level::ZERO, file(3, ("a", "z"), (3, 4)));
        edit.add_file(Level::ZERO, file(4, ("b", "c"), (5, 6)));
        set.apply(&edit).unwrap();
        let before = set.clone();
        for (number, keys) in [
            (5, ("f", "f")),
            (6, ("k", "m")),
            (7, ("0", "a")),
            (8, ("b", "c")),
        ] {
            let mut overlapping = VersionEdit::new();
            overlapping.add_file(level(3), file(number, keys, (1, 2)));
            let err = set.apply(&overlapping).unwrap_err();
            assert!(
                matches!(err, ManifestError::Overlap { level: at, .. } if at == level(3)),
                "{keys:?}: {err:?}"
            );
            assert_eq!(set, before);
        }
        let mut beside = VersionEdit::new();
        beside.add_file(level(3), file(9, ("l", "m"), (1, 2)));
        set.apply(&beside).unwrap();
        assert_eq!(numbers(set.current(), level(3)), [1, 2, 9]);
    }

    #[test]
    fn a_new_version_set_is_empty_and_numbers_files_from_one() {
        let set = VersionSet::new();
        assert_eq!(set, VersionSet::default());
        assert_eq!(set.current().file_count(), 0);
        assert_eq!(
            (
                set.log_number(),
                set.next_file_number(),
                set.last_sequence()
            ),
            (0, 1, Sequence::ZERO)
        );
    }

    #[test]
    fn file_numbers_are_taken_in_order_and_never_reused() {
        let mut set = VersionSet::new();
        assert_eq!(set.take_file_number(), 1);
        assert_eq!(set.take_file_number(), 2);
        set.mark_file_number_used(7);
        assert_eq!(set.take_file_number(), 8);
        set.mark_file_number_used(3);
        assert_eq!(set.take_file_number(), 9);
        set.mark_file_number_used(u64::MAX);
        assert_eq!(set.take_file_number(), u64::MAX);
        assert_eq!(set.take_file_number(), u64::MAX);
        set.raise_last_sequence(seq(5));
        set.raise_last_sequence(seq(2));
        assert_eq!(set.last_sequence(), seq(5));
    }

    #[test]
    fn file_meta_debug_hides_the_keys() {
        let meta = file(3, ("secret", "secrets"), (1, 2));
        let shown = format!("{meta:?}");
        assert!(!shown.contains("secret"), "{shown}");
        assert_eq!(
            shown,
            "FileMeta { number: 3, size: 103, smallest_bytes: 14, largest_bytes: 15, smallest_sequence: Sequence(1), largest_sequence: Sequence(2) }"
        );
    }
}
