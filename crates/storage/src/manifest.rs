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

//! The manifest, `CURRENT`, and `IDENTITY`: the files that say which SST
//! files are live and which database a directory holds (format version 1
//! of each).
//!
//! The manifest, `MANIFEST-NNNNNN`, is a log of [`VersionEdit`]s, framed
//! like the WAL ([`softshell_codec::framing`]). Its first record is a
//! header, and replaying its edits in order, each with
//! [`VersionSet::apply`], rebuilds the live version:
//!
//! ```text
//! manifest := header_record edit_record+
//! header   := magic "SMAN" (4 bytes), format version u32 LE (1),
//!             database ID (16 bytes, big-endian)
//! edit     := field+, each a tag byte and its payload, in this order:
//!   0x01 log_number        varint
//!   0x02 next_file_number  varint
//!   0x03 last_sequence     varint, at most 2^56 − 1
//!   0x04 formats           count varint, then (format u8, version varint)*
//!   0x05 delete_file*      level u8, file number varint
//!   0x06 add_file*         level u8, file number varint, size varint,
//!                          smallest sequence varint, largest sequence varint,
//!                          smallest internal key (length varint, bytes),
//!                          largest internal key (length varint, bytes)
//! ```
//!
//! Each of fields 1–4 appears at most once in an edit, formats in
//! increasing order, and the files of fields 5 and 6 in increasing order of
//! level, then number, so an edit has one encoding.
//!
//! `CURRENT` names the live manifest, in three lines of text, and
//! `IDENTITY` holds the database's 128-bit ID; both are replaced only by
//! writing a new file in `tmp/`, syncing it, and renaming it into place.
//! The engine opens a new manifest each time the database opens, and once
//! the live one passes [`ROTATE_BYTES`], so it appends only to a manifest
//! it created itself: never after a torn tail.

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

mod current;
mod identity;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;
use std::io;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use softshell_codec::framing::{self, FilePosition};
use softshell_core::bytes::{ByteReader, ByteWriter};
use softshell_core::error::CoreError;
use softshell_core::id::Id;
use softshell_core::limits::Limits;
use softshell_core::log;
use softshell_core::varint;
use softshell_platform::error::VfsErrorKind;
use softshell_platform::vfs::{Vfs, WritableFile};

pub use self::current::{
    CURRENT_FILE, CURRENT_VERSION, CurrentError, MAX_CURRENT_BYTES, decode_current, encode_current,
    read_current, write_current,
};
pub use self::identity::{
    IDENTITY_BYTES, IDENTITY_FILE, IDENTITY_MAGIC, IDENTITY_VERSION, decode_identity,
    encode_identity, read_identity, write_identity,
};
use crate::error::{CorruptionDetail, Format, Location, Measure, StorageError};
use crate::key::{InternalKey, Sequence};
use crate::version::{FileMeta, Level, VersionSet};

/// The magic bytes that start a manifest's header.
pub const MAGIC: [u8; 4] = *b"SMAN";

/// The format version this build writes, and the only one it reads.
pub const VERSION: u32 = 1;

/// The size of a manifest's header record.
pub const HEADER_BYTES: usize = 24;

/// The size past which the engine starts a new manifest: 64 MiB.
pub const ROTATE_BYTES: u64 = 64 * 1024 * 1024;

/// The largest manifest a reader reads: [`ROTATE_BYTES`], plus one edit of
/// the framing's largest record, plus the framing's headers and padding.
/// The engine never writes a larger one.
pub const MAX_MANIFEST_BYTES: u64 = 2 * ROTATE_BYTES + 1024 * 1024;

/// The most bytes a new manifest's snapshot puts in one edit before it
/// starts the next, so a version of many files never needs a record past
/// the framing's limit.
const SNAPSHOT_EDIT_BYTES: usize = 1024 * 1024;

/// The file name of manifest `number`: `MANIFEST-`, then the number in at
/// least six decimal digits, such as `MANIFEST-000005`.
#[must_use]
pub fn manifest_name(number: u64) -> String {
    format!("MANIFEST-{number:06}")
}

/// The number in a manifest's file name, or `None` for any other name. The
/// name must be exactly what [`manifest_name`] writes, so each number has
/// one name.
#[must_use]
pub fn parse_manifest_name(name: &str) -> Option<u64> {
    name.strip_prefix("MANIFEST-").and_then(parse_number)
}

/// The number that `digits` spells as [`manifest_name`],
/// [`segment_name`](crate::wal::segment_name), and
/// [`table_name`](crate::sst::table_name) write it: at least six decimal
/// digits, with leading zeros only to reach six.
pub(crate) fn parse_number(digits: &str) -> Option<u64> {
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let number: u64 = digits.parse().ok()?;
    (format!("{number:06}") == digits).then_some(number)
}

/// What a manifest's header says: which database it belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ManifestHeader {
    /// The database's ID, from its `IDENTITY` file.
    pub database: Id,
}

impl ManifestHeader {
    /// The header record: the magic, the version, and the database ID.
    #[must_use]
    pub fn encode(&self) -> [u8; HEADER_BYTES] {
        let mut header = [0; HEADER_BYTES];
        let fields = MAGIC
            .into_iter()
            .chain(VERSION.to_le_bytes())
            .chain(self.database.to_bytes());
        for (slot, byte) in header.iter_mut().zip(fields) {
            *slot = byte;
        }
        header
    }

    /// Reads a header record, checking the magic and then the version
    /// before the rest, so a header of a later version, which may be
    /// longer, reports its version.
    ///
    /// # Errors
    ///
    /// - [`CorruptionDetail::BadMagic`] when the record doesn't start with
    ///   [`MAGIC`].
    /// - [`CorruptionDetail::UnsupportedVersion`] when the version isn't
    ///   [`VERSION`].
    /// - [`CorruptionDetail::MalformedHeader`] when the record ends before
    ///   a field does, or bytes follow the database ID.
    pub fn decode(record: &[u8]) -> Result<Self, CorruptionDetail> {
        let mut r = ByteReader::new(record);
        let magic: [u8; 4] = r.read_array().map_err(CorruptionDetail::MalformedHeader)?;
        if magic != MAGIC {
            return Err(CorruptionDetail::BadMagic {
                format: Format::Manifest,
            });
        }
        let version = r.read_u32_le().map_err(CorruptionDetail::MalformedHeader)?;
        if version != VERSION {
            return Err(CorruptionDetail::UnsupportedVersion {
                format: Format::Manifest,
                found: version,
            });
        }
        let database = Id::from_bytes(r.read_array().map_err(CorruptionDetail::MalformedHeader)?);
        r.finish().map_err(CorruptionDetail::MalformedHeader)?;
        Ok(Self { database })
    }
}

/// A format whose version a manifest's `formats` field records: every file
/// type the database writes, and keycode, whose keys carry no version of
/// their own.
///
/// A database written by a build with another version of any of them, or
/// with a format this build doesn't know, doesn't open. New variants may
/// come in any release.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum RecordedFormat {
    /// WAL segments.
    Wal = 1,
    /// SST files.
    Sst = 2,
    /// The manifest.
    Manifest = 3,
    /// `CURRENT`.
    Current = 4,
    /// `IDENTITY`.
    Identity = 5,
    /// Keycode, the order-preserving key encoding
    /// ([`softshell_codec::keycode`]).
    Keycode = 6,
}

impl RecordedFormat {
    /// Every format this build records, in tag order.
    pub const ALL: [Self; 6] = [
        Self::Wal,
        Self::Sst,
        Self::Manifest,
        Self::Current,
        Self::Identity,
        Self::Keycode,
    ];

    /// The byte that names the format in the `formats` field.
    #[must_use]
    pub const fn tag(self) -> u8 {
        self as u8
    }

    /// The format that `tag` names, or `None` for a tag this build doesn't
    /// know.
    #[must_use]
    pub const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            1 => Some(Self::Wal),
            2 => Some(Self::Sst),
            3 => Some(Self::Manifest),
            4 => Some(Self::Current),
            5 => Some(Self::Identity),
            6 => Some(Self::Keycode),
            _ => None,
        }
    }

    /// The version of the format this build writes, and the only one it
    /// reads.
    #[must_use]
    pub const fn version(self) -> u32 {
        match self {
            Self::Wal => crate::wal::VERSION,
            Self::Sst => crate::sst::VERSION,
            Self::Manifest => VERSION,
            Self::Current => CURRENT_VERSION,
            Self::Identity => IDENTITY_VERSION,
            Self::Keycode => softshell_codec::keycode::VERSION,
        }
    }

    /// Every format with the version this build writes: what a new
    /// manifest records.
    #[must_use]
    pub fn current() -> BTreeMap<Self, u32> {
        Self::ALL
            .into_iter()
            .map(|format| (format, format.version()))
            .collect()
    }
}

impl fmt::Display for RecordedFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Wal => "WAL segment",
            Self::Sst => "SST file",
            Self::Manifest => "manifest",
            Self::Current => "CURRENT file",
            Self::Identity => "IDENTITY file",
            Self::Keycode => "keycode",
        })
    }
}

/// A scalar field of a version edit, which a replayed manifest must set at
/// least once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Field {
    /// `log_number`.
    LogNumber,
    /// `next_file_number`.
    NextFileNumber,
    /// `last_sequence`.
    LastSequence,
    /// `formats`.
    Formats,
}

impl Field {
    /// The field's tag byte.
    const fn tag(self) -> u8 {
        match self {
            Self::LogNumber => TAG_LOG_NUMBER,
            Self::NextFileNumber => TAG_NEXT_FILE_NUMBER,
            Self::LastSequence => TAG_LAST_SEQUENCE,
            Self::Formats => TAG_FORMATS,
        }
    }
}

impl fmt::Display for Field {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::LogNumber => "`log_number`",
            Self::NextFileNumber => "`next_file_number`",
            Self::LastSequence => "`last_sequence`",
            Self::Formats => "`formats`",
        })
    }
}

const TAG_LOG_NUMBER: u8 = 1;
const TAG_NEXT_FILE_NUMBER: u8 = 2;
const TAG_LAST_SEQUENCE: u8 = 3;
const TAG_FORMATS: u8 = 4;
const TAG_DELETE_FILE: u8 = 5;
const TAG_ADD_FILE: u8 = 6;

/// One change to the version set: counters to raise, files to delete, and
/// files to add. A manifest is a log of them.
///
/// Setting a field or adding a file twice keeps the last value. Its
/// `Debug` shows no byte of a key, so it is safe to log.
///
/// ```
/// use softshell_core::limits::Limits;
/// use softshell_storage::key::{InternalKey, Sequence, ValueKind};
/// use softshell_storage::manifest::VersionEdit;
/// use softshell_storage::version::{FileMeta, Level};
///
/// let seq = |n| Sequence::new(n).ok_or("out of range");
/// let mut edit = VersionEdit::new();
/// edit.set_log_number(9);
/// edit.set_last_sequence(seq(40)?);
/// edit.add_file(Level::ZERO, FileMeta {
///     number: 8,
///     size: 4096,
///     smallest: InternalKey::new(b"apple", seq(40)?, ValueKind::Put),
///     largest: InternalKey::new(b"pear", seq(31)?, ValueKind::Delete),
///     smallest_sequence: seq(31)?,
///     largest_sequence: seq(40)?,
/// });
/// let record = edit.encode();
/// assert_eq!(VersionEdit::decode(&record, &Limits::default())?, edit);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VersionEdit {
    log_number: Option<u64>,
    next_file_number: Option<u64>,
    last_sequence: Option<Sequence>,
    formats: Option<BTreeMap<RecordedFormat, u32>>,
    deleted: BTreeSet<(Level, u64)>,
    added: BTreeMap<(Level, u64), FileMeta>,
}

impl VersionEdit {
    /// An edit that changes nothing yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets `log_number`: WAL segments numbered below it are no longer
    /// needed.
    pub const fn set_log_number(&mut self, number: u64) {
        self.log_number = Some(number);
    }

    /// Sets `next_file_number`: the next number for any new file.
    pub const fn set_next_file_number(&mut self, number: u64) {
        self.next_file_number = Some(number);
    }

    /// Sets `last_sequence`: the highest sequence number in any SST file.
    pub const fn set_last_sequence(&mut self, sequence: Sequence) {
        self.last_sequence = Some(sequence);
    }

    /// Sets `formats`: the version of each format the database writes.
    pub fn set_formats(&mut self, formats: BTreeMap<RecordedFormat, u32>) {
        self.formats = Some(formats);
    }

    /// Deletes file `number` from `level`.
    pub fn delete_file(&mut self, level: Level, number: u64) {
        self.deleted.insert((level, number));
    }

    /// Adds `file` at `level`.
    pub fn add_file(&mut self, level: Level, file: FileMeta) {
        self.added.insert((level, file.number), file);
    }

    /// The edit's `log_number`, if it sets one.
    #[must_use]
    pub const fn log_number(&self) -> Option<u64> {
        self.log_number
    }

    /// The edit's `next_file_number`, if it sets one.
    #[must_use]
    pub const fn next_file_number(&self) -> Option<u64> {
        self.next_file_number
    }

    /// The edit's `last_sequence`, if it sets one.
    #[must_use]
    pub const fn last_sequence(&self) -> Option<Sequence> {
        self.last_sequence
    }

    /// The edit's `formats`, if it sets them.
    #[must_use]
    pub const fn formats(&self) -> Option<&BTreeMap<RecordedFormat, u32>> {
        self.formats.as_ref()
    }

    /// The files the edit deletes, by level and then number.
    pub fn deleted_files(&self) -> impl Iterator<Item = (Level, u64)> + '_ {
        self.deleted.iter().copied()
    }

    /// The files the edit adds, by level and then number.
    pub fn added_files(&self) -> impl Iterator<Item = (Level, &FileMeta)> {
        self.added.iter().map(|(&(level, _), file)| (level, file))
    }

    /// Whether the edit changes nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.log_number.is_none()
            && self.next_file_number.is_none()
            && self.last_sequence.is_none()
            && self.formats.is_none()
            && self.deleted.is_empty()
            && self.added.is_empty()
    }

    /// The edit's record, as the format in the [module docs](self) gives
    /// it. An empty edit encodes to no bytes, which
    /// [`decode`](Self::decode) rejects; the engine never writes one.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut w = ByteWriter::new();
        if let Some(number) = self.log_number {
            w.write_u8(TAG_LOG_NUMBER);
            varint::write_u64(&mut w, number);
        }
        if let Some(number) = self.next_file_number {
            w.write_u8(TAG_NEXT_FILE_NUMBER);
            varint::write_u64(&mut w, number);
        }
        if let Some(sequence) = self.last_sequence {
            w.write_u8(TAG_LAST_SEQUENCE);
            varint::write_u64(&mut w, sequence.get());
        }
        if let Some(formats) = &self.formats {
            w.write_u8(TAG_FORMATS);
            varint::write_len(&mut w, formats.len());
            for (format, version) in formats {
                w.write_u8(format.tag());
                varint::write_u64(&mut w, u64::from(*version));
            }
        }
        for &(level, number) in &self.deleted {
            w.write_u8(TAG_DELETE_FILE);
            w.write_u8(level.get());
            varint::write_u64(&mut w, number);
        }
        for (&(level, _), file) in &self.added {
            w.write_u8(TAG_ADD_FILE);
            encode_file(&mut w, level, file);
        }
        w.into_vec()
    }

    /// Reads an edit back from its record, checking every key against
    /// `limits` before anything is allocated for it.
    ///
    /// # Errors
    ///
    /// - [`ManifestError::Empty`] for a record of no bytes.
    /// - [`ManifestError::Malformed`] when a field is cut short, a varint
    ///   isn't canonical, or a format's version doesn't fit a `u32`.
    /// - [`ManifestError::UnknownField`] for a tag that isn't 1–6, and
    ///   [`ManifestError::OutOfOrder`] for a field, a format, or a file out
    ///   of the order the format requires, or repeated.
    /// - [`ManifestError::BadLevel`] for a level past 6, and
    ///   [`ManifestError::SequenceOutOfRange`] for a sequence number past
    ///   [`Sequence::MAX`].
    /// - [`ManifestError::UnknownFormat`] for a format this build doesn't
    ///   know.
    /// - [`ManifestError::NotInternalKey`] for a key shorter than an
    ///   internal key's trailer, or of an unknown kind, and
    ///   [`ManifestError::BadFile`] for a file whose keys and sequence
    ///   numbers disagree.
    /// - [`ManifestError::TooLarge`] for a key longer than
    ///   [`Limits::max_key_bytes`] allows, which a manifest reader reports
    ///   as [`StorageError::Limit`].
    pub fn decode(record: &[u8], limits: &Limits) -> Result<Self, ManifestError> {
        if record.is_empty() {
            return Err(ManifestError::Empty);
        }
        let mut r = ByteReader::new(record);
        let mut edit = Self::new();
        let mut last_tag = 0;
        while r.remaining() > 0 {
            let offset = r.offset();
            let tag = r.read_u8().map_err(ManifestError::Malformed)?;
            let in_order = match tag {
                TAG_LOG_NUMBER..=TAG_FORMATS => tag > last_tag,
                TAG_DELETE_FILE | TAG_ADD_FILE => tag >= last_tag,
                _ => return Err(ManifestError::UnknownField { tag, offset }),
            };
            if !in_order {
                return Err(ManifestError::OutOfOrder { tag, offset });
            }
            last_tag = tag;
            match tag {
                TAG_LOG_NUMBER => edit.log_number = Some(read_u64(&mut r)?),
                TAG_NEXT_FILE_NUMBER => edit.next_file_number = Some(read_u64(&mut r)?),
                TAG_LAST_SEQUENCE => edit.last_sequence = Some(read_sequence(&mut r)?),
                TAG_FORMATS => edit.formats = Some(read_formats(&mut r)?),
                TAG_DELETE_FILE => {
                    let level = read_level(&mut r)?;
                    let number = read_u64(&mut r)?;
                    if edit
                        .deleted
                        .last()
                        .is_some_and(|&last| last >= (level, number))
                    {
                        return Err(ManifestError::OutOfOrder { tag, offset });
                    }
                    edit.deleted.insert((level, number));
                }
                _ => {
                    let (level, file) = read_file(&mut r, limits)?;
                    let key = (level, file.number);
                    if edit
                        .added
                        .last_key_value()
                        .is_some_and(|(&last, _)| last >= key)
                    {
                        return Err(ManifestError::OutOfOrder { tag, offset });
                    }
                    edit.added.insert(key, file);
                }
            }
        }
        Ok(edit)
    }
}

/// Writes the payload of an `add_file` field.
fn encode_file(w: &mut ByteWriter, level: Level, file: &FileMeta) {
    w.write_u8(level.get());
    varint::write_u64(w, file.number);
    varint::write_u64(w, file.size);
    varint::write_u64(w, file.smallest_sequence.get());
    varint::write_u64(w, file.largest_sequence.get());
    for key in [&file.smallest, &file.largest] {
        varint::write_len(w, key.as_bytes().len());
        w.write_bytes(key.as_bytes());
    }
}

fn read_u64(r: &mut ByteReader<'_>) -> Result<u64, ManifestError> {
    varint::read_u64(r).map_err(ManifestError::Malformed)
}

fn read_sequence(r: &mut ByteReader<'_>) -> Result<Sequence, ManifestError> {
    let offset = r.offset();
    let found = read_u64(r)?;
    Sequence::new(found).ok_or(ManifestError::SequenceOutOfRange { found, offset })
}

fn read_level(r: &mut ByteReader<'_>) -> Result<Level, ManifestError> {
    let offset = r.offset();
    let found = r.read_u8().map_err(ManifestError::Malformed)?;
    Level::new(found).ok_or(ManifestError::BadLevel { found, offset })
}

/// Reads a `formats` payload: a count, then that many formats in
/// increasing tag order, each with its version.
fn read_formats(r: &mut ByteReader<'_>) -> Result<BTreeMap<RecordedFormat, u32>, ManifestError> {
    // A tag and a one-byte varint at least.
    const MIN_FORMAT_BYTES: NonZeroUsize = NonZeroUsize::new(2).expect("2 isn't zero");
    let count =
        varint::read_count(r, usize::MAX, MIN_FORMAT_BYTES).map_err(ManifestError::Malformed)?;
    let mut formats = BTreeMap::new();
    for _ in 0..count {
        let offset = r.offset();
        let tag = r.read_u8().map_err(ManifestError::Malformed)?;
        let format =
            RecordedFormat::from_tag(tag).ok_or(ManifestError::UnknownFormat { tag, offset })?;
        if formats
            .last_key_value()
            .is_some_and(|(&last, _)| last >= format)
        {
            return Err(ManifestError::OutOfOrder {
                tag: TAG_FORMATS,
                offset,
            });
        }
        let version = varint::read_u32(r).map_err(ManifestError::Malformed)?;
        formats.insert(format, version);
    }
    Ok(formats)
}

/// Reads an `add_file` payload.
fn read_file(r: &mut ByteReader<'_>, limits: &Limits) -> Result<(Level, FileMeta), ManifestError> {
    let offset = r.offset();
    let level = read_level(r)?;
    let number = read_u64(r)?;
    let size = read_u64(r)?;
    let smallest_sequence = read_sequence(r)?;
    let largest_sequence = read_sequence(r)?;
    let smallest = read_key(r, limits)?;
    let largest = read_key(r, limits)?;
    let range = smallest_sequence..=largest_sequence;
    if smallest > largest
        || !range.contains(&smallest.sequence())
        || !range.contains(&largest.sequence())
    {
        return Err(ManifestError::BadFile { number, offset });
    }
    let file = FileMeta {
        number,
        size,
        smallest,
        largest,
        smallest_sequence,
        largest_sequence,
    };
    Ok((level, file))
}

/// Reads an internal key: its length, then its bytes. The length is
/// checked against the bytes that remain, then the user key's length
/// against `limits`, before the key is copied.
fn read_key(r: &mut ByteReader<'_>, limits: &Limits) -> Result<InternalKey, ManifestError> {
    let offset = r.offset();
    let len = varint::read_len(r, usize::MAX).map_err(ManifestError::Malformed)?;
    let bytes = r.read_bytes(len).map_err(ManifestError::Malformed)?;
    let user_len = len
        .checked_sub(crate::key::TRAILER_BYTES)
        .ok_or(ManifestError::NotInternalKey { offset })?;
    if user_len > limits.max_key_bytes {
        // A `usize` always fits the `u64` of the 64-bit targets (ADR-0006).
        let bytes = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
        return Err(ManifestError::TooLarge {
            what: Measure::Key,
            max: bytes(limits.max_key_bytes),
            found: bytes(user_len),
            offset,
        });
    }
    InternalKey::decode(bytes).ok_or(ManifestError::NotInternalKey { offset })
}

/// What is wrong with a manifest record, or with the manifest as a whole.
///
/// The offsets of the errors that [`VersionEdit::decode`] returns count
/// from the record's first byte; a [`StorageError::Corruption`] that
/// carries one gives the record's offset in the file. Its `Display` shows
/// no byte of a key, so it is safe to log. New variants may be added in
/// any release.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ManifestError {
    /// The record has no bytes, so no field.
    Empty,
    /// A field is cut short, a varint isn't canonical or is too long, or a
    /// format's version doesn't fit a `u32`.
    Malformed(CoreError),
    /// A field's tag isn't 1–6.
    UnknownField {
        /// The tag.
        tag: u8,
        /// Where the field starts.
        offset: u64,
    },
    /// A field comes after one it must come before, or repeats one that
    /// may appear once; or a format or a file isn't after the one before
    /// it.
    OutOfOrder {
        /// The field's tag.
        tag: u8,
        /// Where the field, or the format, starts.
        offset: u64,
    },
    /// A level past 6.
    BadLevel {
        /// The level byte.
        found: u8,
        /// Where it is.
        offset: u64,
    },
    /// A sequence number past [`Sequence::MAX`].
    SequenceOutOfRange {
        /// The number.
        found: u64,
        /// Where its varint starts.
        offset: u64,
    },
    /// `formats` names a format this build doesn't know: a later build
    /// wrote the database.
    UnknownFormat {
        /// The format's tag.
        tag: u8,
        /// Where it is.
        offset: u64,
    },
    /// A key is shorter than an internal key's 8-byte trailer, or its
    /// trailer gives an unknown kind.
    NotInternalKey {
        /// Where the key's length starts.
        offset: u64,
    },
    /// An added file's smallest key comes after its largest, or a key's
    /// sequence number is outside the file's sequence range.
    BadFile {
        /// The file's number.
        number: u64,
        /// Where the `add_file` payload starts.
        offset: u64,
    },
    /// A key is longer than the reader's [`Limits`] allow. A manifest
    /// reader reports it as a [`StorageError::Limit`], never as
    /// corruption.
    TooLarge {
        /// What was measured: [`Measure::Key`], the user key's length.
        what: Measure,
        /// The limit.
        max: u64,
        /// The size found.
        found: u64,
        /// Where the key's length starts.
        offset: u64,
    },
    /// An edit deletes a file that isn't live at the level it gives.
    NoSuchFile {
        /// The level.
        level: Level,
        /// The file's number.
        number: u64,
    },
    /// An edit adds a file whose number is already live.
    DuplicateFile {
        /// The level it adds the file at.
        level: Level,
        /// The file's number.
        number: u64,
    },
    /// An edit adds a file that holds a sequence number past the last
    /// sequence number the version set records.
    SequencePastLast {
        /// The file's number.
        number: u64,
        /// The file's largest sequence number.
        largest: Sequence,
        /// The version set's last sequence number.
        last: Sequence,
    },
    /// An edit adds a file that shares a user key with another file of its
    /// level, past level 0.
    Overlap {
        /// The level.
        level: Level,
        /// The file whose range starts within the other's.
        number: u64,
    },
    /// `formats` gives a version of a format other than the one this build
    /// reads.
    UnsupportedFormat {
        /// The format.
        format: RecordedFormat,
        /// The version it gives.
        found: u32,
    },
    /// `formats` leaves out a format this build records.
    MissingFormat {
        /// The format.
        format: RecordedFormat,
    },
    /// No edit in the manifest sets a field that a database needs.
    MissingField(Field),
}

impl ManifestError {
    /// Whether the error is [`ManifestError::TooLarge`], a size over the
    /// reader's limits rather than damage.
    #[must_use]
    pub const fn is_limit(&self) -> bool {
        matches!(self, Self::TooLarge { .. })
    }
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("a version edit has no fields"),
            Self::Malformed(_) => {
                f.write_str("a version edit is malformed, at an offset within its record")
            }
            Self::UnknownField { tag, offset } => write!(
                f,
                "the field at offset {offset} of a version edit has tag {tag}; this build reads 1 to 6"
            ),
            Self::OutOfOrder { tag, offset } => write!(
                f,
                "the field with tag {tag} at offset {offset} of a version edit is out of order or repeated"
            ),
            Self::BadLevel { found, offset } => write!(
                f,
                "level {found}, at offset {offset} of a version edit, is past the last level, 6"
            ),
            Self::SequenceOutOfRange { found, offset } => write!(
                f,
                "sequence number {found}, at offset {offset} of a version edit, is past the largest, {}",
                Sequence::MAX
            ),
            Self::UnknownFormat { tag, offset } => write!(
                f,
                "format {tag}, at offset {offset} of a version edit, isn't one this build knows"
            ),
            Self::NotInternalKey { offset } => write!(
                f,
                "the key at offset {offset} of a version edit isn't an internal key"
            ),
            Self::BadFile { number, offset } => write!(
                f,
                "SST file {number}, added at offset {offset} of a version edit, has keys and sequence numbers that disagree"
            ),
            Self::TooLarge {
                what,
                max,
                found,
                offset,
            } => write!(
                f,
                "a {what} of {found} bytes at offset {offset} of a version edit is over the limit of {max} bytes"
            ),
            Self::NoSuchFile { level, number } => write!(
                f,
                "a version edit deletes SST file {number} from {level}, where it isn't live"
            ),
            Self::DuplicateFile { level, number } => write!(
                f,
                "a version edit adds SST file {number} at {level}, but a live file has that number"
            ),
            Self::SequencePastLast {
                number,
                largest,
                last,
            } => write!(
                f,
                "a version edit adds SST file {number}, which holds sequence number {largest}, past the last one recorded, {last}"
            ),
            Self::Overlap { level, number } => write!(
                f,
                "a version edit adds SST file {number} at {level}, where it shares a key with another file"
            ),
            Self::UnsupportedFormat { format, found } => write!(
                f,
                "the database uses {format} format version {found}; this build reads version {}",
                format.version()
            ),
            Self::MissingFormat { format } => {
                write!(f, "the manifest's `formats` leaves out the {format} format")
            }
            Self::MissingField(field) => write!(f, "no version edit sets {field}"),
        }
    }
}

impl Error for ManifestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Malformed(error) => Some(error),
            Self::Empty
            | Self::UnknownField { .. }
            | Self::OutOfOrder { .. }
            | Self::BadLevel { .. }
            | Self::SequenceOutOfRange { .. }
            | Self::UnknownFormat { .. }
            | Self::NotInternalKey { .. }
            | Self::BadFile { .. }
            | Self::TooLarge { .. }
            | Self::NoSuchFile { .. }
            | Self::DuplicateFile { .. }
            | Self::SequencePastLast { .. }
            | Self::Overlap { .. }
            | Self::UnsupportedFormat { .. }
            | Self::MissingFormat { .. }
            | Self::MissingField(_) => None,
        }
    }
}

/// Checks a `formats` field against the formats this build reads: every
/// one recorded at the version this build reads, and none left out.
///
/// # Errors
///
/// [`ManifestError::UnsupportedFormat`] for the first format, in tag
/// order, recorded at another version, then
/// [`ManifestError::MissingFormat`] for the first one left out.
pub fn check_formats(formats: &BTreeMap<RecordedFormat, u32>) -> Result<(), ManifestError> {
    for (&format, &found) in formats {
        if found != format.version() {
            return Err(ManifestError::UnsupportedFormat { format, found });
        }
    }
    for format in RecordedFormat::ALL {
        if !formats.contains_key(&format) {
            return Err(ManifestError::MissingFormat { format });
        }
    }
    Ok(())
}

/// Appends version edits to one new manifest.
///
/// [`create`](Self::create) writes the header and a snapshot of a version
/// set, syncs the file, and syncs the directory, so the manifest is whole
/// and durable before `CURRENT` can name it. [`append`](Self::append)
/// writes one edit and syncs it, so an edit is installed only once it is
/// durable.
///
/// After any error, how much of the manifest reached the disk is unknown:
/// stop using the writer and halt writes, never retry (ADR-0011).
pub struct ManifestWriter {
    file: Box<dyn WritableFile>,
    path: PathBuf,
    number: u64,
    framing: framing::Writer,
}

impl ManifestWriter {
    /// Creates manifest `number` in `dir`, for `database`, holding a
    /// snapshot of `versions` with this build's formats, and syncs it and
    /// `dir`.
    ///
    /// The snapshot is one edit with the counters and the formats, and as
    /// many of the live files as fit in 1 MiB, then more edits of 1 MiB at
    /// most with the rest, so a version of many files never needs a record
    /// past the framing's limit.
    ///
    /// # Errors
    ///
    /// - [`StorageError::Io`] when the file already exists or can't be
    ///   created, or a write or a sync fails.
    /// - [`StorageError::Limit`] with [`Measure::Manifest`] when one file's
    ///   record would pass the framing's limit: keys of 32 MiB or more.
    pub fn create(
        vfs: &dyn Vfs,
        dir: &Path,
        number: u64,
        database: Id,
        versions: &VersionSet,
    ) -> Result<Self, StorageError> {
        let path = dir.join(manifest_name(number));
        let file = vfs.create_new(&path).map_err(StorageError::Io)?;
        let mut writer = Self {
            file,
            path,
            number,
            framing: framing::Writer::new(),
        };
        writer.write_record(&ManifestHeader { database }.encode())?;
        for edit in snapshot_edits(versions) {
            writer.write_record(&edit.encode())?;
        }
        writer.file.sync_data().map_err(StorageError::Io)?;
        vfs.sync_dir(dir).map_err(StorageError::Io)?;
        Ok(writer)
    }

    /// Appends `edit` and syncs the manifest.
    ///
    /// # Errors
    ///
    /// - [`StorageError::Io`] when the write or the sync fails. Never retry
    ///   it.
    /// - [`StorageError::Limit`] when the edit's record would pass the
    ///   framing's limit. Nothing is written then.
    pub fn append(&mut self, edit: &VersionEdit) -> Result<(), StorageError> {
        self.write_record(&edit.encode())?;
        self.file.sync_data().map_err(StorageError::Io)
    }

    /// The manifest's size so far, in bytes.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.framing.offset()
    }

    /// The manifest's number.
    #[must_use]
    pub const fn number(&self) -> u64 {
        self.number
    }

    /// The manifest's path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Frames `record` and writes it, with any padding before it, in one
    /// call.
    fn write_record(&mut self, record: &[u8]) -> Result<(), StorageError> {
        let mut framed = Vec::new();
        self.framing
            .append(record, &mut framed)
            .map_err(|err| StorageError::Limit {
                what: Measure::Manifest,
                max: u64::try_from(framing::MAX_RECORD_BYTES).unwrap_or(u64::MAX),
                found: u64::try_from(err.found()).unwrap_or(u64::MAX),
                location: None,
            })?;
        self.file.append(&framed).map_err(StorageError::Io)
    }
}

impl fmt::Debug for ManifestWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ManifestWriter")
            .field("path", &self.path)
            .field("number", &self.number)
            .field("size", &self.size())
            .finish_non_exhaustive()
    }
}

/// The edits that start a new manifest: `versions` as a whole, with this
/// build's formats, split so no edit passes 1 MiB unless one file alone
/// does.
#[must_use]
pub fn snapshot_edits(versions: &VersionSet) -> Vec<VersionEdit> {
    let mut first = VersionEdit::new();
    first.set_log_number(versions.log_number());
    first.set_next_file_number(versions.next_file_number());
    first.set_last_sequence(versions.last_sequence());
    first.set_formats(RecordedFormat::current());
    let mut bytes = first.encode().len();
    let mut edits = Vec::new();
    let mut edit = first;
    let mut files = 0_usize;
    for (level, file) in versions.current().all_files() {
        let mut w = ByteWriter::new();
        w.write_u8(TAG_ADD_FILE);
        encode_file(&mut w, level, file);
        let size = w.len();
        if files > 0 && bytes.saturating_add(size) > SNAPSHOT_EDIT_BYTES {
            edits.push(std::mem::take(&mut edit));
            bytes = 0;
            files = 0;
        }
        edit.add_file(level, FileMeta::clone(file));
        bytes = bytes.saturating_add(size);
        files = files.saturating_add(1);
    }
    edits.push(edit);
    edits
}

/// Where replay dropped a torn last edit: the bytes from `offset` on were
/// never synced, or a write was cut short there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TornEdit {
    /// Where the whole records end, and the dropped bytes start.
    pub offset: u64,
    /// How many bytes replay dropped: the file's length minus `offset`.
    pub bytes: u64,
}

/// What replaying a manifest gives.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ManifestReplay {
    /// The version set its edits build.
    pub versions: VersionSet,
    /// How many edits it applied.
    pub edits: u64,
    /// The torn last edit that replay dropped, if any.
    pub torn: Option<TornEdit>,
}

/// Reads the manifest at `path`, which must belong to `database`, and
/// replays it with [`replay`]. A torn last edit is logged at `warn`.
///
/// # Errors
///
/// - [`StorageError::Corruption`] with [`CorruptionDetail::MissingFile`]
///   when the manifest is missing.
/// - [`StorageError::Limit`] with [`Measure::Manifest`] when the file is
///   larger than [`MAX_MANIFEST_BYTES`]; nothing is read then.
/// - [`StorageError::Io`] when it can't be read.
/// - The errors of [`replay`].
pub fn read_manifest(
    vfs: &dyn Vfs,
    path: &Path,
    database: Id,
    limits: &Limits,
) -> Result<ManifestReplay, StorageError> {
    let bytes = read_manifest_bytes(vfs, path)?;
    let replayed = replay(path, &bytes, database, limits)?;
    if let Some(torn) = replayed.torn {
        log::warn!(
            "manifest {} ends in a torn edit at offset {}: replay dropped its last {} bytes",
            path.display(),
            torn.offset,
            torn.bytes
        );
    }
    Ok(replayed)
}

/// The whole contents of the manifest at `path`.
///
/// # Errors
///
/// [`StorageError::Corruption`] with [`CorruptionDetail::MissingFile`]
/// when the manifest is missing, [`StorageError::Limit`] with
/// [`Measure::Manifest`] when it is larger than [`MAX_MANIFEST_BYTES`],
/// which is checked before anything is read, and [`StorageError::Io`] when
/// it can't be read.
pub(crate) fn read_manifest_bytes(vfs: &dyn Vfs, path: &Path) -> Result<Vec<u8>, StorageError> {
    let file = vfs
        .open_read(path)
        .map_err(|err| missing_or_io(path, err))?;
    let len = file.len();
    if len > MAX_MANIFEST_BYTES {
        return Err(StorageError::Limit {
            what: Measure::Manifest,
            max: MAX_MANIFEST_BYTES,
            found: len,
            location: Some(Location {
                file: path.to_path_buf(),
                offset: 0,
            }),
        });
    }
    // At most `MAX_MANIFEST_BYTES`, which fits the `usize` of the 64-bit
    // targets (ADR-0006).
    let mut bytes = vec![0; usize::try_from(len).unwrap_or(usize::MAX)];
    file.read_exact_at(0, &mut bytes)
        .map_err(StorageError::Io)?;
    Ok(bytes)
}

/// Replays a manifest whose whole contents are `bytes`, read from `path`:
/// checks its header, then decodes each edit, checks its formats, and
/// applies it to a version set that starts empty.
///
/// Damage of the kind a crash leaves, after the header, is a torn last
/// edit, which was never synced and so never installed: replay drops it.
///
/// # Errors
///
/// [`StorageError::Corruption`] at the first problem, with the offset of
/// the damaged fragment or of the record:
///
/// - [`CorruptionDetail::MissingHeader`] for an empty file, and
///   [`CorruptionDetail::Framing`] for any damage to the framing but a
///   torn last edit, the header's included: `CURRENT` names a manifest only
///   once it is synced.
/// - [`CorruptionDetail::BadMagic`], [`CorruptionDetail::UnsupportedVersion`],
///   and [`CorruptionDetail::MalformedHeader`] from
///   [`ManifestHeader::decode`], and [`CorruptionDetail::ForeignDatabase`]
///   when the header names another database.
/// - [`CorruptionDetail::Manifest`] for an edit that doesn't decode, whose
///   formats [`check_formats`] rejects, or that doesn't apply; and at the
///   end of the whole records, for a field that no edit sets.
///
/// [`StorageError::Limit`] for a key longer than `limits` allow, with the
/// record's location.
pub fn replay(
    path: &Path,
    bytes: &[u8],
    database: Id,
    limits: &Limits,
) -> Result<ManifestReplay, StorageError> {
    replay_at(path, bytes, database, limits, FilePosition::Last)
}

/// [`replay`], reading the manifest as a file at `position`: with
/// [`FilePosition::Earlier`], damage of the kind a crash leaves is
/// corruption too, never a torn edit. `Storage::check` reads the live
/// manifest of an open database this way, because the engine syncs each
/// edit before it goes on, so a whole manifest it writes never ends torn.
pub(crate) fn replay_at(
    path: &Path,
    bytes: &[u8],
    database: Id,
    limits: &Limits,
    position: FilePosition,
) -> Result<ManifestReplay, StorageError> {
    let mut reader = framing::Reader::new(bytes, position);
    match reader.next() {
        Some(Ok(record)) => {
            let header =
                ManifestHeader::decode(&record).map_err(|detail| corruption(path, 0, detail))?;
            if header.database != database {
                return Err(corruption(
                    path,
                    0,
                    CorruptionDetail::ForeignDatabase {
                        expected: database,
                        found: header.database,
                    },
                ));
            }
        }
        Some(Err(err)) => {
            return Err(corruption(
                path,
                err.offset(),
                CorruptionDetail::Framing(err.kind().damage().clone()),
            ));
        }
        None => return Err(corruption(path, 0, CorruptionDetail::MissingHeader)),
    }
    let mut versions = VersionSet::new();
    let mut set = BTreeSet::new();
    let mut edits = 0_u64;
    let torn = loop {
        let offset = reader.offset();
        match reader.next() {
            None => break None,
            Some(Err(err)) => match err.kind() {
                framing::FramingErrorKind::TornTail(_) => {
                    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                    break Some(TornEdit {
                        offset: reader.offset(),
                        bytes: len.saturating_sub(reader.offset()),
                    });
                }
                framing::FramingErrorKind::Corruption(damage) => {
                    return Err(corruption(
                        path,
                        err.offset(),
                        CorruptionDetail::Framing(damage.clone()),
                    ));
                }
            },
            Some(Ok(record)) => {
                let edit = VersionEdit::decode(&record, limits)
                    .map_err(|err| edit_error(path, offset, err))?;
                if let Some(formats) = edit.formats() {
                    check_formats(formats).map_err(|err| edit_error(path, offset, err))?;
                }
                versions
                    .apply(&edit)
                    .map_err(|err| edit_error(path, offset, err))?;
                for (field, present) in [
                    (Field::LogNumber, edit.log_number().is_some()),
                    (Field::NextFileNumber, edit.next_file_number().is_some()),
                    (Field::LastSequence, edit.last_sequence().is_some()),
                    (Field::Formats, edit.formats().is_some()),
                ] {
                    if present {
                        set.insert(field.tag());
                    }
                }
                edits = edits.saturating_add(1);
            }
        }
    };
    for field in [
        Field::LogNumber,
        Field::NextFileNumber,
        Field::LastSequence,
        Field::Formats,
    ] {
        if !set.contains(&field.tag()) {
            return Err(edit_error(
                path,
                reader.offset(),
                ManifestError::MissingField(field),
            ));
        }
    }
    Ok(ManifestReplay {
        versions,
        edits,
        torn,
    })
}

/// A manifest error at `offset` in `path`: a limit error for a key too
/// long, and corruption for anything else.
pub(crate) fn edit_error(path: &Path, offset: u64, err: ManifestError) -> StorageError {
    match err {
        ManifestError::TooLarge {
            what, max, found, ..
        } => StorageError::Limit {
            what,
            max,
            found,
            location: Some(Location {
                file: path.to_path_buf(),
                offset,
            }),
        },
        err => corruption(path, offset, CorruptionDetail::Manifest(err)),
    }
}

/// The corruption `detail` at `offset` in `path`.
pub(crate) fn corruption(path: &Path, offset: u64, detail: CorruptionDetail) -> StorageError {
    StorageError::Corruption {
        file: path.to_path_buf(),
        offset,
        detail,
    }
}

/// An error opening `path`, a file the database needs: corruption when it
/// is missing, and an I/O error otherwise.
pub(crate) fn missing_or_io(path: &Path, err: softshell_platform::error::VfsError) -> StorageError {
    if err.kind() == VfsErrorKind::Io(io::ErrorKind::NotFound) {
        corruption(path, 0, CorruptionDetail::MissingFile)
    } else {
        StorageError::Io(err)
    }
}

/// Writes `bytes` to the file `name` in `dir` so that it is whole or
/// absent after any crash: to `tmp/<name>` first, synced, then renamed
/// over `dir/<name>` with [`Vfs::rename_durable`].
pub(crate) fn write_durably(
    vfs: &dyn Vfs,
    dir: &Path,
    name: &str,
    bytes: &[u8],
) -> Result<(), StorageError> {
    let tmp_dir = dir.join(crate::sst::TMP_DIR);
    vfs.create_dir_all(&tmp_dir).map_err(StorageError::Io)?;
    let tmp = tmp_dir.join(name);
    let mut file = vfs.create_new(&tmp).map_err(StorageError::Io)?;
    file.append(bytes).map_err(StorageError::Io)?;
    file.sync_data().map_err(StorageError::Io)?;
    drop(file);
    vfs.rename_durable(&tmp, &dir.join(name))
        .map_err(StorageError::Io)
}

/// The first `max` bytes of the file at `path`, or all of them if it is
/// shorter, for a small file read whole: `CURRENT` or `IDENTITY`.
pub(crate) fn read_small(vfs: &dyn Vfs, path: &Path, max: usize) -> Result<Vec<u8>, StorageError> {
    let file = vfs
        .open_read(path)
        .map_err(|err| missing_or_io(path, err))?;
    let len = usize::try_from(file.len()).unwrap_or(usize::MAX).min(max);
    let mut bytes = vec![0; len];
    file.read_exact_at(0, &mut bytes)
        .map_err(StorageError::Io)?;
    Ok(bytes)
}
