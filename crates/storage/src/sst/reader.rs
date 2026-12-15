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

//! The SST reader: opening a file, and reading versions from it.

use std::cmp::Ordering;
use std::fmt;
use std::iter::FusedIterator;
use std::ops::{Bound, RangeBounds};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use softshell_codec::slz::{self, SlzErrorKind};
use softshell_core::bytes::ByteReader;
use softshell_core::crc32c;
use softshell_core::error::CoreError;
use softshell_core::limits::Limits;
use softshell_platform::vfs::{RandomAccessFile, Vfs};

use super::{
    Block, BlockCursor, BlockHandle, BlockKind, Compression, FOOTER_LEN, Footer, Part, SstError,
    TRAILER_LEN, TableProperties,
};
use crate::bloom::BloomFilter;
use crate::cache::{BlockCache, BlockKey, ReadEvent};
use crate::error::{CorruptionDetail, Location, Measure, StorageError};
use crate::key::{self, InternalKey, Sequence, ValueKind};

/// An open SST file: its footer, index, filter, and properties, checked
/// and held in memory, with its data blocks read on demand.
///
/// [`open`](Self::open) checks the whole layout before it reads any data
/// block: the footer, then where each block is and how large, then the
/// metaindex, index, filter, and properties blocks, and the properties
/// against the index. A handle outside the file, out of its place in the
/// layout, or larger than [`Limits::max_decompressed_bytes`] is rejected
/// before the block it names is read, so a damaged file never makes the
/// reader allocate more than the limit for one block.
///
/// Each data block is read when a lookup or an iterator reaches it, and
/// checked as a whole: its checksum, its entries, and that its keys fit
/// its index entry. A problem found then is an error from that call.
///
/// A table that [`Storage`](crate::db::Storage) opens looks for each data
/// block in the engine's block cache before it reads the file, and keeps
/// each block it reads there, already checked.
///
/// Cloning a `Table` is cheap: clones share the open file and the blocks
/// held in memory. A `Table` is `Send` and `Sync`.
#[derive(Clone)]
pub struct Table {
    inner: Arc<Inner>,
}

/// What a [`Table`] holds.
struct Inner {
    /// The file, and how errors name it.
    file: FileReader,
    /// The file's size.
    file_bytes: u64,
    /// The index block's offset, where errors in its handles are found.
    index_offset: u64,
    /// The filter block's offset, where a problem with the filter is found.
    filter_offset: u64,
    /// The properties block's offset, where a problem with the properties
    /// is found.
    properties_offset: u64,
    /// The index block.
    index: Arc<Block>,
    /// The bloom filter.
    filter: BloomFilter,
    /// The properties.
    properties: TableProperties,
    /// The block cache that keeps the data blocks, if there is one.
    cached: Option<CachedBlocks>,
}

/// The block cache a [`Table`] keeps its data blocks in, and the file
/// number it keeps them under.
struct CachedBlocks {
    cache: Arc<BlockCache>,
    file: u64,
}

impl Table {
    /// Opens the SST file at `path`, reading and checking everything but
    /// its data blocks, with `limits` for every size it reads.
    ///
    /// # Errors
    ///
    /// - [`StorageError::Io`] when the file can't be opened or read.
    /// - [`StorageError::Corruption`] with a [`CorruptionDetail`] from
    ///   [`Footer::decode`], at the footer's offset, when the footer is
    ///   damaged, of another format, or of another version, or the file is
    ///   shorter than a footer, which is at offset 0.
    /// - [`StorageError::Corruption`] with [`CorruptionDetail::Sst`] when a
    ///   handle is out of its place
    ///   ([`OutOfBounds`](SstError::OutOfBounds) or
    ///   [`Misplaced`](SstError::Misplaced)), at the offset of the footer
    ///   or block that holds the handle; when the metaindex, index, filter,
    ///   or properties block is damaged, at the block's offset; and when
    ///   the properties don't fit the index
    ///   ([`BadProperties`](SstError::BadProperties)), at the properties
    ///   block's offset.
    /// - [`StorageError::Limit`] with [`Measure::Block`] when a block's
    ///   handle, or its SLZ stream, gives a size over
    ///   [`Limits::max_decompressed_bytes`], and with [`Measure::Key`] or
    ///   [`Measure::Value`] when a key or value in a block read is over its
    ///   limit.
    pub fn open(vfs: &dyn Vfs, path: &Path, limits: &Limits) -> Result<Self, StorageError> {
        Self::open_with(vfs, path, limits, None)
    }

    /// Opens the SST file at `path` as [`open`](Self::open) does, then
    /// looks for each data block in `cache`, under file number `file`,
    /// before it reads the file, and keeps each block it reads there.
    /// `file` must be this file's number alone among the files whose blocks
    /// `cache` keeps, or a read could find another file's block.
    ///
    /// # Errors
    ///
    /// Those of [`open`](Self::open).
    pub(crate) fn open_cached(
        vfs: &dyn Vfs,
        path: &Path,
        limits: &Limits,
        cache: Arc<BlockCache>,
        file: u64,
    ) -> Result<Self, StorageError> {
        Self::open_with(vfs, path, limits, Some(CachedBlocks { cache, file }))
    }

    /// Opens the SST file at `path`, keeping its data blocks in `cached`.
    fn open_with(
        vfs: &dyn Vfs,
        path: &Path,
        limits: &Limits,
        cached: Option<CachedBlocks>,
    ) -> Result<Self, StorageError> {
        let file = vfs.open_read(path).map_err(StorageError::Io)?;
        let file_bytes = file.len();
        let reader = FileReader {
            file,
            path: path.to_path_buf(),
            limits: *limits,
        };
        let footer_start = file_bytes.saturating_sub(FOOTER_LEN);
        let footer_len = file_bytes.min(FOOTER_LEN);
        let mut footer = vec![0; usize::try_from(footer_len).unwrap_or(usize::MAX)];
        reader
            .file
            .read_exact_at(footer_start, &mut footer)
            .map_err(StorageError::Io)?;
        let footer =
            Footer::decode(&footer).map_err(|detail| reader.corruption(footer_start, detail))?;
        reader.check_place(Part::Index, footer.index, footer_start, footer_start)?;
        reader.check_place(
            Part::Metaindex,
            footer.metaindex,
            footer.index.offset,
            footer_start,
        )?;
        let metaindex = reader.read_entries(BlockKind::Metaindex, footer.metaindex)?;
        let at = footer.metaindex.offset;
        let (filter, properties) = meta_handles(&metaindex).map_err(|e| reader.error(at, e))?;
        reader.check_place(Part::Properties, properties, at, at)?;
        reader.check_place(Part::Filter, filter, properties.offset, at)?;
        let index = reader.read_entries(BlockKind::Index, footer.index)?;
        check_data_handles(&reader, &index, filter, footer.index.offset)?;
        let filter_offset = filter.offset;
        let bits = reader.read_block(Part::Filter, filter)?;
        let filter = BloomFilter::new(bits).ok_or_else(|| {
            reader.error(
                filter_offset,
                SstError::Malformed {
                    part: Part::Filter,
                    error: CoreError::UnexpectedEnd {
                        offset: 0,
                        needed: 1,
                        available: 0,
                    },
                },
            )
        })?;
        let contents = reader.read_block(Part::Properties, properties)?;
        let at = properties.offset;
        let properties = TableProperties::decode(&contents, limits)
            .and_then(|decoded| check_properties(decoded, &index, filter_offset))
            .map_err(|e| reader.error(at, e))?;
        Ok(Self {
            inner: Arc::new(Inner {
                file: reader,
                file_bytes,
                index_offset: footer.index.offset,
                filter_offset,
                properties_offset: at,
                index,
                filter,
                properties,
                cached,
            }),
        })
    }

    /// The file's path, as it was opened.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.inner.file.path
    }

    /// The file's size, in bytes.
    #[must_use]
    pub fn file_bytes(&self) -> u64 {
        self.inner.file_bytes
    }

    /// The number of data blocks.
    #[must_use]
    pub fn data_blocks(&self) -> usize {
        self.inner.index.len()
    }

    /// What the file's properties block records.
    #[must_use]
    pub fn properties(&self) -> &TableProperties {
        &self.inner.properties
    }

    /// Whether the file may hold a version of `user_key`: `false` means it
    /// holds none, and `true` that it may. About 1 in 120 user keys that
    /// the file doesn't hold gets `true`.
    #[must_use]
    pub fn may_contain(&self, user_key: &[u8]) -> bool {
        self.inner.filter.may_contain(user_key)
    }

    /// The newest version of `user_key` at or before sequence number `at`,
    /// a tombstone included, or `None` when the file holds none. It probes
    /// the bloom filter first, and reads at most one data block.
    ///
    /// # Errors
    ///
    /// The errors of reading a data block: [`StorageError::Io`],
    /// [`StorageError::Corruption`] at the block's offset, or at the index
    /// block's for a handle that doesn't decode, and
    /// [`StorageError::Limit`] for a size over the limits the table was
    /// opened with.
    pub fn get(&self, user_key: &[u8], at: Sequence) -> Result<Option<TableEntry>, StorageError> {
        if !self.may_contain(user_key) {
            self.inner.count(ReadEvent::FilterProbe {
                false_positive: false,
            });
            return Ok(None);
        }
        let inner = &*self.inner;
        let target = InternalKey::new(user_key, at, ValueKind::Put);
        let mut cursor = TwoLevel::new(inner);
        cursor.seek(inner, target.as_bytes())?;
        let found = cursor.is_valid() && cursor.user_key() == user_key;
        inner.count(ReadEvent::FilterProbe {
            false_positive: !found,
        });
        if !found {
            return Ok(None);
        }
        cursor.entry(inner).map(Some)
    }

    /// Reads every data block from the file, ignoring the block cache, and
    /// checks the file as a whole: each block as a read would check it,
    /// then that the properties agree with the blocks (the entry count,
    /// the smallest and largest keys, the sequence range, and the data's
    /// size before compression) and that the bloom filter passes every
    /// user key the blocks hold. A lookup trusts the filter, so a filter
    /// that misses a key would hide the key's versions, and only this
    /// check finds that.
    ///
    /// It goes on past a damaged block, so `problems` gets one error for
    /// each damaged block, and each user key the filter misses. The
    /// properties are compared only when every block read.
    pub(crate) fn verify(&self, problems: &mut Vec<StorageError>) -> TableTally {
        let inner = &*self.inner;
        let mut tally = TableTally::default();
        let mut seen = Seen::default();
        let mut index = BlockCursor::new(Arc::clone(&inner.index));
        if let Err(error) = index.seek_to_first() {
            problems.push(inner.index_error(error));
            return tally;
        }
        let mut whole = true;
        while index.is_valid() {
            let block = handle_in(&index, Part::Index)
                .map_err(|e| inner.index_error(e))
                .and_then(|handle| inner.read_data_block(&index, handle).map(|b| (handle, b)));
            match block {
                Ok((handle, block)) => {
                    tally.data_blocks = tally.data_blocks.saturating_add(1);
                    let at = handle.offset;
                    if let Err(error) = seen.add_block(&block, &inner.filter, &mut tally) {
                        whole = false;
                        problems.push(inner.file.error(at, error));
                    }
                }
                Err(error) => {
                    whole = false;
                    problems.push(error);
                }
            }
            if let Err(error) = index.advance() {
                problems.push(inner.index_error(error));
                return tally;
            }
        }
        if seen.missed_by_filter > 0 {
            problems.push(inner.file.error(
                inner.filter_offset,
                SstError::FilterMissesKeys {
                    keys: seen.missed_by_filter,
                },
            ));
        }
        if whole && !seen.matches(&inner.properties) {
            problems.push(
                inner
                    .file
                    .error(inner.properties_offset, SstError::BadProperties),
            );
        }
        tally
    }

    /// Every version of every user key in `user_keys`, in internal-key
    /// order: by user key, then newest first.
    ///
    /// The iterator is double-ended, so `.rev()` walks the same versions
    /// backward. It owns a clone of the table, and reads each data block
    /// when it reaches it. A range whose start comes after its end holds
    /// nothing.
    ///
    /// Each item is a `Result`. After an error, the iterator returns
    /// `None` from both ends.
    ///
    /// ```
    /// use std::ops::Bound;
    /// use std::path::Path;
    ///
    /// use softshell_core::limits::Limits;
    /// use softshell_platform::mem::MemVfs;
    /// use softshell_platform::vfs::Vfs;
    /// use softshell_storage::key::Sequence;
    /// use softshell_storage::sst::{Table, TableOptions, TableWriter};
    ///
    /// let vfs = MemVfs::new();
    /// vfs.create_dir_all(Path::new("/db"))?;
    /// let limits = Limits::default();
    /// let mut writer = TableWriter::create(&vfs, Path::new("/db"), 1, TableOptions::default(), &limits)?;
    /// for (n, key) in [&b"a"[..], b"b", b"c"].into_iter().enumerate() {
    ///     let seq = Sequence::new(u64::try_from(n)? + 1).ok_or("out of range")?;
    ///     writer.add(key, seq, Some(b""))?;
    /// }
    /// let table = Table::open(&vfs, &writer.finish()?.path, &limits)?;
    ///
    /// let range = (Bound::Excluded(&b"a"[..]), Bound::Included(&b"c"[..]));
    /// let keys = table
    ///     .range(range)
    ///     .map(|entry| entry.map(|entry| entry.user_key().to_vec()))
    ///     .collect::<Result<Vec<_>, _>>()?;
    /// assert_eq!(keys, [b"b".to_vec(), b"c".to_vec()]);
    /// let last = table.range(range).next_back().transpose()?.ok_or("empty")?;
    /// assert_eq!(last.user_key(), b"c");
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[must_use]
    pub fn range<R: RangeBounds<[u8]>>(&self, user_keys: R) -> TableIter {
        TableIter {
            table: self.clone(),
            start: user_keys.start_bound().map(<[u8]>::to_vec),
            end: user_keys.end_bound().map(<[u8]>::to_vec),
            front: None,
            back: None,
            front_at: None,
            back_at: None,
            done: false,
        }
    }

    /// Every version in the file, in internal-key order:
    /// [`range`](Self::range) over every user key.
    #[must_use]
    pub fn iter(&self) -> TableIter {
        self.range(..)
    }
}

impl fmt::Debug for Table {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Table")
            .field("path", &self.inner.file.path)
            .field("file_bytes", &self.inner.file_bytes)
            .field("data_blocks", &self.inner.index.len())
            .field("properties", &self.inner.properties)
            .finish_non_exhaustive()
    }
}

/// An open file, with the path and limits that its errors and reads use.
struct FileReader {
    /// The file.
    file: Arc<dyn RandomAccessFile>,
    /// Its path, as it was opened.
    path: PathBuf,
    /// The limits on every size read from it.
    limits: Limits,
}

impl FileReader {
    /// The error for `error`, found in the part at `offset`: a limit error
    /// for [`SstError::TooLarge`], and corruption for anything else.
    fn error(&self, offset: u64, error: SstError) -> StorageError {
        match error {
            SstError::TooLarge {
                what, max, found, ..
            } => self.limit(offset, what, max, found),
            error => self.corruption(offset, CorruptionDetail::Sst(error)),
        }
    }

    /// Corruption at `offset`.
    fn corruption(&self, offset: u64, detail: CorruptionDetail) -> StorageError {
        StorageError::Corruption {
            file: self.path.clone(),
            offset,
            detail,
        }
    }

    /// A size over its limit, read at `offset`.
    fn limit(&self, offset: u64, what: Measure, max: u64, found: u64) -> StorageError {
        StorageError::Limit {
            what,
            max,
            found,
            location: Some(Location {
                file: self.path.clone(),
                offset,
            }),
        }
    }

    /// Checks that the block at `handle`, which was read at `at`, ends with
    /// its trailer exactly at `end`, where the layout puts the next part,
    /// and isn't larger than the limit.
    fn check_place(
        &self,
        part: Part,
        handle: BlockHandle,
        end: u64,
        at: u64,
    ) -> Result<(), StorageError> {
        match handle.end() {
            Some(found) if found == end => self.check_size(handle, at),
            Some(found) if found < end => {
                let expected = end.saturating_sub(found.saturating_sub(handle.offset));
                Err(self.error(
                    at,
                    SstError::Misplaced {
                        part,
                        handle,
                        expected,
                    },
                ))
            }
            Some(_) | None => Err(self.error(at, SstError::OutOfBounds { part, handle, end })),
        }
    }

    /// Checks that the block at `handle`, which was read at `at`, isn't
    /// larger than [`Limits::max_decompressed_bytes`].
    fn check_size(&self, handle: BlockHandle, at: u64) -> Result<(), StorageError> {
        let max = u64::try_from(self.limits.max_decompressed_bytes).unwrap_or(u64::MAX);
        if handle.size > max {
            return Err(self.limit(at, Measure::Block, max, handle.size));
        }
        Ok(())
    }

    /// Reads the block at `handle`, whose size was checked, checks its
    /// trailer, and returns its contents, decompressed.
    fn read_block(&self, part: Part, handle: BlockHandle) -> Result<Vec<u8>, StorageError> {
        let corrupt = |error| self.error(handle.offset, error);
        let size = usize::try_from(handle.size).unwrap_or(usize::MAX);
        let len = usize::try_from(handle.size.saturating_add(TRAILER_LEN)).unwrap_or(usize::MAX);
        let mut bytes = vec![0; len];
        self.file
            .read_exact_at(handle.offset, &mut bytes)
            .map_err(StorageError::Io)?;
        let mut r = ByteReader::new(&bytes);
        let malformed = |error| corrupt(SstError::Malformed { part, error });
        let stored = r.read_bytes(size).map_err(malformed)?;
        let type_byte = r.read_u8().map_err(malformed)?;
        let checksum = r.read_u32_le().map_err(malformed)?;
        if crc32c::mask(crc32c::extend(crc32c::crc32c(stored), &[type_byte])) != checksum {
            return Err(corrupt(SstError::BlockChecksum { part, handle }));
        }
        match Compression::from_byte(type_byte) {
            Some(Compression::None) => {
                bytes.truncate(size);
                Ok(bytes)
            }
            Some(Compression::Slz) => {
                slz::decompress(stored, self.limits).map_err(|error| match *error.kind() {
                    SlzErrorKind::TooLarge { max, found } => self.limit(
                        handle.offset,
                        Measure::Block,
                        u64::try_from(max).unwrap_or(u64::MAX),
                        found,
                    ),
                    _ => corrupt(SstError::Compression { part, error }),
                })
            }
            None => Err(corrupt(SstError::UnknownCompression {
                part,
                found: type_byte,
            })),
        }
    }

    /// Reads the block of entries at `handle`, whose size was checked, and
    /// checks it as a block of `kind`.
    fn read_entries(
        &self,
        kind: BlockKind,
        handle: BlockHandle,
    ) -> Result<Arc<Block>, StorageError> {
        let contents = self.read_block(kind.into(), handle)?;
        Block::decode(contents, kind, &self.limits)
            .map(Arc::new)
            .map_err(|error| self.error(handle.offset, error))
    }
}

/// The handle in the value of `cursor`'s entry, in a block of `part`.
fn handle_in(cursor: &BlockCursor, part: Part) -> Result<BlockHandle, SstError> {
    let base = u64::try_from(cursor.value_offset()).unwrap_or(u64::MAX);
    let mut r = ByteReader::with_base(cursor.value(), base);
    BlockHandle::decode(&mut r)
        .and_then(|handle| r.finish().map(|()| handle))
        .map_err(|error| SstError::Malformed { part, error })
}

/// The handles of the filter and properties blocks, from the metaindex.
fn meta_handles(metaindex: &Arc<Block>) -> Result<(BlockHandle, BlockHandle), SstError> {
    if metaindex.len() != 2 {
        return Err(SstError::BadMetaindex);
    }
    let mut cursor = BlockCursor::new(Arc::clone(metaindex));
    cursor.seek_to_first()?;
    if cursor.key() != b"filter" {
        return Err(SstError::BadMetaindex);
    }
    let filter = handle_in(&cursor, Part::Metaindex)?;
    cursor.advance()?;
    if cursor.key() != b"properties" {
        return Err(SstError::BadMetaindex);
    }
    let properties = handle_in(&cursor, Part::Metaindex)?;
    Ok((filter, properties))
}

/// Checks the data blocks' handles in the index, read at `at`: they follow
/// one another from offset 0 to the filter block, each within the limit.
fn check_data_handles(
    reader: &FileReader,
    index: &Arc<Block>,
    filter: BlockHandle,
    at: u64,
) -> Result<(), StorageError> {
    let mut cursor = BlockCursor::new(Arc::clone(index));
    cursor.seek_to_first().map_err(|e| reader.error(at, e))?;
    let mut expected = 0;
    while cursor.is_valid() {
        let handle = handle_in(&cursor, Part::Index).map_err(|e| reader.error(at, e))?;
        let end = match handle.end() {
            Some(end) if end <= filter.offset => end,
            Some(_) | None => {
                return Err(reader.error(
                    at,
                    SstError::OutOfBounds {
                        part: Part::Data,
                        handle,
                        end: filter.offset,
                    },
                ));
            }
        };
        if handle.offset != expected {
            return Err(reader.error(
                at,
                SstError::Misplaced {
                    part: Part::Data,
                    handle,
                    expected,
                },
            ));
        }
        reader.check_size(handle, at)?;
        expected = end;
        cursor.advance().map_err(|e| reader.error(at, e))?;
    }
    if expected != filter.offset {
        return Err(reader.error(
            at,
            SstError::Misplaced {
                part: Part::Filter,
                handle: filter,
                expected,
            },
        ));
    }
    Ok(())
}

/// Checks the properties against the index: the largest key is the
/// index's last, the data blocks end where the filter block starts, at
/// `filter_offset`, and there are at least as many entries as data blocks.
fn check_properties(
    properties: TableProperties,
    index: &Arc<Block>,
    filter_offset: u64,
) -> Result<TableProperties, SstError> {
    let mut cursor = BlockCursor::new(Arc::clone(index));
    cursor.seek_to_last()?;
    let blocks = u64::try_from(index.len()).unwrap_or(u64::MAX);
    if properties.largest.as_bytes() != cursor.key()
        || properties.entries < blocks
        || properties.stored_data_bytes != filter_offset
    {
        return Err(SstError::BadProperties);
    }
    Ok(properties)
}

/// A position in a table: on an index entry and, when on an entry, on its
/// data block.
#[derive(Clone)]
struct TwoLevel {
    /// The index entry of the data block.
    index: BlockCursor,
    /// The data block, or none when the index cursor is on none.
    data: Option<BlockCursor>,
}

impl TwoLevel {
    /// A position on no entry of `table`.
    fn new(table: &Inner) -> Self {
        Self {
            index: BlockCursor::new(Arc::clone(&table.index)),
            data: None,
        }
    }

    /// Whether the position is on an entry.
    fn is_valid(&self) -> bool {
        self.data.as_ref().is_some_and(BlockCursor::is_valid)
    }

    /// The current entry's user key.
    fn user_key(&self) -> &[u8] {
        key::user_key_of(self.data.as_ref().map_or(&[][..], BlockCursor::key))
    }

    /// Where the current entry is: its data block's index entry's offset,
    /// then its offset in that block. Positions compare in file order.
    fn position(&self) -> (usize, usize) {
        (
            self.index.offset(),
            self.data.as_ref().map_or(0, BlockCursor::offset),
        )
    }

    /// The current entry, which must be valid.
    fn entry(&self, table: &Inner) -> Result<TableEntry, StorageError> {
        let data = self.data.as_ref().filter(|data| data.is_valid());
        let entry = data.and_then(|data| {
            Some(TableEntry {
                key: InternalKey::decode(data.key())?,
                value: data.value().to_vec(),
            })
        });
        entry.ok_or_else(|| {
            let offset = u64::try_from(self.position().1).unwrap_or(u64::MAX);
            let error = SstError::NotInternalKey {
                part: Part::Data,
                offset,
            };
            table.data_error(&self.index, error)
        })
    }

    /// Moves to the first entry at or after `target`, an encoded internal
    /// key.
    fn seek(&mut self, table: &Inner, target: &[u8]) -> Result<(), StorageError> {
        self.index.seek(target).map_err(|e| table.index_error(e))?;
        self.load(table)?;
        if let Some(data) = &mut self.data {
            data.seek(target)
                .map_err(|e| table.data_error(&self.index, e))?;
        }
        self.skip_forward(table)
    }

    /// Moves to the first entry.
    fn seek_to_first(&mut self, table: &Inner) -> Result<(), StorageError> {
        self.index
            .seek_to_first()
            .map_err(|e| table.index_error(e))?;
        self.load(table)?;
        if let Some(data) = &mut self.data {
            data.seek_to_first()
                .map_err(|e| table.data_error(&self.index, e))?;
        }
        self.skip_forward(table)
    }

    /// Moves to the last entry.
    fn seek_to_last(&mut self, table: &Inner) -> Result<(), StorageError> {
        self.index
            .seek_to_last()
            .map_err(|e| table.index_error(e))?;
        self.load(table)?;
        if let Some(data) = &mut self.data {
            data.seek_to_last()
                .map_err(|e| table.data_error(&self.index, e))?;
        }
        self.skip_backward(table)
    }

    /// Moves to the next entry.
    fn next(&mut self, table: &Inner) -> Result<(), StorageError> {
        if let Some(data) = &mut self.data {
            data.advance()
                .map_err(|e| table.data_error(&self.index, e))?;
        }
        self.skip_forward(table)
    }

    /// Moves to the entry before.
    fn prev(&mut self, table: &Inner) -> Result<(), StorageError> {
        if let Some(data) = &mut self.data {
            data.retreat()
                .map_err(|e| table.data_error(&self.index, e))?;
        }
        self.skip_backward(table)
    }

    /// Loads the data block of the current index entry, or none.
    fn load(&mut self, table: &Inner) -> Result<(), StorageError> {
        self.data = if self.index.is_valid() {
            Some(BlockCursor::new(table.data_block(&self.index)?))
        } else {
            None
        };
        Ok(())
    }

    /// Past the end of a data block, moves to the first entry of the next.
    fn skip_forward(&mut self, table: &Inner) -> Result<(), StorageError> {
        while self.data.is_some() && !self.is_valid() {
            self.index.advance().map_err(|e| table.index_error(e))?;
            self.load(table)?;
            if let Some(data) = &mut self.data {
                data.seek_to_first()
                    .map_err(|e| table.data_error(&self.index, e))?;
            }
        }
        Ok(())
    }

    /// Before the start of a data block, moves to the last entry of the
    /// one before.
    fn skip_backward(&mut self, table: &Inner) -> Result<(), StorageError> {
        while self.data.is_some() && !self.is_valid() {
            self.index.retreat().map_err(|e| table.index_error(e))?;
            self.load(table)?;
            if let Some(data) = &mut self.data {
                data.seek_to_last()
                    .map_err(|e| table.data_error(&self.index, e))?;
            }
        }
        Ok(())
    }
}

/// What [`Table::verify`] read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TableTally {
    /// The data blocks it read and checked.
    pub(crate) data_blocks: u64,
    /// The entries in those blocks.
    pub(crate) entries: u64,
}

/// What [`Table::verify`] has found in the data blocks so far, to compare
/// with the properties.
#[derive(Debug, Default)]
struct Seen {
    entries: u64,
    smallest: Option<InternalKey>,
    largest: Option<InternalKey>,
    sequences: Option<(Sequence, Sequence)>,
    raw_data_bytes: u64,
    /// The last user key whose filter probe was made.
    user_key: Option<Vec<u8>>,
    /// The user keys the filter rejected.
    missed_by_filter: u64,
}

impl Seen {
    /// Adds the entries of `block`, a data block read in file order, and
    /// probes `filter` with each user key that starts there.
    ///
    /// # Errors
    ///
    /// [`SstError::NotInternalKey`], or an error walking the block, which
    /// [`Block::decode`] has already ruled out.
    fn add_block(
        &mut self,
        block: &Arc<Block>,
        filter: &BloomFilter,
        tally: &mut TableTally,
    ) -> Result<(), SstError> {
        self.raw_data_bytes = self
            .raw_data_bytes
            .saturating_add(u64::try_from(block.size()).unwrap_or(u64::MAX));
        let mut cursor = BlockCursor::new(Arc::clone(block));
        cursor.seek_to_first()?;
        while cursor.is_valid() {
            let key = InternalKey::decode(cursor.key()).ok_or(SstError::NotInternalKey {
                part: Part::Data,
                offset: u64::try_from(cursor.offset()).unwrap_or(u64::MAX),
            })?;
            self.add_key(key, filter);
            tally.entries = tally.entries.saturating_add(1);
            cursor.advance()?;
        }
        Ok(())
    }

    /// Adds one entry's key.
    fn add_key(&mut self, key: InternalKey, filter: &BloomFilter) {
        self.entries = self.entries.saturating_add(1);
        let sequence = key.sequence();
        self.sequences = Some(match self.sequences {
            None => (sequence, sequence),
            Some((low, high)) => (low.min(sequence), high.max(sequence)),
        });
        if self.user_key.as_deref() != Some(key.user_key()) {
            if !filter.may_contain(key.user_key()) {
                self.missed_by_filter = self.missed_by_filter.saturating_add(1);
            }
            self.user_key = Some(key.user_key().to_vec());
        }
        if self.smallest.is_none() {
            self.smallest = Some(key.clone());
        }
        self.largest = Some(key);
    }

    /// Whether the blocks hold what `properties` say.
    fn matches(&self, properties: &TableProperties) -> bool {
        self.entries == properties.entries
            && self.smallest.as_ref() == Some(&properties.smallest)
            && self.largest.as_ref() == Some(&properties.largest)
            && self.sequences == Some((properties.smallest_sequence, properties.largest_sequence))
            && self.raw_data_bytes == properties.raw_data_bytes
    }
}

impl Inner {
    /// Counts `event` in the block cache's counters, when the table reads
    /// through the block cache. A table opened on its own counts nothing.
    fn count(&self, event: ReadEvent) {
        if let Some(cached) = &self.cached {
            cached.cache.count(event);
        }
    }

    /// An error found in the index block.
    fn index_error(&self, error: SstError) -> StorageError {
        self.file.error(self.index_offset, error)
    }

    /// An error found in the data block of `index`'s entry: at the block's
    /// offset, or at the index's if its handle doesn't decode.
    fn data_error(&self, index: &BlockCursor, error: SstError) -> StorageError {
        match handle_in(index, Part::Index) {
            Ok(handle) => self.file.error(handle.offset, error),
            Err(_) => self.index_error(error),
        }
    }

    /// The data block of `index`'s entry: from the block cache, or read
    /// and checked that its keys fit the entry: its last key is the
    /// entry's key, and its first comes after the entry before's. A block
    /// read is then kept in the block cache.
    ///
    /// A cached block was checked against the same entry when it was read:
    /// the data blocks' handles follow one another, so each offset belongs
    /// to one entry of the index.
    fn data_block(&self, index: &BlockCursor) -> Result<Arc<Block>, StorageError> {
        let handle = handle_in(index, Part::Index).map_err(|e| self.index_error(e))?;
        let key = self.cached.as_ref().map(|cached| {
            let key = BlockKey {
                file: cached.file,
                offset: handle.offset,
            };
            (&cached.cache, key)
        });
        if let Some(block) = key.and_then(|(cache, key)| cache.get(key)) {
            return Ok(block);
        }
        let block = self.read_data_block(index, handle)?;
        if let Some((cache, key)) = key {
            cache.count(ReadEvent::BlockRead);
            cache.insert(key, &block);
        }
        Ok(block)
    }

    /// Reads the data block at `handle`, which `index`'s entry holds, and
    /// checks that its keys fit the entry.
    fn read_data_block(
        &self,
        index: &BlockCursor,
        handle: BlockHandle,
    ) -> Result<Arc<Block>, StorageError> {
        let block = self.file.read_entries(BlockKind::Data, handle)?;
        let error = |e| self.file.error(handle.offset, e);
        let mut cursor = BlockCursor::new(Arc::clone(&block));
        cursor.seek_to_last().map_err(error)?;
        if cursor.key() != index.key() {
            return Err(error(SstError::IndexMismatch));
        }
        let mut before = index.clone();
        before.retreat().map_err(|e| self.index_error(e))?;
        if before.is_valid() {
            cursor.seek_to_first().map_err(error)?;
            if key::compare_encoded(cursor.key(), before.key()) != Ordering::Greater {
                return Err(error(SstError::IndexMismatch));
            }
        }
        Ok(block)
    }
}

/// A version read from an SST file.
#[derive(Clone, PartialEq, Eq)]
pub struct TableEntry {
    /// The version's internal key.
    key: InternalKey,
    /// The value: empty for a tombstone.
    value: Vec<u8>,
}

impl TableEntry {
    /// The version's internal key.
    #[must_use]
    pub fn key(&self) -> &InternalKey {
        &self.key
    }

    /// The user key.
    #[must_use]
    pub fn user_key(&self) -> &[u8] {
        self.key.user_key()
    }

    /// The sequence number of the write.
    #[must_use]
    pub fn sequence(&self) -> Sequence {
        self.key.sequence()
    }

    /// Whether the version is a put or a tombstone.
    #[must_use]
    pub fn kind(&self) -> ValueKind {
        self.key.kind()
    }

    /// The value a put wrote, or `None` for a tombstone.
    #[must_use]
    pub fn value(&self) -> Option<&[u8]> {
        match self.kind() {
            ValueKind::Put => Some(&self.value),
            ValueKind::Delete => None,
        }
    }
}

impl fmt::Debug for TableEntry {
    /// Shows sizes, the sequence number, and the kind, and no byte of the
    /// key or the value, so it is safe to log.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TableEntry")
            .field("user_key_bytes", &self.user_key().len())
            .field("sequence", &self.sequence())
            .field("kind", &self.kind())
            .field("value_bytes", &self.value.len())
            .finish()
    }
}

/// The versions in a range of user keys of a [`Table`], from
/// [`Table::range`] or [`Table::iter`].
pub struct TableIter {
    /// The table.
    table: Table,
    /// The range's start.
    start: Bound<Vec<u8>>,
    /// The range's end.
    end: Bound<Vec<u8>>,
    /// The entry `next` returned last, once it has been called.
    front: Option<TwoLevel>,
    /// The entry `next_back` returned last, once it has been called.
    back: Option<TwoLevel>,
    /// The position of the entry `next` returned last.
    front_at: Option<(usize, usize)>,
    /// The position of the entry `next_back` returned last.
    back_at: Option<(usize, usize)>,
    /// Whether both ends have met, the range is used up, or an error was
    /// returned.
    done: bool,
}

impl TableIter {
    /// Moves the front to the next entry in the range, if any.
    fn step_front(&mut self) -> Result<Option<TableEntry>, StorageError> {
        let table = &*self.table.inner;
        let cursor = match &mut self.front {
            Some(cursor) => {
                cursor.next(table)?;
                cursor
            }
            None => {
                let mut cursor = TwoLevel::new(table);
                seek_start(&mut cursor, table, &self.start)?;
                self.front.insert(cursor)
            }
        };
        if !cursor.is_valid() || !before_end(cursor.user_key(), &self.end) {
            return Ok(None);
        }
        let at = cursor.position();
        if self.back_at.is_some_and(|back| at >= back) {
            return Ok(None);
        }
        self.front_at = Some(at);
        cursor.entry(table).map(Some)
    }

    /// Moves the back to the entry before, in the range, if any.
    fn step_back(&mut self) -> Result<Option<TableEntry>, StorageError> {
        let table = &*self.table.inner;
        let cursor = match &mut self.back {
            Some(cursor) => {
                cursor.prev(table)?;
                cursor
            }
            None => {
                let mut cursor = TwoLevel::new(table);
                seek_end(&mut cursor, table, &self.end)?;
                self.back.insert(cursor)
            }
        };
        if !cursor.is_valid() || !after_start(cursor.user_key(), &self.start) {
            return Ok(None);
        }
        let at = cursor.position();
        if self.front_at.is_some_and(|front| at <= front) {
            return Ok(None);
        }
        self.back_at = Some(at);
        cursor.entry(table).map(Some)
    }

    /// Ends the iteration after `step` returns nothing or an error.
    fn finish(
        &mut self,
        step: Result<Option<TableEntry>, StorageError>,
    ) -> Option<<Self as Iterator>::Item> {
        match step {
            Ok(Some(entry)) => Some(Ok(entry)),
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

/// Moves `cursor` to the first entry at or after the range's start.
fn seek_start(
    cursor: &mut TwoLevel,
    table: &Inner,
    start: &Bound<Vec<u8>>,
) -> Result<(), StorageError> {
    match start {
        Bound::Included(user_key) => {
            let target = InternalKey::new(user_key, Sequence::MAX, ValueKind::Put);
            cursor.seek(table, target.as_bytes())
        }
        Bound::Excluded(user_key) => {
            // The last internal key of `user_key`; the entry there, if
            // any, is its oldest version, so skip it.
            let target = InternalKey::new(user_key, Sequence::ZERO, ValueKind::Delete);
            cursor.seek(table, target.as_bytes())?;
            if cursor.is_valid() && cursor.user_key() == user_key.as_slice() {
                cursor.next(table)?;
            }
            Ok(())
        }
        Bound::Unbounded => cursor.seek_to_first(table),
    }
}

/// Moves `cursor` to the last entry at or before the range's end.
fn seek_end(
    cursor: &mut TwoLevel,
    table: &Inner,
    end: &Bound<Vec<u8>>,
) -> Result<(), StorageError> {
    let (target, included) = match end {
        Bound::Included(user_key) => (
            InternalKey::new(user_key, Sequence::ZERO, ValueKind::Delete),
            true,
        ),
        Bound::Excluded(user_key) => (
            InternalKey::new(user_key, Sequence::MAX, ValueKind::Put),
            false,
        ),
        Bound::Unbounded => return cursor.seek_to_last(table),
    };
    cursor.seek(table, target.as_bytes())?;
    if !cursor.is_valid() {
        return cursor.seek_to_last(table);
    }
    // The entry at the target is the end's oldest version when the end is
    // included; anything else there is past the end.
    let at_target = included && cursor.user_key() == target.user_key();
    if !at_target {
        cursor.prev(table)?;
    }
    Ok(())
}

/// Whether `user_key` is at or before the range's end.
fn before_end(user_key: &[u8], end: &Bound<Vec<u8>>) -> bool {
    match end {
        Bound::Included(end) => user_key <= end.as_slice(),
        Bound::Excluded(end) => user_key < end.as_slice(),
        Bound::Unbounded => true,
    }
}

/// Whether `user_key` is at or after the range's start.
fn after_start(user_key: &[u8], start: &Bound<Vec<u8>>) -> bool {
    match start {
        Bound::Included(start) => user_key >= start.as_slice(),
        Bound::Excluded(start) => user_key > start.as_slice(),
        Bound::Unbounded => true,
    }
}

impl Iterator for TableIter {
    type Item = Result<TableEntry, StorageError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let step = self.step_front();
        self.finish(step)
    }
}

impl DoubleEndedIterator for TableIter {
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let step = self.step_back();
        self.finish(step)
    }
}

impl FusedIterator for TableIter {}

impl fmt::Debug for TableIter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TableIter")
            .field("table", &self.table.inner.file.path)
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}
