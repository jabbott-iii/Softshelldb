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

//! Record framing for the write-ahead log (WAL) and the manifest (format
//! version 1).
//!
//! A framed file holds a sequence of records, each a byte string of at
//! most [`MAX_RECORD_BYTES`], written in blocks of [`BLOCK_BYTES`]. The
//! design follows LevelDB's log format, so a torn write (a write cut short
//! by a crash) damages only the records it touched. A record is one or
//! more fragments, and no fragment crosses the end of a block:
//!
//! ```text
//! masked CRC-32C (u32 LE) | payload length (u16 LE) | type (u8) | payload
//! ```
//!
//! - The checksum covers the type byte and then the payload. It is stored
//!   masked ([`softshell_core::crc32c::mask`]), because the CRC of bytes
//!   that contain CRCs is weak.
//! - A record that fits in the rest of its block is one `FULL` fragment,
//!   of type 1. A longer one is a `FIRST` fragment (type 2) that fills the
//!   rest of the block, a `MIDDLE` fragment (type 3) for each whole block
//!   after it, and a `LAST` fragment (type 4) that holds the rest, at
//!   least one byte. Types 0 and 5–255 are unknown.
//! - When a block has fewer than [`HEADER_BYTES`] left, too few for a
//!   header, those bytes are zeros and the next fragment starts the next
//!   block. [`Writer`] writes them in the same call as that fragment, so a
//!   file that was written whole never ends with them.
//!
//! **Torn tails.** [`Reader`] returns a file's records in order and stops
//! at the first damage it finds. A crash can cut short only the writes
//! that came last, so damage of a kind a cut-short write leaves, in the
//! last block of the last file, is a [`FramingErrorKind::TornTail`]: that
//! record was never synced, and the caller drops it. Anything else is
//! [`FramingErrorKind::Corruption`]. The caller says which file is the
//! last with [`FilePosition`].
//!
//! **One framed file for each sequence of records.** [`Writer`] makes no
//! choices: each fragment is as long as its block allows. The reader
//! accepts only what the writer writes, so the records it reads, framed
//! again from the start of a file, are the same bytes.
//!
//! ```
//! use softshell_codec::framing::{Damage, FilePosition, FramingErrorKind, Reader, Writer};
//!
//! let mut writer = Writer::new();
//! let mut file = Vec::new();
//! writer.append(b"first edit", &mut file)?;
//! // Longer than the rest of the block: a FIRST and a LAST fragment.
//! writer.append(&[7; 40_000], &mut file)?;
//! assert_eq!(writer.offset(), 40_031);
//! assert_eq!(file.len(), 40_031);
//!
//! let records = Reader::new(&file, FilePosition::Last).collect::<Result<Vec<_>, _>>()?;
//! assert_eq!(records.len(), 2);
//! assert_eq!(records[0].as_ref(), b"first edit");
//! assert_eq!(records[1].as_ref(), [7; 40_000]);
//!
//! // A crash cut the second write short. In the last file, that is a
//! // torn tail, and the reader says where the whole records end.
//! let mut reader = Reader::new(&file[..30_000], FilePosition::Last);
//! assert_eq!(reader.next().transpose()?.as_deref(), Some(&b"first edit"[..]));
//! let err = reader.next().and_then(Result::err).ok_or("no error")?;
//! assert_eq!(err.kind(), &FramingErrorKind::TornTail(Damage::CutOff));
//! assert_eq!(err.offset(), 17);
//! assert_eq!(reader.offset(), 17);
//! assert_eq!(
//!     err.to_string(),
//!     "framed file at offset 17: torn tail: the file ends partway through a record",
//! );
//!
//! // In an earlier file, the same damage is corruption.
//! let mut reader = Reader::new(&file[..30_000], FilePosition::Earlier);
//! let err = reader.nth(1).and_then(Result::err).ok_or("no error")?;
//! assert_eq!(err.kind(), &FramingErrorKind::Corruption(Damage::CutOff));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

mod read;
#[cfg(test)]
mod tests;
mod write;

use std::borrow::Cow;
use std::error::Error;
use std::fmt;
use std::iter::FusedIterator;

use softshell_core::crc32c;

/// The size of a block: 32 KiB. A fragment never crosses the end of one.
pub const BLOCK_BYTES: usize = 32 * 1024;

/// The size of a fragment's header: the checksum, the payload length, and
/// the type.
pub const HEADER_BYTES: usize = 7;

/// The largest record: 64 MiB. Larger records can't be written, so the
/// reader rejects a record whose fragments hold more.
pub const MAX_RECORD_BYTES: usize = 64 * 1024 * 1024;

/// The type of a record's only fragment.
const FULL: u8 = 1;
/// The type of the first fragment of a record that has more than one.
const FIRST: u8 = 2;
/// The type of a fragment between a record's first and last.
const MIDDLE: u8 = 3;
/// The type of a record's last fragment, when it has more than one.
const LAST: u8 = 4;

/// The masked CRC-32C of a fragment's type and then its payload, as its
/// header stores it.
fn checksum(kind: u8, payload: &[u8]) -> u32 {
    crc32c::mask(crc32c::extend(crc32c::crc32c(&[kind]), payload))
}

/// Frames records into the bytes of one file, from its start.
///
/// The writer remembers how far into the file it is, so it knows where
/// each block ends. Use one writer per file, and write every byte it
/// appends to the file, in order.
///
/// ```
/// use softshell_codec::framing::Writer;
///
/// let mut writer = Writer::new();
/// let mut buffer = Vec::new();
/// writer.append(b"edit", &mut buffer)?;
/// // A masked checksum, the length 4, the type FULL, and the payload.
/// assert_eq!(buffer[4..], [4, 0, 1, b'e', b'd', b'i', b't']);
/// assert_eq!(writer.offset(), 11);
/// # Ok::<(), softshell_codec::framing::RecordTooLarge>(())
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Writer {
    /// The file offset of the next byte to append.
    offset: usize,
}

impl Writer {
    /// A writer for a new file, at offset 0.
    #[must_use]
    pub const fn new() -> Self {
        Self { offset: 0 }
    }

    /// The file offset of the next byte to append: the length of the file
    /// once every byte appended so far is written.
    #[must_use]
    pub fn offset(&self) -> u64 {
        u64::try_from(self.offset).unwrap_or(u64::MAX)
    }

    /// Appends `record`, framed, to `out`: the zeros that end the current
    /// block if it has no room for a header, then its fragments.
    ///
    /// A record takes [`HEADER_BYTES`] more than its length for each
    /// block it touches, plus up to six bytes of padding before it.
    ///
    /// # Errors
    ///
    /// [`RecordTooLarge`] when `record` is longer than
    /// [`MAX_RECORD_BYTES`]. Nothing is appended then, and the writer's
    /// offset doesn't change.
    pub fn append(&mut self, record: &[u8], out: &mut Vec<u8>) -> Result<(), RecordTooLarge> {
        write::append(self, record, out)
    }
}

/// Where a file stands among the files of one log, which decides whether
/// damage at its end is a torn tail.
///
/// A WAL is a sequence of segment files, and only the newest, the last,
/// was being written when a crash could have cut a write short. A
/// manifest is one file, so it is the last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FilePosition {
    /// The newest file, the one written last.
    Last,
    /// A file that a newer one follows, so it was complete before the
    /// newer one began.
    Earlier,
}

/// Reads the records of one framed file in order.
///
/// Each item is a record: borrowed from the file when it is one `FULL`
/// fragment, and joined into a new vector when it has more. The first
/// damage the reader finds is its last item, a [`FramingError`]; after it,
/// or after the last record, it returns `None`.
///
/// The reader allocates nothing for a record of one fragment, and for a
/// longer one, no more than the bytes of its fragments, at most
/// [`MAX_RECORD_BYTES`].
#[derive(Clone, Debug)]
pub struct Reader<'a> {
    /// The whole file.
    file: &'a [u8],
    /// Whether the file is the last of its log.
    position: FilePosition,
    /// Where the next record starts: just past the last one returned.
    offset: usize,
    /// Whether the reader has returned its last item.
    done: bool,
}

impl<'a> Reader<'a> {
    /// A reader for `file`, the whole contents of a framed file, at
    /// `position` among its log's files.
    #[must_use]
    pub const fn new(file: &'a [u8], position: FilePosition) -> Self {
        Self {
            file,
            position,
            offset: 0,
            done: false,
        }
    }

    /// The file offset where the next record starts: just past the last
    /// record returned, or 0 before the first.
    ///
    /// After an error, the file's first `offset()` bytes hold exactly the
    /// records returned, as [`Writer`] frames them, so the caller can
    /// report how many bytes a torn tail dropped.
    #[must_use]
    pub fn offset(&self) -> u64 {
        u64::try_from(self.offset).unwrap_or(u64::MAX)
    }
}

impl<'a> Iterator for Reader<'a> {
    type Item = Result<Cow<'a, [u8]>, FramingError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match read::next_record(self) {
            Ok(Some(record)) => Some(Ok(record)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(err) => {
                self.done = true;
                Some(Err(err))
            }
        }
    }
}

impl FusedIterator for Reader<'_> {}

/// A record too long for [`Writer::append`], which frames records of at
/// most [`MAX_RECORD_BYTES`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordTooLarge {
    found: usize,
}

impl RecordTooLarge {
    /// The record's length.
    #[must_use]
    pub const fn found(&self) -> usize {
        self.found
    }
}

impl fmt::Display for RecordTooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "a record of {} bytes is over the limit of {MAX_RECORD_BYTES} bytes",
            self.found
        )
    }
}

impl Error for RecordTooLarge {}

/// Why a framed file stopped reading, and where.
///
/// Its `Display` names the offset, the class, and the damage, and never
/// shows a byte of a payload, only a header's length or type for the
/// damage that names one, so it is safe to log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FramingError {
    kind: FramingErrorKind,
    offset: u64,
}

impl FramingError {
    /// Whether the damage is a torn tail or corruption, and what it is.
    #[must_use]
    pub const fn kind(&self) -> &FramingErrorKind {
        &self.kind
    }

    /// The file offset where the damage was found: the start of the
    /// fragment, or of the block's padding, that is damaged or cut off.
    /// When the file ends where the next fragment of an unfinished record
    /// was due, it is the file's length.
    #[must_use]
    pub const fn offset(&self) -> u64 {
        self.offset
    }
}

impl fmt::Display for FramingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "framed file at offset {}: {}", self.offset, self.kind)
    }
}

impl Error for FramingError {}

/// Whether damage to a framed file is a torn tail, which a crash leaves
/// and recovery drops, or corruption, which it must not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FramingErrorKind {
    /// Damage a write cut short by a crash leaves, in the last block of
    /// the last file: [`Damage::CutOff`], [`Damage::BadChecksum`],
    /// [`Damage::PastBlock`], or [`Damage::NonZeroPadding`]. The record it
    /// starts in was never synced, so no record after it was either.
    TornTail(Damage),
    /// Any damage in a file that isn't the last, or before the last block
    /// of the last file, and every kind of damage a cut-short write can't
    /// leave, wherever it is.
    Corruption(Damage),
}

impl FramingErrorKind {
    /// What the damage is, whichever its class.
    #[must_use]
    pub const fn damage(&self) -> &Damage {
        match self {
            Self::TornTail(damage) | Self::Corruption(damage) => damage,
        }
    }
}

impl fmt::Display for FramingErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TornTail(damage) => write!(f, "torn tail: {damage}"),
            Self::Corruption(damage) => write!(f, "corruption: {damage}"),
        }
    }
}

/// What is wrong with a framed file where it stopped reading.
///
/// The first four kinds are what a write cut short by a crash leaves; the
/// rest mean the bytes aren't what any writer of version 1 writes.
///
/// New variants may be added in any release.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Damage {
    /// The file ends partway through a record: inside a fragment, inside a
    /// block's padding or right after it, or where the next fragment of an
    /// unfinished record was due.
    CutOff,
    /// A fragment's stored checksum doesn't match its type and payload.
    BadChecksum,
    /// A header's payload length runs past the end of its block, where no
    /// fragment can reach.
    PastBlock {
        /// The payload length the header gives.
        length: u16,
    },
    /// The bytes at the end of a block, too few for a header, aren't all
    /// zeros.
    NonZeroPadding,
    /// A fragment whose checksum matches has a type other than `FULL` (1),
    /// `FIRST` (2), `MIDDLE` (3), or `LAST` (4).
    UnknownType {
        /// The type byte.
        found: u8,
    },
    /// A `MIDDLE` or `LAST` fragment with no record unfinished, or a
    /// `FULL` or `FIRST` fragment before an unfinished record's `LAST`.
    OutOfOrder {
        /// The fragment's type: 1–4.
        found: u8,
    },
    /// A `FIRST` or `MIDDLE` fragment that ends before its block does; the
    /// writer fills the block with it.
    ShortFragment,
    /// A `LAST` fragment with no payload; the writer ends such a record
    /// with the fragment before.
    EmptyLast,
    /// A record's fragments hold more than [`MAX_RECORD_BYTES`].
    TooLarge {
        /// The bytes of the record's fragments up to the one that passes
        /// the limit, that one included.
        found: usize,
    },
}

impl fmt::Display for Damage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CutOff => f.write_str("the file ends partway through a record"),
            Self::BadChecksum => {
                f.write_str("the checksum doesn't match the fragment's type and payload")
            }
            Self::PastBlock { length } => write!(
                f,
                "a payload length of {length} runs past the end of the block"
            ),
            Self::NonZeroPadding => f.write_str("the padding at the end of the block isn't zeros"),
            Self::UnknownType { found } => write!(f, "a fragment of unknown type {found}"),
            Self::OutOfOrder { found } => match *found {
                FULL => f.write_str("a FULL fragment before the unfinished record's LAST"),
                FIRST => f.write_str("a FIRST fragment before the unfinished record's LAST"),
                MIDDLE => f.write_str("a MIDDLE fragment with no record unfinished"),
                LAST => f.write_str("a LAST fragment with no record unfinished"),
                other => write!(f, "a fragment of type {other} out of order"),
            },
            Self::ShortFragment => {
                f.write_str("a FIRST or MIDDLE fragment ends before its block does")
            }
            Self::EmptyLast => f.write_str("a LAST fragment holds no bytes"),
            Self::TooLarge { found } => write!(
                f,
                "a record's fragments hold {found} bytes, over the limit of {MAX_RECORD_BYTES}"
            ),
        }
    }
}
