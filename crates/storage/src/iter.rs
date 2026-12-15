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

//! Reads at a snapshot: a key's newest value, and range scans in either
//! direction over a merging iterator.
//!
//! Every version of a key is in one of these sources, from newest to
//! oldest: the active memtable, the immutable memtables waiting for the
//! flush thread, the level-0 SST files from the newest flush back, and then
//! levels 1–6. A read at a snapshot wants, for each user key, the newest
//! version whose sequence number is at or below the snapshot's, and treats
//! a tombstone as "not found".
//!
//! [`StorageIter`] merges the sources into one stream in internal-key
//! order, forward or in reverse, and skips what the snapshot can't see:
//! versions newer than it, older versions of a key it has already decided,
//! and tombstones. The [`KeyRange`] is pushed down: each memtable and each
//! file walks only the user keys in it, and a file whose key range lies
//! outside it is never opened. Level 0's files may overlap, so each is a
//! source of its own. A deeper level's files don't, so each deeper level is
//! one source that opens its files one at a time, as the walk reaches them.

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

#[cfg(test)]
mod tests;

use std::fmt;
use std::iter::FusedIterator;
use std::ops::{Bound, RangeBounds};
use std::path::Path;
use std::sync::Arc;

use softshell_core::limits::Limits;
use softshell_platform::vfs::Vfs;

use crate::cache::Caches;
use crate::error::StorageError;
use crate::key::{InternalKey, Sequence};
use crate::memtable::{self, MemTable};
use crate::sst::{Table, TableEntry, TableIter, table_name};
use crate::version::{FileMeta, Level, Version};

/// Which way a [`StorageIter`] walks its range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Direction {
    /// From the smallest key to the largest.
    Forward,
    /// From the largest key to the smallest.
    Reverse,
}

/// A range of user keys, which bytewise order sorts: every key from a
/// start bound to an end bound, or every key that starts with a prefix.
///
/// A range whose start comes after its end holds no key. Its `Debug` shows
/// each bound's kind and length, never its bytes, so it is safe to log.
///
/// ```
/// use std::ops::{Bound, RangeBounds};
///
/// use softshell_storage::iter::KeyRange;
///
/// let range = KeyRange::new(Bound::Included(&b"a"[..]), Bound::Excluded(&b"c"[..]));
/// assert!(range.contains(&b"b"[..]));
/// assert!(!range.contains(&b"c"[..]));
///
/// // Every key that starts with `a\xFF`, and nothing else, is below `b`.
/// let prefix = KeyRange::prefix(b"a\xFF");
/// assert_eq!(prefix.end_bound(), Bound::Excluded(&b"b"[..]));
/// assert!(prefix.contains(&b"a\xFF\xFF"[..]));
/// assert!(!prefix.contains(&b"a"[..]));
/// ```
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct KeyRange {
    start: Bound<Vec<u8>>,
    end: Bound<Vec<u8>>,
}

impl KeyRange {
    /// Every key.
    #[must_use]
    pub const fn all() -> Self {
        Self {
            start: Bound::Unbounded,
            end: Bound::Unbounded,
        }
    }

    /// Every key from `start` to `end`.
    #[must_use]
    pub fn new(start: Bound<&[u8]>, end: Bound<&[u8]>) -> Self {
        Self {
            start: start.map(<[u8]>::to_vec),
            end: end.map(<[u8]>::to_vec),
        }
    }

    /// Every key that starts with `prefix`: from `prefix` itself up to,
    /// and not including, the smallest key after all of them. That key is
    /// `prefix` with its trailing `0xFF` bytes dropped and one added to the
    /// last byte left. When every byte is `0xFF`, or `prefix` is empty, no
    /// key comes after them, and the range has no end.
    #[must_use]
    pub fn prefix(prefix: &[u8]) -> Self {
        let mut after = prefix.to_vec();
        while after.last() == Some(&u8::MAX) {
            after.pop();
        }
        let end = match after.last_mut() {
            Some(last) => {
                // `last` isn't `0xFF`, so this adds one.
                *last = last.saturating_add(1);
                Bound::Excluded(after)
            }
            None => Bound::Unbounded,
        };
        Self {
            start: Bound::Included(prefix.to_vec()),
            end,
        }
    }

    /// The range's bounds, borrowed, as the memtable and SST readers take
    /// them.
    fn bounds(&self) -> (Bound<&[u8]>, Bound<&[u8]>) {
        (self.start_bound(), self.end_bound())
    }

    /// Whether `file`'s key range may share a key with this range. A file
    /// for which this is `false` holds no key in it, so a read never opens
    /// it.
    pub(crate) fn overlaps(&self, file: &FileMeta) -> bool {
        let largest = file.largest.user_key();
        let smallest = file.smallest.user_key();
        let reaches_start = match &self.start {
            Bound::Included(start) => largest >= start.as_slice(),
            Bound::Excluded(start) => largest > start.as_slice(),
            Bound::Unbounded => true,
        };
        let reaches_end = match &self.end {
            Bound::Included(end) => smallest <= end.as_slice(),
            Bound::Excluded(end) => smallest < end.as_slice(),
            Bound::Unbounded => true,
        };
        reaches_start && reaches_end
    }
}

impl Default for KeyRange {
    /// Every key, as [`KeyRange::all`].
    fn default() -> Self {
        Self::all()
    }
}

impl RangeBounds<[u8]> for KeyRange {
    fn start_bound(&self) -> Bound<&[u8]> {
        self.start.as_ref().map(Vec::as_slice)
    }

    fn end_bound(&self) -> Bound<&[u8]> {
        self.end.as_ref().map(Vec::as_slice)
    }
}

impl fmt::Debug for KeyRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyRange")
            .field("start_bytes", &self.start.as_ref().map(Vec::len))
            .field("end_bytes", &self.end.as_ref().map(Vec::len))
            .finish()
    }
}

/// The SST files of one database: where they are, the limits to read them
/// with, and the caches that keep them open and keep their blocks.
#[derive(Clone, Copy)]
pub(crate) struct Tables<'a> {
    pub(crate) vfs: &'a dyn Vfs,
    pub(crate) dir: &'a Path,
    pub(crate) limits: &'a Limits,
    pub(crate) caches: &'a Caches,
}

impl Tables<'_> {
    /// The reader of `file`, from the table cache, or opened and cached,
    /// with its data blocks kept in the block cache.
    pub(crate) fn open(&self, file: &FileMeta) -> Result<Table, StorageError> {
        self.caches.table(file.number, |blocks| {
            Table::open_cached(
                self.vfs,
                &self.dir.join(table_name(file.number)),
                self.limits,
                Arc::clone(blocks),
                file.number,
            )
        })
    }
}

/// Levels 1–6, from the top down.
fn deeper_levels() -> impl Iterator<Item = Level> {
    (1..=Level::MAX.get()).filter_map(Level::new)
}

/// Whether `file`'s key range covers `user_key`.
fn covers(file: &FileMeta, user_key: &[u8]) -> bool {
    file.smallest.user_key() <= user_key && user_key <= file.largest.user_key()
}

/// The value of `user_key` at sequence number `at`, in `memtables`, newest
/// first, or in `version`'s files: the newest version at or below `at`, or
/// `None` when that is a tombstone or there is none.
///
/// The sources are searched from newest to oldest, and each holds only
/// versions older than every newer source's, so the first version found is
/// the answer. Level 0's files may overlap, so each one whose range covers
/// the key is searched, from the newest flush back. Each deeper level has
/// at most one such file, found by binary search. [`Table::get`] probes a
/// file's bloom filter before it reads a data block.
pub(crate) fn get(
    tables: Tables<'_>,
    memtables: &[MemTable],
    version: &Version,
    user_key: &[u8],
    at: Sequence,
) -> Result<Option<Vec<u8>>, StorageError> {
    for memtable in memtables {
        if let Some(entry) = memtable.get(user_key, at) {
            return Ok(entry.value().map(<[u8]>::to_vec));
        }
    }
    let level_zero = version.files(Level::ZERO).iter().rev();
    let deeper = deeper_levels().filter_map(|level| {
        let files = version.files(level);
        files.get(files.partition_point(|file| file.largest.user_key() < user_key))
    });
    for file in level_zero.chain(deeper) {
        if !covers(file, user_key) {
            continue;
        }
        if let Some(entry) = tables.open(file)?.get(user_key, at)? {
            return Ok(entry.value().map(<[u8]>::to_vec));
        }
    }
    Ok(None)
}

/// The keys and values of a [`KeyRange`] at a snapshot, in key order or in
/// reverse, from [`Storage::iter`](crate::db::Storage::iter).
///
/// Each item is a key and its value, or an error from reading an SST file:
/// [`StorageError::Io`], [`StorageError::Corruption`], or
/// [`StorageError::Limit`]. After an error, the iterator returns `None`.
///
/// It borrows the storage and the snapshot. It opens each SST file as the
/// walk reaches it, or takes it from the table cache, and holds no lock
/// that a commit or a flush takes, so it never blocks one. Its `Debug`
/// shows no byte of a key or a value, so it is safe to log.
pub struct StorageIter<'a> {
    /// Each source and the version it returns next.
    heads: Vec<Head<'a>>,
    direction: Direction,
    /// The snapshot's sequence number.
    at: Sequence,
    /// Going forward: the user key whose visible version was decided last,
    /// so its older versions are skipped.
    decided: Option<Vec<u8>>,
    /// Whether the range is used up, or an error was returned.
    done: bool,
}

/// A source of versions, and the version it returns next, if any.
struct Head<'a> {
    source: Source<'a>,
    item: Option<Item<'a>>,
}

/// The versions of the range in one memtable, one level-0 file, or one
/// deeper level, in the walk's direction.
enum Source<'a> {
    Memory(memtable::Iter<'a>),
    /// Boxed because an open table is several times the size of a memtable
    /// iterator, and every head would otherwise be that large.
    Files(Box<Files<'a>>),
}

/// A user key and its value, as the iterator yields them.
type KeyValue = (Vec<u8>, Vec<u8>);

/// One version from a [`Source`].
enum Item<'a> {
    Memory(memtable::Entry<'a>),
    File(TableEntry),
}

/// SST files whose key ranges don't overlap, walked one after another in
/// the walk's direction, each opened only when the walk reaches it.
struct Files<'a> {
    tables: Tables<'a>,
    range: KeyRange,
    /// The files not opened yet, in the order the walk reaches them.
    waiting: std::vec::IntoIter<Arc<FileMeta>>,
    /// The versions of the range in the file open now.
    current: Option<TableIter>,
}

impl<'a> StorageIter<'a> {
    /// The keys and values of `range` at sequence number `at`, in
    /// `memtables`, newest first, and `version`'s files, walked in
    /// `direction`. It reads each source's first version in the range, so
    /// an error opening or reading a file comes back here.
    pub(crate) fn new(
        tables: Tables<'a>,
        memtables: &'a [MemTable],
        version: &Version,
        range: &KeyRange,
        at: Sequence,
        direction: Direction,
    ) -> Result<Self, StorageError> {
        let mut sources: Vec<Source<'a>> = memtables
            .iter()
            .map(|memtable| Source::Memory(memtable.range(range.bounds())))
            .collect();
        let level_zero = version
            .files(Level::ZERO)
            .iter()
            .rev()
            .filter(|file| range.overlaps(file))
            .map(|file| vec![Arc::clone(file)]);
        let deeper = deeper_levels().map(|level| {
            version
                .files(level)
                .iter()
                .filter(|file| range.overlaps(file))
                .cloned()
                .collect::<Vec<_>>()
        });
        for mut files in level_zero.chain(deeper) {
            if files.is_empty() {
                continue;
            }
            if direction == Direction::Reverse {
                files.reverse();
            }
            sources.push(Source::Files(Box::new(Files {
                tables,
                range: range.clone(),
                waiting: files.into_iter(),
                current: None,
            })));
        }
        let mut heads = Vec::with_capacity(sources.len());
        for mut source in sources {
            let item = source.step(direction)?;
            heads.push(Head { source, item });
        }
        Ok(Self {
            heads,
            direction,
            at,
            decided: None,
            done: false,
        })
    }

    /// The index of the head whose version comes first in the walk: the
    /// smallest internal key going forward, the largest in reverse. Of two
    /// equal keys, the earlier source's comes first.
    fn first(&self) -> Option<usize> {
        let mut first: Option<(usize, &InternalKey)> = None;
        for (index, head) in self.heads.iter().enumerate() {
            let Some(item) = &head.item else {
                continue;
            };
            let key = item.key();
            let sooner = first.is_none_or(|(_, earlier)| match self.direction {
                Direction::Forward => key < earlier,
                Direction::Reverse => key > earlier,
            });
            if sooner {
                first = Some((index, key));
            }
        }
        first.map(|(index, _)| index)
    }

    /// The version that [`pop`](Self::pop) returns next.
    fn peek(&self) -> Option<&Item<'a>> {
        let head = self.heads.get(self.first()?)?;
        head.item.as_ref()
    }

    /// The next version in the walk, from any source, after which that
    /// source reads its next one.
    fn pop(&mut self) -> Result<Option<Item<'a>>, StorageError> {
        let direction = self.direction;
        let Some(head) = self.first().and_then(|index| self.heads.get_mut(index)) else {
            return Ok(None);
        };
        let item = head.item.take();
        head.item = head.source.step(direction)?;
        Ok(item)
    }

    /// Going forward, each user key's versions come newest first: the
    /// first one at or below the snapshot decides the key.
    fn next_forward(&mut self) -> Result<Option<KeyValue>, StorageError> {
        while let Some(item) = self.pop()? {
            let key = item.key();
            if key.sequence() > self.at || self.decided.as_deref() == Some(key.user_key()) {
                continue;
            }
            self.decided = Some(key.user_key().to_vec());
            if let Some(value) = item.value() {
                return Ok(Some((key.user_key().to_vec(), value.to_vec())));
            }
        }
        Ok(None)
    }

    /// In reverse, each user key's versions come oldest first: the last
    /// one at or below the snapshot decides the key, so the walk reads
    /// them all.
    fn next_reverse(&mut self) -> Result<Option<KeyValue>, StorageError> {
        while let Some(first) = self.pop()? {
            let user_key = first.key().user_key().to_vec();
            let mut visible = None;
            let mut next = Some(first);
            while let Some(item) = next {
                if item.key().sequence() <= self.at {
                    visible = Some(item);
                }
                let same_key = self
                    .peek()
                    .is_some_and(|after| after.key().user_key() == user_key.as_slice());
                next = if same_key { self.pop()? } else { None };
            }
            if let Some(value) = visible.as_ref().and_then(Item::value) {
                return Ok(Some((user_key, value.to_vec())));
            }
        }
        Ok(None)
    }
}

impl Iterator for StorageIter<'_> {
    type Item = Result<(Vec<u8>, Vec<u8>), StorageError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let next = match self.direction {
            Direction::Forward => self.next_forward(),
            Direction::Reverse => self.next_reverse(),
        };
        match next {
            Ok(Some(pair)) => Some(Ok(pair)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(error) => {
                self.done = true;
                Some(Err(error))
            }
        }
    }
}

impl FusedIterator for StorageIter<'_> {}

impl fmt::Debug for StorageIter<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StorageIter")
            .field("sources", &self.heads.len())
            .field("direction", &self.direction)
            .field("at", &self.at)
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl<'a> Source<'a> {
    /// The source's next version in `direction`.
    fn step(&mut self, direction: Direction) -> Result<Option<Item<'a>>, StorageError> {
        match self {
            Self::Memory(iter) => {
                let entry = match direction {
                    Direction::Forward => iter.next(),
                    Direction::Reverse => iter.next_back(),
                };
                Ok(entry.map(Item::Memory))
            }
            Self::Files(files) => Ok(files.step(direction)?.map(Item::File)),
        }
    }
}

impl Item<'_> {
    fn key(&self) -> &InternalKey {
        match self {
            Self::Memory(entry) => entry.key(),
            Self::File(entry) => entry.key(),
        }
    }

    /// A put's value, or `None` for a tombstone.
    fn value(&self) -> Option<&[u8]> {
        match self {
            Self::Memory(entry) => entry.value(),
            Self::File(entry) => entry.value(),
        }
    }
}

impl Files<'_> {
    /// The next version of the range in `direction`, from the file open
    /// now or the next one that holds any.
    fn step(&mut self, direction: Direction) -> Result<Option<TableEntry>, StorageError> {
        loop {
            if let Some(versions) = &mut self.current {
                let entry = match direction {
                    Direction::Forward => versions.next(),
                    Direction::Reverse => versions.next_back(),
                };
                match entry {
                    Some(entry) => return entry.map(Some),
                    None => self.current = None,
                }
            }
            let Some(file) = self.waiting.next() else {
                return Ok(None);
            };
            self.current = Some(self.tables.open(&file)?.range(self.range.bounds()));
        }
    }
}
