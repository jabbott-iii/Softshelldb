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

//! Leveled compaction: which files to merge next, which versions a merge
//! may drop, and how it splits what it keeps into new files.
//!
//! Level 0 holds flushed memtables, whose key ranges may overlap. Each
//! deeper level holds files whose key ranges don't, and may hold 10 times
//! the bytes of the level above it, from `l1_target_bytes` at level 1
//! (ADR-0007, an LSM tree with leveled compaction). Each level has a score:
//! level 0 its file count over `l0_compaction_trigger`, and levels 1–5
//! their bytes over their targets. A level whose score reaches 1 is merged
//! into the level below, the highest score first. Level 6 has no level
//! below, so no score merges it.
//!
//! A level-0 compaction takes the oldest level-0 file, every level-0 file
//! that overlaps the key range taken so far, until none is left, and the
//! level-1 files that overlap that range. A deeper compaction takes the
//! level's next file after its round-robin cursor, and the files of the
//! level below that overlap it. So no file left at either level overlaps
//! what the compaction writes. Two compactions never share a file.
//! [`Storage::compact_range`](crate::db::Storage::compact_range) merges
//! every level above the deepest it reaches the same way, then rewrites
//! that level's files one at a time, so a file at level 6 loses what no
//! reader needs too.
//!
//! A merge reads its inputs in internal-key order and drops a version that
//! no reader can see any longer: one with a newer version of its key that
//! every live snapshot sees, a tombstone that hides nothing older, or one
//! under a compaction filter's prefix that every live snapshot is past.
//! It writes what it keeps to new files of the level below, or of the same
//! level for a rewrite, starting a new file once one reaches
//! `target_file_bytes`, but only between two user keys, so one key's
//! versions never span two files of a level.
//!
//! [`BackgroundMode`] says where this runs. The crate-private `tree` module
//! reserves files and installs results, and `commit` runs the threads.

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

#[cfg(test)]
mod tests;

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::fmt;
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::Arc;

use crate::db::StorageOptions;
use crate::error::StorageError;
use crate::iter::{KeyRange, Tables};
use crate::key::{InternalKey, Sequence, ValueKind};
use crate::sst::{TableEntry, TableIter, TableOptions, TableWriter};
use crate::version::{FileMeta, LEVELS, Level, Version};

/// How much more each level below level 1 may hold than the level above.
pub const LEVEL_MULTIPLIER: u64 = 10;

/// Where flushes and compactions run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BackgroundMode {
    /// On threads of their own: one flush thread, `softshell-flush`, and
    /// `compaction_threads` compaction threads, `softshell-compact-<n>`.
    Threads,
    /// On the caller's thread: right after each commit that
    /// [`Storage::append`](crate::db::Storage::append) makes, and in
    /// [`Storage::flush`](crate::db::Storage::flush). No background thread
    /// runs, so the same calls make the same file operations in the same
    /// order every time, which suits tests that count them and embedders
    /// with one thread.
    Inline,
}

/// The sizes that decide when to compact and how large a new file grows,
/// from [`StorageOptions`](crate::db::StorageOptions).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Settings {
    /// A compaction starts a new file once the one it writes holds this
    /// many bytes of finished data blocks.
    pub(crate) target_file_bytes: u64,
    /// The bytes level 1 may hold before it is compacted.
    pub(crate) l1_target_bytes: NonZeroU64,
    /// The level-0 file count at which level 0 is compacted.
    pub(crate) l0_compaction_trigger: NonZeroUsize,
}

impl Settings {
    /// The settings `options` give.
    pub(crate) const fn from_options(options: &StorageOptions) -> Self {
        Self {
            target_file_bytes: options.target_file_bytes,
            l1_target_bytes: options.l1_target_bytes,
            l0_compaction_trigger: options.l0_compaction_trigger,
        }
    }

    /// The bytes `level` may hold before it is compacted:
    /// `l1_target_bytes` at level 1, and [`LEVEL_MULTIPLIER`] times more at
    /// each level below, up to `u64::MAX`.
    fn target(&self, level: Level) -> u64 {
        let mut target = self.l1_target_bytes.get();
        for _ in 1..level.get() {
            target = target.saturating_mul(LEVEL_MULTIPLIER);
        }
        target
    }
}

/// The level below `level`, where its compactions write, or `None` for
/// level 6.
pub(crate) fn below(level: Level) -> Option<Level> {
    level.get().checked_add(1).and_then(Level::new)
}

/// A compaction filter: every version of a key under `prefix` older than
/// `dropped_at` is dead to readers at `dropped_at` or later.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Filter {
    pub(crate) prefix: Vec<u8>,
    pub(crate) dropped_at: Sequence,
}

impl fmt::Debug for Filter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Filter")
            .field("prefix_bytes", &self.prefix.len())
            .field("dropped_at", &self.dropped_at)
            .finish()
    }
}

/// What readers may still see, as a compaction found it when it started:
/// the sequence numbers of the live snapshots, the visible sequence
/// number, and the compaction filters.
///
/// A snapshot taken later reads at the visible sequence number or past it,
/// because that number only grows. So the views here, with the visible
/// number standing for every later snapshot, are all a version must serve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Horizon {
    /// The visible sequence number when the compaction started.
    floor: Sequence,
    /// The live snapshots' sequence numbers and `floor`, sorted, each once.
    views: Vec<Sequence>,
    filters: Vec<Filter>,
}

impl Horizon {
    pub(crate) fn new(
        floor: Sequence,
        snapshots: impl IntoIterator<Item = Sequence>,
        filters: Vec<Filter>,
    ) -> Self {
        let views: BTreeSet<Sequence> = snapshots.into_iter().chain([floor]).collect();
        Self {
            floor,
            views: views.into_iter().collect(),
            filters,
        }
    }

    /// The oldest view: the smallest sequence number any reader reads at.
    fn oldest(&self) -> Sequence {
        self.views.first().copied().unwrap_or(self.floor)
    }

    /// The stripe of a version at `sequence`: the index of the oldest view
    /// that sees it. Two versions of a key in one stripe are seen by the
    /// same views, so only the newer one matters. A version past the floor
    /// is in no stripe, because a later snapshot may read at any number
    /// from the floor up, and so between any two such versions.
    fn stripe(&self, sequence: Sequence) -> Option<usize> {
        (sequence <= self.floor).then(|| self.views.partition_point(|&view| view < sequence))
    }

    /// The filter that makes a version of `user_key` at `sequence` dead:
    /// the key is under its prefix, the version is older than its drop, and
    /// every view is at or past the drop.
    fn filtered(&self, user_key: &[u8], sequence: Sequence) -> bool {
        let oldest = self.oldest();
        self.filters.iter().any(|filter| {
            user_key.starts_with(&filter.prefix)
                && sequence < filter.dropped_at
                && oldest >= filter.dropped_at
        })
    }

    /// Whether every version in `file` is dead under some filter, so the
    /// file can be deleted without being read: both of its end keys, and so
    /// every key between them, are under the filter's prefix.
    fn removable(&self, file: &FileMeta) -> bool {
        let oldest = self.oldest();
        self.filters.iter().any(|filter| {
            file.smallest.user_key().starts_with(&filter.prefix)
                && file.largest.user_key().starts_with(&filter.prefix)
                && file.largest_sequence < filter.dropped_at
                && oldest >= filter.dropped_at
        })
    }
}

/// What one compaction does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Work {
    /// Merges `inputs`, files of `level`, with `next`, the files of the
    /// level below that overlap them, into new files of the level below.
    Merge {
        level: Level,
        inputs: Vec<Arc<FileMeta>>,
        next: Vec<Arc<FileMeta>>,
    },
    /// Rewrites `file` into new files of its own `level`, dropping what
    /// no reader needs. Only [`pick_rewrite`] makes one, for the deepest
    /// level that `compact_range` reaches. The new files hold only keys of
    /// `file`'s range, so they overlap nothing else of the level.
    Rewrite { level: Level, file: Arc<FileMeta> },
    /// Deletes files whose every version a compaction filter made dead,
    /// without reading them.
    Remove(Vec<(Level, Arc<FileMeta>)>),
}

impl Work {
    /// Every file the compaction reads or deletes, with its level.
    pub(crate) fn files(&self) -> Vec<(Level, &Arc<FileMeta>)> {
        match self {
            Self::Merge {
                level,
                inputs,
                next,
            } => {
                let inputs = inputs.iter().map(|file| (*level, file));
                let next = below(*level)
                    .map(|below| next.iter().map(move |file| (below, file)))
                    .into_iter()
                    .flatten();
                inputs.chain(next).collect()
            }
            Self::Rewrite { level, file } => vec![(*level, file)],
            Self::Remove(files) => files.iter().map(|(level, file)| (*level, file)).collect(),
        }
    }

    /// The level the compaction writes its new files to, or `None` when
    /// it writes none.
    pub(crate) fn output(&self) -> Option<Level> {
        match self {
            Self::Merge { level, .. } => below(*level),
            Self::Rewrite { level, .. } => Some(*level),
            Self::Remove(_) => None,
        }
    }
}

/// Whether `file` holds a user key from `low` to `high`, both included.
fn overlaps(file: &FileMeta, low: &[u8], high: &[u8]) -> bool {
    file.smallest.user_key() <= high && low <= file.largest.user_key()
}

/// Whether any of `files` is being compacted.
fn any_busy(files: &[Arc<FileMeta>], busy: &BTreeSet<u64>) -> bool {
    files.iter().any(|file| busy.contains(&file.number))
}

/// A level's score as a fraction: `have` over `target`.
#[derive(Clone, Copy, Debug)]
struct Score {
    level: Level,
    have: u64,
    target: u64,
}

impl Score {
    /// Whether the level should be compacted: its score reaches 1.
    const fn due(self) -> bool {
        self.have >= self.target
    }

    /// Orders scores from the highest down, and a tie by level, from the
    /// top down.
    fn order(a: &Self, b: &Self) -> Ordering {
        let left = u128::from(a.have).saturating_mul(u128::from(b.target));
        let right = u128::from(b.have).saturating_mul(u128::from(a.target));
        right.cmp(&left).then(a.level.cmp(&b.level))
    }
}

/// The scores of levels 0–5 that are due, highest first.
fn due_levels(version: &Version, settings: &Settings) -> Vec<Score> {
    let level_zero = Score {
        level: Level::ZERO,
        have: u64::try_from(version.files(Level::ZERO).len()).unwrap_or(u64::MAX),
        target: u64::try_from(settings.l0_compaction_trigger.get()).unwrap_or(u64::MAX),
    };
    let deeper = (1..Level::MAX.get())
        .filter_map(Level::new)
        .map(|level| Score {
            level,
            have: version
                .files(level)
                .iter()
                .fold(0_u64, |sum, file| sum.saturating_add(file.size)),
            target: settings.target(level),
        });
    let mut due: Vec<Score> = std::iter::once(level_zero)
        .chain(deeper)
        .filter(|score| score.due())
        .collect();
    due.sort_by(Score::order);
    due
}

/// The next compaction in `version`, if any is due, that shares no file
/// with `busy`, the files other compactions hold. Files that a filter made
/// dead come first, then the level with the highest score. `cursors` holds
/// each level's round-robin cursor, which this moves past the file it
/// picks.
pub(crate) fn choose(
    version: &Version,
    busy: &BTreeSet<u64>,
    cursors: &mut [Option<Vec<u8>>; LEVELS],
    settings: &Settings,
    horizon: &Horizon,
) -> Option<Work> {
    let removable: Vec<(Level, Arc<FileMeta>)> = version
        .all_files()
        .filter(|(_, file)| !busy.contains(&file.number) && horizon.removable(file))
        .map(|(level, file)| (level, Arc::clone(file)))
        .collect();
    if !removable.is_empty() {
        return Some(Work::Remove(removable));
    }
    due_levels(version, settings)
        .into_iter()
        .find_map(|score| match score.level {
            Level::ZERO => pick_level_zero(version, busy),
            level => pick_deeper(version, busy, level, cursors),
        })
}

/// A level-0 compaction: the oldest level-0 file and every level-0 file
/// that overlaps the range taken so far, then the overlapping level-1
/// files. `None` when any level-0 file is busy, so only one level-0
/// compaction runs at a time, or any of those level-1 files is.
fn pick_level_zero(version: &Version, busy: &BTreeSet<u64>) -> Option<Work> {
    let files = version.files(Level::ZERO);
    if any_busy(files, busy) {
        return None;
    }
    let oldest = files.first()?;
    merge_level_zero(
        version,
        busy,
        oldest.smallest.user_key(),
        oldest.largest.user_key(),
    )
}

/// The level-0 files that overlap `low` to `high`, grown until no other
/// level-0 file overlaps the range they cover, with the level-1 files that
/// overlap that range. No file left at either level overlaps what the
/// merge writes, so a read that finds a key in a level-0 file left behind
/// finds a newer version than the merge holds.
fn merge_level_zero<'a>(
    version: &'a Version,
    busy: &BTreeSet<u64>,
    mut low: &'a [u8],
    mut high: &'a [u8],
) -> Option<Work> {
    let files = version.files(Level::ZERO);
    let mut taken = vec![false; files.len()];
    loop {
        let mut grew = false;
        for (file, taken) in files.iter().zip(taken.iter_mut()) {
            if !*taken && overlaps(file, low, high) {
                *taken = true;
                grew = true;
                low = low.min(file.smallest.user_key());
                high = high.max(file.largest.user_key());
            }
        }
        if !grew {
            break;
        }
    }
    let inputs: Vec<Arc<FileMeta>> = files
        .iter()
        .zip(&taken)
        .filter(|(_, taken)| **taken)
        .map(|(file, _)| Arc::clone(file))
        .collect();
    let level_one = Level::new(1)?;
    let next = overlapping(version.files(level_one), low, high);
    if inputs.is_empty() || any_busy(&inputs, busy) || any_busy(&next, busy) {
        return None;
    }
    Some(Work::Merge {
        level: Level::ZERO,
        inputs,
        next,
    })
}

/// The files of a level past 0, sorted by key, that overlap `low` to
/// `high`.
fn overlapping(files: &[Arc<FileMeta>], low: &[u8], high: &[u8]) -> Vec<Arc<FileMeta>> {
    files
        .iter()
        .filter(|file| overlaps(file, low, high))
        .cloned()
        .collect()
}

/// A compaction of one file of `level`, 1–5: the first file after the
/// level's cursor, going round, that isn't busy and whose overlapping files
/// in the level below aren't either. Moves the cursor to that file's last
/// key.
fn pick_deeper(
    version: &Version,
    busy: &BTreeSet<u64>,
    level: Level,
    cursors: &mut [Option<Vec<u8>>; LEVELS],
) -> Option<Work> {
    let below = below(level)?;
    let files = version.files(level);
    let cursor = cursors.get_mut(usize::from(level.get()))?;
    let start = cursor.as_deref().map_or(0, |cursor| {
        files.partition_point(|file| file.smallest.user_key() <= cursor)
    });
    let (before, after) = files.split_at(start.min(files.len()));
    for file in after.iter().chain(before) {
        if busy.contains(&file.number) {
            continue;
        }
        let next = overlapping(
            version.files(below),
            file.smallest.user_key(),
            file.largest.user_key(),
        );
        if any_busy(&next, busy) {
            continue;
        }
        *cursor = Some(file.largest.user_key().to_vec());
        return Some(Work::Merge {
            level,
            inputs: vec![Arc::clone(file)],
            next,
        });
    }
    None
}

/// What [`pick_range`] found.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RangePick {
    /// No file of the level overlaps the range.
    Nothing,
    /// A file the compaction needs is busy; try again once a compaction
    /// ends.
    Busy,
    Work(Work),
}

/// A compaction of every file of `level`, 0–5, that overlaps `range`, into
/// the level below, as [`Storage::compact_range`](crate::db::Storage::compact_range)
/// makes. At level 0 it also takes every level-0 file that overlaps the
/// range those cover, as an automatic level-0 compaction does.
pub(crate) fn pick_range(
    version: &Version,
    busy: &BTreeSet<u64>,
    level: Level,
    range: &KeyRange,
) -> RangePick {
    let Some(below) = below(level) else {
        return RangePick::Nothing;
    };
    let wanted = overlapping_range(version.files(level), range);
    let (Some(first), Some(last)) = (wanted.first(), wanted.last()) else {
        return RangePick::Nothing;
    };
    let work = if level == Level::ZERO {
        let low = wanted
            .iter()
            .map(|file| file.smallest.user_key())
            .min()
            .unwrap_or_else(|| first.smallest.user_key());
        let high = wanted
            .iter()
            .map(|file| file.largest.user_key())
            .max()
            .unwrap_or_else(|| last.largest.user_key());
        if any_busy(version.files(Level::ZERO), busy) {
            return RangePick::Busy;
        }
        merge_level_zero(version, busy, low, high)
    } else {
        // The level's files are sorted and don't overlap, so those that
        // overlap the range are a run, and nothing else of the level lies
        // between the first and the last.
        let next = overlapping(
            version.files(below),
            first.smallest.user_key(),
            last.largest.user_key(),
        );
        (!any_busy(&wanted, busy) && !any_busy(&next, busy)).then(|| Work::Merge {
            level,
            inputs: wanted.clone(),
            next,
        })
    };
    work.map_or(RangePick::Busy, RangePick::Work)
}

/// A rewrite of the first file of `level` that overlaps `range` and isn't
/// in `skip`, as [`Storage::compact_range`](crate::db::Storage::compact_range)
/// makes for the deepest level it reaches, after it merged every level
/// above into it. `skip` holds the files that call wrote, which need no
/// rewrite. Only one file is taken, so the new files lie in its range,
/// whatever other compactions write to the level meanwhile.
pub(crate) fn pick_rewrite(
    version: &Version,
    busy: &BTreeSet<u64>,
    level: Level,
    range: &KeyRange,
    skip: &BTreeSet<u64>,
) -> RangePick {
    let mut waiting = false;
    for file in version.files(level) {
        if skip.contains(&file.number) || !range.overlaps(file) {
            continue;
        }
        if busy.contains(&file.number) {
            waiting = true;
            continue;
        }
        return RangePick::Work(Work::Rewrite {
            level,
            file: Arc::clone(file),
        });
    }
    if waiting {
        RangePick::Busy
    } else {
        RangePick::Nothing
    }
}

/// The files of `files` that may hold a key of `range`.
pub(crate) fn overlapping_range(files: &[Arc<FileMeta>], range: &KeyRange) -> Vec<Arc<FileMeta>> {
    files
        .iter()
        .filter(|file| range.overlaps(file))
        .cloned()
        .collect()
}

/// Decides, version by version in internal-key order, which versions a
/// merge keeps.
struct Retention<'a> {
    horizon: &'a Horizon,
    version: &'a Version,
    /// The level the merge writes: a level below it may hold older
    /// versions of a key.
    output: Level,
    /// The user key of the last version seen.
    key: Option<Vec<u8>>,
    /// The stripe of the last version seen.
    stripe: Option<usize>,
}

impl<'a> Retention<'a> {
    const fn new(horizon: &'a Horizon, version: &'a Version, output: Level) -> Self {
        Self {
            horizon,
            version,
            output,
            key: None,
            stripe: None,
        }
    }

    /// Whether to keep `key`, the next version in internal-key order, so a
    /// key's versions come newest first.
    ///
    /// It drops a version when a newer version of its key is in the same
    /// stripe, so every view that sees one sees the newer; when a filter
    /// made it dead; and when it is a tombstone that every view sees, so
    /// every older version of its key is in its stripe and dropped too,
    /// and no level below the output may hold the key.
    fn keep(&mut self, key: &InternalKey) -> bool {
        let user_key = key.user_key();
        let sequence = key.sequence();
        let stripe = self.horizon.stripe(sequence);
        let same_key = self.key.as_deref() == Some(user_key);
        let shadowed = same_key && stripe.is_some() && stripe == self.stripe;
        if !same_key {
            self.key = Some(user_key.to_vec());
        }
        self.stripe = stripe;
        if shadowed || self.horizon.filtered(user_key, sequence) {
            return false;
        }
        !(key.kind() == ValueKind::Delete
            && sequence <= self.horizon.oldest()
            && !self.deeper_may_hold(user_key))
    }

    /// Whether a file of a level below the output covers `user_key`.
    fn deeper_may_hold(&self, user_key: &[u8]) -> bool {
        let mut level = self.output;
        while let Some(deeper) = below(level) {
            let files = self.version.files(deeper);
            let at = files.partition_point(|file| file.largest.user_key() < user_key);
            if files
                .get(at)
                .is_some_and(|file| file.smallest.user_key() <= user_key)
            {
                return true;
            }
            level = deeper;
        }
        false
    }
}

/// Every version of the input files, merged in internal-key order.
struct Merged {
    heads: Vec<(TableIter, Option<TableEntry>)>,
}

impl Merged {
    fn open(tables: Tables<'_>, files: &[Arc<FileMeta>]) -> Result<Self, StorageError> {
        let mut heads = Vec::with_capacity(files.len());
        for file in files {
            let mut versions = tables.open(file)?.iter();
            let first = versions.next().transpose()?;
            heads.push((versions, first));
        }
        Ok(Self { heads })
    }

    /// The next version: the smallest internal key of any file's next.
    fn next(&mut self) -> Result<Option<TableEntry>, StorageError> {
        let mut first: Option<(usize, &InternalKey)> = None;
        for (index, (_, head)) in self.heads.iter().enumerate() {
            if let Some(entry) = head
                && first.is_none_or(|(_, smallest)| entry.key() < smallest)
            {
                first = Some((index, entry.key()));
            }
        }
        let first = first.map(|(index, _)| index);
        let Some((versions, head)) = first.and_then(|index| self.heads.get_mut(index)) else {
            return Ok(None);
        };
        let entry = head.take();
        *head = versions.next().transpose()?;
        Ok(entry)
    }
}

/// The new files of a merge, written one after another.
struct Outputs<'a, F> {
    tables: Tables<'a>,
    target_file_bytes: u64,
    number: F,
    /// The file being written, with its number.
    open: Option<(u64, TableWriter<'a>)>,
    /// The user key of the last version added.
    last: Option<Vec<u8>>,
    done: Vec<FileMeta>,
}

impl<'a, F: FnMut() -> Result<u64, StorageError>> Outputs<'a, F> {
    /// Adds `entry` to the file being written, or to a new one when it
    /// starts a new user key and the file has reached its target size.
    fn add(&mut self, entry: &TableEntry) -> Result<(), StorageError> {
        let new_key = self.last.as_deref() != Some(entry.user_key());
        if new_key
            && self
                .open
                .as_ref()
                .is_some_and(|(_, writer)| writer.written_bytes() >= self.target_file_bytes)
        {
            self.finish()?;
        }
        let (_, writer) = match &mut self.open {
            Some(open) => open,
            None => {
                let number = (self.number)()?;
                let writer = TableWriter::create(
                    self.tables.vfs,
                    self.tables.dir,
                    number,
                    TableOptions::default(),
                    self.tables.limits,
                )?;
                self.open.insert((number, writer))
            }
        };
        writer.add(entry.user_key(), entry.sequence(), entry.value())?;
        if new_key {
            self.last = Some(entry.user_key().to_vec());
        }
        Ok(())
    }

    /// Finishes the file being written, if any.
    fn finish(&mut self) -> Result<(), StorageError> {
        if let Some((number, writer)) = self.open.take() {
            let info = writer.finish()?;
            self.done.push(FileMeta::from_table(number, &info));
        }
        Ok(())
    }
}

/// Merges `files`, the files a [`Work`] reads, and writes the versions that
/// [`Retention`] keeps to new files of `output`, the level the work
/// writes, each numbered by `number`. It doesn't read a file that a filter
/// made wholly dead. `version` is the version the files were picked from,
/// which says what the levels below `output` may hold. Returns what a
/// version edit records about each new file, in key order: none when every
/// version was dropped.
///
/// # Errors
///
/// The errors of opening and reading the inputs, [`StorageError::Io`],
/// [`StorageError::Corruption`], and [`StorageError::Limit`]; and those of
/// writing the new files. A file left half written is in `tmp/`, and one
/// finished is in the database directory but in no version: the next open
/// deletes both.
pub(crate) fn merge(
    tables: Tables<'_>,
    output: Level,
    files: &[&Arc<FileMeta>],
    version: &Version,
    horizon: &Horizon,
    target_file_bytes: u64,
    number: impl FnMut() -> Result<u64, StorageError>,
) -> Result<Vec<FileMeta>, StorageError> {
    // A file whose every version a filter made dead is deleted with the
    // rest, unread.
    let files: Vec<Arc<FileMeta>> = files
        .iter()
        .filter(|file| !horizon.removable(file))
        .map(|file| Arc::clone(file))
        .collect();
    let mut merged = Merged::open(tables, &files)?;
    let mut retention = Retention::new(horizon, version, output);
    let mut outputs = Outputs {
        tables,
        target_file_bytes,
        number,
        open: None,
        last: None,
        done: Vec::new(),
    };
    while let Some(entry) = merged.next()? {
        if retention.keep(entry.key()) {
            outputs.add(&entry)?;
        }
    }
    outputs.finish()?;
    Ok(outputs.done)
}
