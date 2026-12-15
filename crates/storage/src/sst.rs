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

//! Sorted string tables (SSTs): the files that hold versions of keys once
//! they leave the memtable, sorted and never changed after they are
//! written (format version 1).
//!
//! An SST file, `NNNNNN.sst`, is a run of blocks followed by a 52-byte
//! footer, with no gaps:
//!
//! ```text
//! [data block 0] … [data block n]   entries in internal-key order
//! [filter block]                    the bloom filter over the user keys
//! [properties block]                counts, the key and sequence range, sizes
//! [metaindex block]                 "filter" → handle, "properties" → handle
//! [index block]                     each data block's last key → its handle
//! [footer]                          metaindex handle and index handle, each
//!                                   padded with zeros to 20 bytes; format
//!                                   version u32 LE (1); masked CRC-32C of the
//!                                   44 bytes before it, u32 LE; magic "SSST"
//! ```
//!
//! - Every block is stored as its bytes, compressed with SLZ or not, then
//!   a 5-byte trailer: the [`Compression`] type, and the masked CRC-32C of
//!   the stored bytes followed by the type byte, as a `u32` LE. A block is
//!   stored compressed only when SLZ saves at least 12.5% of its bytes.
//! - A [`BlockHandle`] is a varint offset and a varint size: where a
//!   block's stored bytes start, and how many there are, not counting the
//!   trailer.
//! - Data, index, and metaindex blocks hold entries in the [`Block`]
//!   format; the filter block holds a [`BloomFilter`]'s bits, and the
//!   properties block a [`TableProperties`] record.
//!
//! [`TableWriter`] writes a file in `tmp/`, syncs it, and renames it into
//! the database directory, so a version edit can name it only once it is
//! whole and durable. [`Table`] opens one, checking the footer, every
//! block's place in the layout, and the size of every block against
//! [`Limits::max_decompressed_bytes`] before reading it, then reads
//! entries on demand: [`Table::get`] for one key and [`Table::range`] for
//! a range, in either direction. Every block's checksum is checked when it
//! is read, and every block's entries are checked as a whole before any is
//! used, so a damaged file is [`StorageError::Corruption`], never a wrong
//! answer and never a panic (ADR-0016, ADR-0017).
//!
//! [`BloomFilter`]: crate::bloom::BloomFilter
//! [`StorageError::Corruption`]: crate::error::StorageError::Corruption

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

mod block;
mod reader;
#[cfg(test)]
mod tests;
mod writer;

use std::error::Error;
use std::fmt;

use softshell_codec::slz::SlzError;
use softshell_core::bytes::{ByteReader, ByteWriter};
use softshell_core::crc32c;
use softshell_core::error::CoreError;
use softshell_core::limits::Limits;
use softshell_core::varint;

pub use block::{Block, BlockBuilder, BlockCursor, BlockKind, RESTART_INTERVAL};
pub use reader::{Table, TableEntry, TableIter};
pub(crate) use writer::TMP_DIR;
pub use writer::{TableInfo, TableWriter};

use crate::error::{CorruptionDetail, Format, Measure};
use crate::key::{InternalKey, Sequence};

/// The magic bytes that end an SST file's footer.
pub const MAGIC: [u8; 4] = *b"SSST";

/// The format version this build writes, and the only one it reads.
pub const VERSION: u32 = 1;

/// The size of the footer that ends every SST file.
pub const FOOTER_BYTES: usize = 52;

/// The size of the trailer after every block: the compression type and a
/// masked CRC-32C.
pub const BLOCK_TRAILER_BYTES: usize = 5;

/// The bytes each of the footer's two handles takes, padded with zeros.
const FOOTER_HANDLE_BYTES: usize = 20;

/// [`BLOCK_TRAILER_BYTES`] as the `u64` that offsets in a file use.
const TRAILER_LEN: u64 = BLOCK_TRAILER_BYTES as u64;

/// [`FOOTER_BYTES`] as the `u64` that offsets in a file use.
const FOOTER_LEN: u64 = FOOTER_BYTES as u64;

/// The file name of SST file `number`: the number in at least six decimal
/// digits, then `.sst`, such as `000012.sst`.
#[must_use]
pub fn table_name(number: u64) -> String {
    format!("{number:06}.sst")
}

/// How a block's stored bytes hold its contents: the first byte of its
/// trailer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Compression {
    /// The stored bytes are the contents.
    None = 0,
    /// The stored bytes are an SLZ stream of the contents
    /// ([`softshell_codec::slz`]). Writers use it only where it saves at
    /// least 12.5%.
    #[default]
    Slz = 1,
}

impl Compression {
    /// The byte that stores this type.
    #[must_use]
    pub const fn to_byte(self) -> u8 {
        self as u8
    }

    /// The type that `byte` stores, or `None` for any byte but 0 and 1.
    #[must_use]
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::None),
            1 => Some(Self::Slz),
            _ => None,
        }
    }
}

/// How [`TableWriter`] lays out a file. The format doesn't record these: a
/// reader reads any block size and either compression type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct TableOptions {
    /// The size at which a data block is closed: after the entry that
    /// brings its contents, before compression, to this size or more.
    /// Default 4 KiB. A data block ends early instead of growing past
    /// [`Limits::max_decompressed_bytes`].
    pub block_bytes: usize,
    /// The compression to try on each block. Default
    /// [`Compression::Slz`].
    pub compression: Compression,
}

impl Default for TableOptions {
    fn default() -> Self {
        Self {
            block_bytes: 4096,
            compression: Compression::Slz,
        }
    }
}

/// Where a block is in its file: its stored bytes' offset and size, not
/// counting the 5-byte trailer after them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct BlockHandle {
    /// The offset of the block's first stored byte.
    pub offset: u64,
    /// The number of stored bytes, before the trailer.
    pub size: u64,
}

impl BlockHandle {
    /// The most bytes a handle's encoding takes: two 10-byte varints.
    pub const MAX_ENCODED_BYTES: usize = 20;

    /// Appends the handle: the offset, then the size, each a varint.
    pub fn encode_to(&self, out: &mut ByteWriter) {
        varint::write_u64(out, self.offset);
        varint::write_u64(out, self.size);
    }

    /// The handle's encoding.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = ByteWriter::new();
        self.encode_to(&mut out);
        out.into_vec()
    }

    /// Reads a handle: the offset, then the size.
    ///
    /// # Errors
    ///
    /// The [`CoreError`] of a varint that is cut short or isn't canonical.
    pub fn decode(r: &mut ByteReader<'_>) -> Result<Self, CoreError> {
        let offset = varint::read_u64(r)?;
        let size = varint::read_u64(r)?;
        Ok(Self { offset, size })
    }

    /// Where the block's trailer ends: its offset, plus its size, plus the
    /// 5-byte trailer. `None` when that passes `u64::MAX`.
    #[must_use]
    pub const fn end(&self) -> Option<u64> {
        match self.offset.checked_add(self.size) {
            Some(end) => end.checked_add(TRAILER_LEN),
            None => None,
        }
    }
}

/// The footer that ends every SST file: the handles of its metaindex and
/// index blocks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Footer {
    /// The metaindex block, which names the filter and properties blocks.
    pub metaindex: BlockHandle,
    /// The index block, which names every data block.
    pub index: BlockHandle,
}

impl Footer {
    /// The footer's 52 bytes.
    #[must_use]
    pub fn encode(&self) -> [u8; FOOTER_BYTES] {
        let mut fields = ByteWriter::new();
        for handle in [self.metaindex, self.index] {
            let encoded = handle.encode();
            fields.write_bytes(&encoded);
            // Two varints take at most 20 bytes, so the padding never goes
            // negative.
            for _ in encoded.len()..FOOTER_HANDLE_BYTES {
                fields.write_u8(0);
            }
        }
        fields.write_u32_le(VERSION);
        let checksum = crc32c::mask(crc32c::crc32c(fields.as_slice()));
        fields.write_u32_le(checksum);
        fields.write_bytes(&MAGIC);
        let mut footer = [0; FOOTER_BYTES];
        for (slot, byte) in footer.iter_mut().zip(fields.as_slice()) {
            *slot = *byte;
        }
        footer
    }

    /// Reads a footer from its 52 bytes, checking the magic, then the
    /// version, then the checksum, then the handles. A footer of a later
    /// version that keeps the magic and the version where they are reports
    /// its version, whatever else it changed.
    ///
    /// # Errors
    ///
    /// - [`SstError::MalformedFooter`] with [`CoreError::UnexpectedEnd`] or
    ///   [`CoreError::TrailingBytes`] when `bytes` isn't 52 bytes long.
    /// - [`CorruptionDetail::BadMagic`] when it doesn't end with
    ///   [`MAGIC`].
    /// - [`CorruptionDetail::UnsupportedVersion`] when the version isn't
    ///   [`VERSION`].
    /// - [`SstError::FooterChecksum`] when the checksum doesn't match.
    /// - [`SstError::MalformedFooter`] when a handle's varint is cut short
    ///   or isn't canonical, or a byte of the padding after it isn't zero,
    ///   which is [`CoreError::TrailingBytes`] at that byte.
    ///
    /// Offsets in a [`CoreError`] count from the footer's first byte.
    pub fn decode(bytes: &[u8]) -> Result<Self, CorruptionDetail> {
        let malformed = |error| CorruptionDetail::Sst(SstError::MalformedFooter(error));
        let mut r = ByteReader::new(bytes);
        let mut footer = r.sub_reader(FOOTER_BYTES).map_err(malformed)?;
        r.finish().map_err(malformed)?;
        let mut tail = footer.split_tail(12).map_err(malformed)?;
        let version = tail.read_u32_le().map_err(malformed)?;
        let checksum = tail.read_u32_le().map_err(malformed)?;
        let magic: [u8; 4] = tail.read_array().map_err(malformed)?;
        if magic != MAGIC {
            return Err(CorruptionDetail::BadMagic {
                format: Format::Sst,
            });
        }
        if version != VERSION {
            return Err(CorruptionDetail::UnsupportedVersion {
                format: Format::Sst,
                found: version,
            });
        }
        let covered = bytes.get(..FOOTER_BYTES.saturating_sub(8)).unwrap_or(bytes);
        if crc32c::mask(crc32c::crc32c(covered)) != checksum {
            return Err(CorruptionDetail::Sst(SstError::FooterChecksum));
        }
        let metaindex = footer_handle(&mut footer).map_err(malformed)?;
        let index = footer_handle(&mut footer).map_err(malformed)?;
        Ok(Self { metaindex, index })
    }
}

/// Reads one of the footer's handles and the zeros that pad it to
/// 20 bytes.
fn footer_handle(footer: &mut ByteReader<'_>) -> Result<BlockHandle, CoreError> {
    let mut field = footer.sub_reader(FOOTER_HANDLE_BYTES)?;
    let handle = BlockHandle::decode(&mut field)?;
    while field.remaining() > 0 {
        let offset = field.offset();
        if field.read_u8()? != 0 {
            return Err(CoreError::TrailingBytes {
                offset,
                count: u64::try_from(field.remaining())
                    .unwrap_or(u64::MAX)
                    .saturating_add(1),
            });
        }
    }
    Ok(handle)
}

/// What an SST file records about itself in its properties block.
///
/// The block holds, in this order: the entry count, the smallest and the
/// largest sequence number, the data blocks' raw and stored sizes, each a
/// varint, then the smallest and the largest internal key, each a varint
/// length and the key's bytes.
///
/// [`Table::open`] checks the properties against themselves and against
/// what it reads without visiting the data blocks: the largest key is the
/// index's last, the stored size is where the filter block starts, and
/// there are at least as many entries as data blocks.
#[derive(Clone, PartialEq, Eq)]
pub struct TableProperties {
    /// The number of entries: versions of keys, tombstones included.
    pub entries: u64,
    /// The first entry's key.
    pub smallest: InternalKey,
    /// The last entry's key.
    pub largest: InternalKey,
    /// The smallest sequence number of any entry.
    pub smallest_sequence: Sequence,
    /// The largest sequence number of any entry.
    pub largest_sequence: Sequence,
    /// The data blocks' contents before compression, summed.
    pub raw_data_bytes: u64,
    /// The bytes the data blocks take in the file, trailers included:
    /// where the filter block starts.
    pub stored_data_bytes: u64,
}

impl TableProperties {
    /// The properties block's contents.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = ByteWriter::new();
        varint::write_u64(&mut out, self.entries);
        varint::write_u64(&mut out, self.smallest_sequence.get());
        varint::write_u64(&mut out, self.largest_sequence.get());
        varint::write_u64(&mut out, self.raw_data_bytes);
        varint::write_u64(&mut out, self.stored_data_bytes);
        for key in [&self.smallest, &self.largest] {
            varint::write_len(&mut out, key.as_bytes().len());
            out.write_bytes(key.as_bytes());
        }
        out.into_vec()
    }

    /// Reads a properties block's contents, and checks that they agree
    /// with themselves.
    ///
    /// # Errors
    ///
    /// - [`SstError::Malformed`] when a field is cut short or isn't a
    ///   canonical varint, or bytes follow the largest key.
    /// - [`SstError::TooLarge`] when a key's user key is longer than
    ///   `limits.max_key_bytes`.
    /// - [`SstError::NotInternalKey`] when a key isn't an internal key.
    /// - [`SstError::BadProperties`] when a sequence number is past
    ///   [`Sequence::MAX`], there are no entries, the smallest key is
    ///   after the largest, the smallest sequence number is after the
    ///   largest, or either key's sequence number is outside that range.
    pub fn decode(contents: &[u8], limits: &Limits) -> Result<Self, SstError> {
        let part = Part::Properties;
        let malformed = |error| SstError::Malformed { part, error };
        let mut r = ByteReader::new(contents);
        let mut fields = [0_u64; 5];
        for field in &mut fields {
            *field = varint::read_u64(&mut r).map_err(malformed)?;
        }
        let [
            entries,
            smallest_sequence,
            largest_sequence,
            raw_data_bytes,
            stored_data_bytes,
        ] = fields;
        let smallest = properties_key(&mut r, limits)?;
        let largest = properties_key(&mut r, limits)?;
        r.finish().map_err(malformed)?;
        let (Some(smallest_sequence), Some(largest_sequence)) = (
            Sequence::new(smallest_sequence),
            Sequence::new(largest_sequence),
        ) else {
            return Err(SstError::BadProperties);
        };
        let range = smallest_sequence..=largest_sequence;
        if entries == 0
            || smallest > largest
            || !range.contains(&smallest.sequence())
            || !range.contains(&largest.sequence())
        {
            return Err(SstError::BadProperties);
        }
        Ok(Self {
            entries,
            smallest,
            largest,
            smallest_sequence,
            largest_sequence,
            raw_data_bytes,
            stored_data_bytes,
        })
    }
}

/// Reads one of the properties block's keys.
fn properties_key(r: &mut ByteReader<'_>, limits: &Limits) -> Result<InternalKey, SstError> {
    let part = Part::Properties;
    let offset = r.offset();
    let len =
        varint::read_len(r, usize::MAX).map_err(|error| SstError::Malformed { part, error })?;
    check_key_len(part, offset, len, true, limits)?;
    let bytes = r
        .read_bytes(len)
        .map_err(|error| SstError::Malformed { part, error })?;
    InternalKey::decode(bytes).ok_or(SstError::NotInternalKey { part, offset })
}

/// Checks a key of `len` bytes, read at `offset` in `part`, against
/// `limits.max_key_bytes`: the user key's length when it is an internal
/// key, and the whole key's otherwise.
fn check_key_len(
    part: Part,
    offset: u64,
    len: usize,
    internal: bool,
    limits: &Limits,
) -> Result<(), SstError> {
    let user_key = if internal {
        len.saturating_sub(crate::key::TRAILER_BYTES)
    } else {
        len
    };
    if user_key > limits.max_key_bytes {
        return Err(SstError::TooLarge {
            part,
            what: Measure::Key,
            max: u64::try_from(limits.max_key_bytes).unwrap_or(u64::MAX),
            found: u64::try_from(user_key).unwrap_or(u64::MAX),
            offset,
        });
    }
    Ok(())
}

impl fmt::Debug for TableProperties {
    /// Shows counts, sizes, and sequence numbers, and no byte of a key, so
    /// it is safe to log.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TableProperties")
            .field("entries", &self.entries)
            .field("smallest_sequence", &self.smallest_sequence)
            .field("largest_sequence", &self.largest_sequence)
            .field("raw_data_bytes", &self.raw_data_bytes)
            .field("stored_data_bytes", &self.stored_data_bytes)
            .finish_non_exhaustive()
    }
}

/// A part of an SST file, which an [`SstError`] names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Part {
    /// The 52-byte footer.
    Footer,
    /// A data block.
    Data,
    /// The index block.
    Index,
    /// The metaindex block.
    Metaindex,
    /// The filter block.
    Filter,
    /// The properties block.
    Properties,
}

impl fmt::Display for Part {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Footer => "footer",
            Self::Data => "data block",
            Self::Index => "index block",
            Self::Metaindex => "metaindex block",
            Self::Filter => "filter block",
            Self::Properties => "properties block",
        })
    }
}

/// What is wrong with a part of an SST file, in a
/// [`CorruptionDetail::Sst`].
///
/// The [`StorageError::Corruption`](crate::error::StorageError::Corruption)
/// that holds it gives the file and the offset of the part: the footer's
/// first byte, or the block's. An offset inside an `SstError`, or inside
/// its [`CoreError`], counts from the start of the footer, or of the
/// block's contents after decompression.
///
/// Its `Display` shows no byte of a key or a value, so it is safe to log.
/// New variants may be added in any release.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SstError {
    /// The footer isn't 52 bytes, a handle in it is cut short or isn't a
    /// canonical varint, or the padding after a handle isn't zeros. The
    /// file is shorter than a footer when the error's offset is 0.
    MalformedFooter(CoreError),
    /// The footer's checksum doesn't match its first 44 bytes.
    FooterChecksum,
    /// A block's checksum doesn't match its stored bytes and its
    /// compression type.
    BlockChecksum {
        /// Which block.
        part: Part,
        /// Where it is.
        handle: BlockHandle,
    },
    /// A block's trailer gives a compression type this build doesn't read.
    UnknownCompression {
        /// Which block.
        part: Part,
        /// The type byte.
        found: u8,
    },
    /// A compressed block's SLZ stream doesn't decompress. Never
    /// [`SlzErrorKind::TooLarge`](softshell_codec::slz::SlzErrorKind::TooLarge),
    /// which is a [`StorageError::Limit`](crate::error::StorageError::Limit).
    Compression {
        /// Which block.
        part: Part,
        /// Why the stream was rejected.
        error: SlzError,
    },
    /// A block's contents don't decode: a field is cut short, a varint
    /// isn't canonical, or bytes are left over. Also an empty filter block,
    /// and a handle in the index or metaindex block that doesn't decode.
    Malformed {
        /// Which part.
        part: Part,
        /// What went wrong, and where.
        error: CoreError,
    },
    /// A block's restart offsets aren't exactly the offsets of its entries
    /// 0, 16, 32, and so on: there are none, too few, too many, or one
    /// points elsewhere.
    BadRestarts {
        /// Which block.
        part: Part,
    },
    /// An entry's shared prefix length isn't the one the format requires:
    /// 0 at a restart point, and elsewhere the length of the longest prefix
    /// it shares with the key before it.
    BadPrefix {
        /// Which block.
        part: Part,
        /// The entry's offset in the block.
        offset: u64,
    },
    /// An entry's key doesn't come after the key before it, in the block's
    /// order: internal-key order in data and index blocks, and bytewise in
    /// the metaindex.
    OutOfOrder {
        /// Which block.
        part: Part,
        /// The entry's offset in the block.
        offset: u64,
    },
    /// A key in a data or index block, or in the properties, isn't an
    /// internal key: it is shorter than 8 bytes, or its kind is unknown.
    NotInternalKey {
        /// Which part.
        part: Part,
        /// Where the key's entry or field starts.
        offset: u64,
    },
    /// A tombstone in a data block holds a value. A tombstone's value is
    /// always empty.
    TombstoneWithValue {
        /// The entry's offset in the block.
        offset: u64,
    },
    /// A key or value is longer than the reader's [`Limits`] allow. It is
    /// reported as a [`StorageError::Limit`](crate::error::StorageError::Limit),
    /// never as corruption.
    TooLarge {
        /// Which part.
        part: Part,
        /// What was measured: [`Measure::Key`], the user key's length, or
        /// [`Measure::Value`].
        what: Measure,
        /// The limit.
        max: u64,
        /// The size found.
        found: u64,
        /// Where its entry or field starts, in the part.
        offset: u64,
    },
    /// A block, with its trailer, reaches past `end`: where the footer
    /// starts, or the block after it in the layout.
    OutOfBounds {
        /// Which block.
        part: Part,
        /// Its handle.
        handle: BlockHandle,
        /// The offset it must end by.
        end: u64,
    },
    /// A block isn't where the file's layout puts it: the blocks follow
    /// one another from offset 0 to the footer, with no gap and no
    /// overlap.
    Misplaced {
        /// Which block.
        part: Part,
        /// Its handle.
        handle: BlockHandle,
        /// The offset where it must start.
        expected: u64,
    },
    /// A data block's keys don't fit its index entry: its last key isn't
    /// the entry's key, or its first key doesn't come after the entry
    /// before.
    IndexMismatch,
    /// The metaindex block doesn't hold exactly the two entries `filter`
    /// and `properties`.
    BadMetaindex,
    /// The properties disagree with themselves or with the rest of the
    /// file, as [`TableProperties`] says, or, as
    /// [`Storage::check`](crate::db::Storage::check) finds, with the data
    /// blocks: their entry count, smallest or largest key, sequence range,
    /// or size before compression.
    BadProperties,
    /// The bloom filter rejects user keys that the data blocks hold, so a
    /// lookup of any of them would skip the file and miss its versions.
    /// Only [`Storage::check`](crate::db::Storage::check), which reads
    /// every block, finds it.
    FilterMissesKeys {
        /// How many user keys the filter rejects.
        keys: u64,
    },
}

impl SstError {
    /// Whether the error is [`SstError::TooLarge`], a size over the
    /// reader's limits rather than damage.
    #[must_use]
    pub const fn is_limit(&self) -> bool {
        matches!(self, Self::TooLarge { .. })
    }
}

impl fmt::Display for SstError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedFooter(_) => {
                f.write_str("the footer is malformed, at an offset within it")
            }
            Self::FooterChecksum => f.write_str("the footer's checksum doesn't match its bytes"),
            Self::BlockChecksum { part, handle } => write!(
                f,
                "the checksum of the {part} of {} bytes at offset {} doesn't match its bytes and compression type",
                handle.size, handle.offset
            ),
            Self::UnknownCompression { part, found } => write!(
                f,
                "the {part} has compression type {found}; this build reads 0, none, and 1, SLZ"
            ),
            Self::Compression { part, .. } => {
                write!(f, "the {part}'s SLZ stream doesn't decompress")
            }
            Self::Malformed { part, .. } => write!(
                f,
                "the {part} is malformed, at an offset within its decompressed bytes"
            ),
            Self::BadRestarts { part } => write!(
                f,
                "the {part}'s restart offsets aren't the offsets of every 16th entry"
            ),
            Self::BadPrefix { part, offset } => write!(
                f,
                "the entry at offset {offset} of the {part} gives the wrong shared prefix length"
            ),
            Self::OutOfOrder { part, offset } => write!(
                f,
                "the key of the entry at offset {offset} of the {part} doesn't come after the key before it"
            ),
            Self::NotInternalKey { part, offset } => write!(
                f,
                "the key at offset {offset} of the {part} isn't an internal key"
            ),
            Self::TombstoneWithValue { offset } => write!(
                f,
                "the tombstone at offset {offset} of the data block holds a value"
            ),
            Self::TooLarge {
                part,
                what,
                max,
                found,
                offset,
            } => write!(
                f,
                "a {what} of {found} bytes at offset {offset} of the {part} is over the limit of {max} bytes"
            ),
            Self::OutOfBounds { part, handle, end } => write!(
                f,
                "the {part} at offset {} of {} bytes, with its trailer, reaches past offset {end}",
                handle.offset, handle.size
            ),
            Self::Misplaced {
                part,
                handle,
                expected,
            } => write!(
                f,
                "the {part} at offset {} isn't where the file's layout puts it, at offset {expected}",
                handle.offset
            ),
            Self::IndexMismatch => f.write_str(
                "a data block's keys don't fit between its index entry and the one before it",
            ),
            Self::BadMetaindex => f.write_str(
                "the metaindex block doesn't hold exactly the entries `filter` and `properties`",
            ),
            Self::BadProperties => f.write_str(
                "the properties block disagrees with itself or with the rest of the file",
            ),
            Self::FilterMissesKeys { keys } => write!(
                f,
                "the bloom filter rejects {keys} user keys that the data blocks hold"
            ),
        }
    }
}

impl Error for SstError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::MalformedFooter(error) | Self::Malformed { error, .. } => Some(error),
            Self::Compression { error, .. } => Some(error),
            Self::FooterChecksum
            | Self::BlockChecksum { .. }
            | Self::UnknownCompression { .. }
            | Self::BadRestarts { .. }
            | Self::BadPrefix { .. }
            | Self::OutOfOrder { .. }
            | Self::NotInternalKey { .. }
            | Self::TombstoneWithValue { .. }
            | Self::TooLarge { .. }
            | Self::OutOfBounds { .. }
            | Self::Misplaced { .. }
            | Self::IndexMismatch
            | Self::BadMetaindex
            | Self::BadProperties
            | Self::FilterMissesKeys { .. } => None,
        }
    }
}
