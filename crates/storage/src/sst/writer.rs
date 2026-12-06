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

//! The SST writer: entries in, a whole, durable file out.

use std::fmt;
use std::path::{Path, PathBuf};

use softshell_codec::slz;
use softshell_core::crc32c;
use softshell_core::limits::Limits;
use softshell_platform::vfs::{Vfs, WritableFile};

use super::{
    BLOCK_TRAILER_BYTES, BlockBuilder, BlockHandle, Compression, Footer, TableOptions,
    TableProperties, table_name,
};
use crate::bloom::FilterBuilder;
use crate::error::{InvalidInput, Measure, StorageError};
use crate::key::{InternalKey, Sequence, ValueKind};

/// The directory, inside the database directory, where SST files are
/// written before they are renamed into place.
pub(crate) const TMP_DIR: &str = "tmp";

/// What [`TableWriter::finish`] wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct TableInfo {
    /// The file's path: `NNNNNN.sst` in the database directory.
    pub path: PathBuf,
    /// The file's size, in bytes.
    pub file_bytes: u64,
    /// What the file's properties block records.
    pub properties: TableProperties,
}

/// Writes one SST file, from entries added in internal-key order.
///
/// [`create`](Self::create) creates `tmp/NNNNNN.sst` in the database
/// directory. [`add`](Self::add) appends entries, writing each data block
/// once it reaches [`TableOptions::block_bytes`].
/// [`finish`](Self::finish) writes the filter, properties, metaindex, and
/// index blocks and the footer, syncs the file, and renames it to
/// `NNNNNN.sst`, syncing the directory, so the file is whole and durable
/// before anything can name it. A writer dropped before `finish`, or after
/// an error, leaves its file in `tmp/`, which no version names; the
/// directory's owner removes it.
///
/// The writer checks keys and values against the same [`Limits`] a reader
/// uses, and keeps every block within [`Limits::max_decompressed_bytes`],
/// so a reader with those limits can read every file it writes.
///
/// ```
/// use std::path::Path;
///
/// use softshell_core::limits::Limits;
/// use softshell_platform::mem::MemVfs;
/// use softshell_platform::vfs::Vfs;
/// use softshell_storage::key::Sequence;
/// use softshell_storage::sst::{Table, TableOptions, TableWriter};
///
/// let vfs = MemVfs::new();
/// let dir = Path::new("/db");
/// vfs.create_dir_all(dir)?;
/// let limits = Limits::default();
/// let seq = |n| Sequence::new(n).ok_or("out of range");
///
/// let mut writer = TableWriter::create(&vfs, dir, 7, TableOptions::default(), &limits)?;
/// writer.add(b"apple", seq(3)?, Some(b"red"))?;
/// writer.add(b"apple", seq(1)?, None)?;
/// writer.add(b"pear", seq(2)?, Some(b"green"))?;
/// let info = writer.finish()?;
/// assert_eq!(info.path, Path::new("/db/000007.sst"));
/// assert_eq!(info.properties.entries, 3);
///
/// let table = Table::open(&vfs, &info.path, &limits)?;
/// let newest = table.get(b"apple", seq(3)?)?.ok_or("missing")?;
/// assert_eq!(newest.value(), Some(&b"red"[..]));
/// let older = table.get(b"apple", seq(2)?)?.ok_or("missing")?;
/// assert_eq!(older.value(), None);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct TableWriter<'a> {
    /// The filesystem the file is written to.
    vfs: &'a dyn Vfs,
    /// The file in `tmp/`.
    file: Box<dyn WritableFile>,
    /// Where the file is written.
    tmp_path: PathBuf,
    /// Where `finish` renames it.
    path: PathBuf,
    /// How to lay out the file.
    options: TableOptions,
    /// The limits keys, values, and blocks are kept within.
    limits: Limits,
    /// The largest a block's contents may be:
    /// [`Limits::max_decompressed_bytes`], and at most `u32::MAX`, so
    /// restart offsets fit.
    block_cap: usize,
    /// The data block being filled.
    data: BlockBuilder,
    /// The index block: each written data block's last key.
    index: BlockBuilder,
    /// The bloom filter over the user keys.
    filter: FilterBuilder,
    /// The first entry's key.
    smallest: Option<InternalKey>,
    /// The last entry's key.
    last: Option<InternalKey>,
    /// The number of entries.
    entries: u64,
    /// The smallest and largest sequence numbers added.
    sequences: Option<(Sequence, Sequence)>,
    /// The data blocks' contents before compression, summed.
    raw_data_bytes: u64,
    /// The bytes written so far.
    offset: u64,
}

impl<'a> TableWriter<'a> {
    /// Creates `tmp/NNNNNN.sst` in `dir`, and `tmp/` if it is missing, for
    /// SST file `number`.
    ///
    /// # Errors
    ///
    /// [`StorageError::Io`] when `tmp/` can't be created, or a file is
    /// already at the path: a writer never overwrites one.
    pub fn create(
        vfs: &'a dyn Vfs,
        dir: &Path,
        number: u64,
        options: TableOptions,
        limits: &Limits,
    ) -> Result<Self, StorageError> {
        let name = table_name(number);
        let tmp_dir = dir.join(TMP_DIR);
        vfs.create_dir_all(&tmp_dir).map_err(StorageError::Io)?;
        let tmp_path = tmp_dir.join(&name);
        let file = vfs.create_new(&tmp_path).map_err(StorageError::Io)?;
        let block_cap = limits
            .max_decompressed_bytes
            .min(usize::try_from(u32::MAX).unwrap_or(usize::MAX));
        Ok(Self {
            vfs,
            file,
            tmp_path,
            path: dir.join(name),
            options,
            limits: *limits,
            block_cap,
            data: BlockBuilder::new(),
            index: BlockBuilder::new(),
            filter: FilterBuilder::new(),
            smallest: None,
            last: None,
            entries: 0,
            sequences: None,
            raw_data_bytes: 0,
            offset: 0,
        })
    }

    /// Adds a version of `user_key`: a put of `value` at `sequence`, or a
    /// tombstone when `value` is `None`. Its internal key must come after
    /// the last entry's: user keys in order, and each key's versions
    /// newest first.
    ///
    /// # Errors
    ///
    /// Nothing is added when it returns an error:
    ///
    /// - [`StorageError::Limit`] with [`Measure::Key`] when `user_key` is
    ///   longer than [`Limits::max_key_bytes`], with [`Measure::Value`]
    ///   when `value` is longer than [`Limits::max_document_bytes`], and
    ///   with [`Measure::Block`] when a data block holding only this entry
    ///   would be larger than [`Limits::max_decompressed_bytes`].
    /// - [`InvalidInput::KeyNotAfter`] when the key doesn't come after the
    ///   last entry's.
    /// - [`StorageError::Io`] when writing a finished data block fails.
    ///   The writer can't go on after it: drop it.
    pub fn add(
        &mut self,
        user_key: &[u8],
        sequence: Sequence,
        value: Option<&[u8]>,
    ) -> Result<(), StorageError> {
        check_len(Measure::Key, user_key.len(), self.limits.max_key_bytes)?;
        let (kind, value) = match value {
            Some(value) => (ValueKind::Put, value),
            None => (ValueKind::Delete, &[][..]),
        };
        check_len(Measure::Value, value.len(), self.limits.max_document_bytes)?;
        let key = InternalKey::new(user_key, sequence, kind);
        if self.last.as_ref().is_some_and(|last| key <= *last) {
            return Err(StorageError::InvalidInput(InvalidInput::KeyNotAfter));
        }
        let encoded = key.as_bytes();
        check_len(
            Measure::Block,
            BlockBuilder::new().size_with(encoded, value),
            self.block_cap,
        )?;
        if !self.data.is_empty() && self.data.size_with(encoded, value) > self.block_cap {
            self.flush_data()?;
        }
        if self
            .last
            .as_ref()
            .is_none_or(|last| last.user_key() != user_key)
        {
            self.filter.add(user_key);
        }
        self.data.add(encoded, value);
        if self.smallest.is_none() {
            self.smallest = Some(key.clone());
        }
        self.last = Some(key);
        self.entries = self.entries.saturating_add(1);
        self.sequences = Some(match self.sequences {
            Some((low, high)) => (low.min(sequence), high.max(sequence)),
            None => (sequence, sequence),
        });
        if self.data.size() >= self.options.block_bytes {
            self.flush_data()?;
        }
        Ok(())
    }

    /// The number of entries added.
    #[must_use]
    pub const fn entries(&self) -> u64 {
        self.entries
    }

    /// The bytes written so far, a lower bound on the file's final size.
    #[must_use]
    pub const fn written_bytes(&self) -> u64 {
        self.offset
    }

    /// Writes the rest of the file, syncs it, and renames it into the
    /// database directory, syncing the directory.
    ///
    /// # Errors
    ///
    /// - [`InvalidInput::EmptyTable`] when no entry was added; nothing is
    ///   renamed, and the empty file stays in `tmp/`.
    /// - [`StorageError::Limit`] with [`Measure::Block`] when the filter,
    ///   properties, or index block would be larger than
    ///   [`Limits::max_decompressed_bytes`]: too many entries or data
    ///   blocks for one file.
    /// - [`StorageError::Io`] when a write, the sync, or the rename fails.
    ///   The file is then in `tmp/`, or renamed but maybe not durably.
    pub fn finish(mut self) -> Result<TableInfo, StorageError> {
        let (Some(smallest), Some(largest), Some((smallest_sequence, largest_sequence))) =
            (self.smallest.take(), self.last.clone(), self.sequences)
        else {
            return Err(StorageError::InvalidInput(InvalidInput::EmptyTable));
        };
        if !self.data.is_empty() {
            self.flush_data()?;
        }
        let stored_data_bytes = self.offset;
        let filter = self.write_block(&self.filter.finish())?;
        let properties = TableProperties {
            entries: self.entries,
            smallest,
            largest,
            smallest_sequence,
            largest_sequence,
            raw_data_bytes: self.raw_data_bytes,
            stored_data_bytes,
        };
        let properties_handle = self.write_block(&properties.encode())?;
        let mut metaindex = BlockBuilder::new();
        metaindex.add(b"filter", &filter.encode());
        metaindex.add(b"properties", &properties_handle.encode());
        let metaindex = self.write_block(&metaindex.finish())?;
        let index = self.index.finish();
        let index = self.write_block(&index)?;
        self.append(&Footer { metaindex, index }.encode())?;
        let Self {
            vfs,
            mut file,
            tmp_path,
            path,
            offset,
            ..
        } = self;
        file.sync_data().map_err(StorageError::Io)?;
        // Close the file before renaming it: Windows doesn't rename an
        // open file.
        drop(file);
        vfs.rename_durable(&tmp_path, &path)
            .map_err(StorageError::Io)?;
        Ok(TableInfo {
            path,
            file_bytes: offset,
            properties,
        })
    }

    /// Writes the data block being filled, and adds its last key and its
    /// handle to the index.
    fn flush_data(&mut self) -> Result<(), StorageError> {
        let contents = self.data.finish();
        self.raw_data_bytes = self
            .raw_data_bytes
            .saturating_add(u64::try_from(contents.len()).unwrap_or(u64::MAX));
        let handle = self.write_block(&contents)?;
        if let Some(last) = &self.last {
            self.index.add(last.as_bytes(), &handle.encode());
        }
        Ok(())
    }

    /// Writes a block's contents, compressed when SLZ saves at least
    /// 12.5%, then its trailer, and returns its handle.
    fn write_block(&mut self, contents: &[u8]) -> Result<BlockHandle, StorageError> {
        check_len(Measure::Block, contents.len(), self.block_cap)?;
        let compressed = match self.options.compression {
            Compression::Slz => Some(slz::compress(contents))
                .filter(|stream| saves_an_eighth(contents.len(), stream.len())),
            Compression::None => None,
        };
        let (stored, compression) = match &compressed {
            Some(stream) => (stream.as_slice(), Compression::Slz),
            None => (contents, Compression::None),
        };
        let handle = BlockHandle {
            offset: self.offset,
            size: u64::try_from(stored.len()).unwrap_or(u64::MAX),
        };
        let type_byte = compression.to_byte();
        let checksum = crc32c::mask(crc32c::extend(crc32c::crc32c(stored), &[type_byte]));
        let mut trailer = [0; BLOCK_TRAILER_BYTES];
        let [ty, crc @ ..] = &mut trailer;
        *ty = type_byte;
        *crc = checksum.to_le_bytes();
        self.append(stored)?;
        self.append(&trailer)?;
        Ok(handle)
    }

    /// Appends `bytes` to the file.
    fn append(&mut self, bytes: &[u8]) -> Result<(), StorageError> {
        self.file.append(bytes).map_err(StorageError::Io)?;
        self.offset = self
            .offset
            .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        Ok(())
    }
}

impl fmt::Debug for TableWriter<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TableWriter")
            .field("path", &self.path)
            .field("entries", &self.entries)
            .field("written_bytes", &self.offset)
            .finish_non_exhaustive()
    }
}

/// Whether storing `raw` bytes as `stored` bytes saves at least 12.5% of
/// them: `stored ≤ 7/8 × raw`, compared without rounding.
pub(super) fn saves_an_eighth(raw: usize, stored: usize) -> bool {
    let raw = u64::try_from(raw).unwrap_or(u64::MAX);
    let stored = u64::try_from(stored).unwrap_or(u64::MAX);
    // Both sizes are at most `Limits::max_decompressed_bytes`, so neither
    // product saturates in practice; if one did, the block is stored raw.
    match (stored.checked_mul(8), raw.checked_mul(7)) {
        (Some(stored), Some(raw)) => stored <= raw,
        _ => false,
    }
}

/// A [`StorageError::Limit`] when `found` bytes of `what` are over `max`.
fn check_len(what: Measure, found: usize, max: usize) -> Result<(), StorageError> {
    if found > max {
        return Err(StorageError::Limit {
            what,
            max: u64::try_from(max).unwrap_or(u64::MAX),
            found: u64::try_from(found).unwrap_or(u64::MAX),
            location: None,
        });
    }
    Ok(())
}
