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

//! [`StorageError`], the one error type of this crate, and the details it
//! carries.
//!
//! Each variant is one of the error kinds in "Errors" in
//! `docs/01-architecture.md`, because a caller handles each kind
//! differently. Following the convention of
//! [`softshell_core::error`], an error's `Display` describes its own layer
//! and [`Error::source`] returns the cause, so
//! [`Chain`](softshell_core::error::Chain) prints the whole story.

use std::error::Error;
use std::fmt;
use std::path::PathBuf;

use softshell_codec::framing::Damage;
use softshell_core::error::CoreError;
use softshell_core::id::Id;
use softshell_platform::error::VfsError;

use crate::batch::BatchError;
use crate::key::Sequence;
use crate::manifest::{CurrentError, ManifestError};
use crate::sst::SstError;

/// Why a storage operation failed.
///
/// The variants keep apart the kinds of error that a caller handles
/// differently. A later roadmap task adds `Closed`, so new variants may
/// come in any release.
#[derive(Debug)]
#[non_exhaustive]
pub enum StorageError {
    /// A file's bytes don't read as its format says: a checksum fails, or
    /// a field doesn't decode. Stop, run a check, and restore a
    /// checkpoint.
    Corruption {
        /// The file, as the engine named it to the
        /// [`Vfs`](softshell_platform::vfs::Vfs).
        file: PathBuf,
        /// Where in the file: the start of the damaged fragment, or of the
        /// record that doesn't decode.
        offset: u64,
        /// What is wrong there.
        detail: CorruptionDetail,
    },
    /// A file operation failed. The [`VfsError`] names the operation and
    /// the path.
    Io(VfsError),
    /// A size is over its limit: a key, a value, or a batch that a caller
    /// passed, or a length read from a file.
    Limit {
        /// What was measured.
        what: Measure,
        /// The limit, in bytes.
        max: u64,
        /// The size found, in bytes.
        found: u64,
        /// Where the size was read from, when it came from a file.
        location: Option<Location>,
    },
    /// A caller passed something the engine doesn't take.
    InvalidInput(InvalidInput),
    /// Writes are refused, because an earlier write or sync of the WAL, the
    /// manifest, or an SST file failed: the engine never retries one, since
    /// a retry can report success for data that never reached the disk
    /// (ADR-0011). Flushes stop too, and reads go on. Reopen the database to
    /// recover from the WAL.
    Halted,
    /// Another handle holds the database's `LOCK` file: another process, or
    /// another [`Storage`](crate::db::Storage) in this one, has the
    /// database open. Close it first. The [`VfsError`] names the file.
    Locked(VfsError),
    /// The OS couldn't start a thread the engine needs, such as the WAL
    /// syncer that the [`Interval`](crate::commit::SyncPolicy::Interval)
    /// policy starts. A caller handles it as an I/O error. Nothing was
    /// written.
    Thread(std::io::Error),
    /// A commit waited longer than
    /// [`StorageOptions::stall_timeout`](crate::db::StorageOptions::stall_timeout)
    /// for background work to catch up: for compaction to bring level 0
    /// below [`StorageOptions::l0_stop`](crate::db::StorageOptions::l0_stop)
    /// files, or for the flush thread to flush a memtable. Nothing was
    /// written, and writes go on: retry the commit later.
    Stalled,
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Corruption {
                file,
                offset,
                detail,
            } => write!(
                f,
                "corruption in {} at offset {offset}: {detail}",
                file.display()
            ),
            Self::Io(_) => f.write_str("I/O error"),
            Self::Limit {
                what,
                max,
                found,
                location,
            } => {
                write!(
                    f,
                    "a {what} of {found} bytes is over the limit of {max} bytes"
                )?;
                match location {
                    Some(Location { file, offset }) => {
                        write!(f, ", in {} at offset {offset}", file.display())
                    }
                    None => Ok(()),
                }
            }
            Self::InvalidInput(input) => write!(f, "invalid input: {input}"),
            Self::Halted => f.write_str(
                "writes are halted after an earlier write or sync failed; reopen the database",
            ),
            Self::Locked(_) => {
                f.write_str("the database is open elsewhere: another handle holds its lock")
            }
            Self::Thread(_) => f.write_str("couldn't start a storage engine thread"),
            Self::Stalled => f.write_str(
                "a commit waited longer than stall_timeout for flushes or compactions to catch up",
            ),
        }
    }
}

impl Error for StorageError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Corruption { detail, .. } => detail.cause(),
            Self::Io(error) | Self::Locked(error) => Some(error),
            Self::Thread(error) => Some(error),
            Self::Limit { .. } | Self::InvalidInput(_) | Self::Halted | Self::Stalled => None,
        }
    }
}

/// A file and an offset in it: where a size over its limit was read.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Location {
    /// The file, as the engine named it to the
    /// [`Vfs`](softshell_platform::vfs::Vfs).
    pub file: PathBuf,
    /// The start of the record the size was read from.
    pub offset: u64,
}

/// What a [`StorageError::Limit`] measured.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Measure {
    /// A user key, against
    /// [`Limits::max_key_bytes`](softshell_core::limits::Limits::max_key_bytes).
    Key,
    /// A value, against
    /// [`Limits::max_document_bytes`](softshell_core::limits::Limits::max_document_bytes).
    Value,
    /// A write batch's encoded size, against the bound it was made with.
    Batch,
    /// A block of an SST file, compressed or not, against
    /// [`Limits::max_decompressed_bytes`](softshell_core::limits::Limits::max_decompressed_bytes).
    Block,
    /// A whole manifest file, against
    /// [`MAX_MANIFEST_BYTES`](crate::manifest::MAX_MANIFEST_BYTES).
    Manifest,
}

impl fmt::Display for Measure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Key => "key",
            Self::Value => "value",
            Self::Batch => "write batch",
            Self::Block => "table block",
            Self::Manifest => "manifest",
        })
    }
}

/// A binary file format of the engine, which a [`CorruptionDetail`] names.
///
/// `CURRENT`, a text file, reports its problems as a [`CurrentError`]
/// instead. New variants may come in any release.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Format {
    /// A write-ahead log (WAL) segment, `NNNNNN.wal`.
    Wal,
    /// A sorted string table (SST), `NNNNNN.sst`.
    Sst,
    /// A manifest, `MANIFEST-NNNNNN`: the log of version edits.
    Manifest,
    /// The `IDENTITY` file, which holds the database's ID.
    Identity,
}

impl Format {
    /// The format's magic bytes: at the start of a WAL segment's or a
    /// manifest's header, at the start of `IDENTITY`, and at the end of an
    /// SST file's footer.
    #[must_use]
    pub const fn magic(self) -> [u8; 4] {
        match self {
            Self::Wal => crate::wal::MAGIC,
            Self::Sst => crate::sst::MAGIC,
            Self::Manifest => crate::manifest::MAGIC,
            Self::Identity => crate::manifest::IDENTITY_MAGIC,
        }
    }

    /// The format version this build writes, and the only one it reads.
    #[must_use]
    pub const fn version(self) -> u32 {
        match self {
            Self::Wal => crate::wal::VERSION,
            Self::Sst => crate::sst::VERSION,
            Self::Manifest => crate::manifest::VERSION,
            Self::Identity => crate::manifest::IDENTITY_VERSION,
        }
    }
}

impl fmt::Display for Format {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Wal => "WAL segment",
            Self::Sst => "SST file",
            Self::Manifest => "manifest",
            Self::Identity => "IDENTITY file",
        })
    }
}

/// What is wrong with a file where a [`StorageError::Corruption`] says.
///
/// Its `Display` shows no byte of a key or a value, so it is safe to log.
/// New variants may be added in any release.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CorruptionDetail {
    /// The record framing is damaged where no crash could have torn it:
    /// what [`FramingErrorKind::Corruption`] reports.
    ///
    /// [`FramingErrorKind::Corruption`]: softshell_codec::framing::FramingErrorKind::Corruption
    Framing(Damage),
    /// The file holds no records, so not even its header.
    MissingHeader,
    /// A WAL segment's or a manifest's header, or `IDENTITY`, doesn't start
    /// with the format's magic bytes, or an SST file's footer doesn't end
    /// with them.
    BadMagic {
        /// The format the file should be in.
        format: Format,
    },
    /// The header, the footer, or `IDENTITY` gives a format version this
    /// build doesn't read.
    UnsupportedVersion {
        /// The format the file should be in.
        format: Format,
        /// The version the header gives.
        found: u32,
    },
    /// The header is cut short, or has bytes after its last field. The
    /// [`CoreError`]'s offset counts from the header record's first byte.
    MalformedHeader(CoreError),
    /// The header names another database: the file was copied from one.
    ForeignDatabase {
        /// This database's ID.
        expected: Id,
        /// The ID the header gives.
        found: Id,
    },
    /// A WAL segment's header gives another number than the one in its
    /// file name.
    WrongSegment {
        /// The number in the file name.
        expected: u64,
        /// The number the header gives.
        found: u64,
    },
    /// A record whose checksum matches isn't a valid write batch. Never
    /// [`BatchError::TooLarge`], which is a [`StorageError::Limit`].
    Batch(BatchError),
    /// A write batch doesn't start right after the batch before it, so a
    /// batch is missing, repeated, or out of order.
    SequenceGap {
        /// One more than the last sequence number before the batch.
        expected: u64,
        /// The batch's first sequence number.
        found: Sequence,
    },
    /// A part of an SST file doesn't decode, or breaks a rule of the
    /// format. Never [`SstError::TooLarge`], which is a
    /// [`StorageError::Limit`].
    Sst(SstError),
    /// A file of fixed size, `IDENTITY`, is cut short or has bytes after
    /// its last field. The [`CoreError`]'s offset counts from the file's
    /// first byte.
    MalformedFile(CoreError),
    /// `IDENTITY`'s checksum doesn't match the bytes before it.
    BadChecksum,
    /// `CURRENT` doesn't read as its format says.
    Current(CurrentError),
    /// A manifest record whose checksum matches isn't a valid version edit,
    /// or doesn't apply to the version before it, or the manifest as a
    /// whole leaves out something a database needs. Never
    /// [`ManifestError::TooLarge`], which is a [`StorageError::Limit`].
    Manifest(ManifestError),
    /// The file is missing, but the database needs it: `IDENTITY`, the
    /// manifest that `CURRENT` names, or an SST file the manifest lists;
    /// `CURRENT` itself when WAL segments or SST files show that the
    /// database was created; or the WAL segment the manifest's log number
    /// names when a later segment shows that it was created.
    MissingFile,
    /// The file reads as its format says, but isn't what the files that
    /// name it record, as [`Storage::check`](crate::db::Storage::check)
    /// finds: an SST file whose size, key range, or sequence range isn't
    /// what the manifest lists for it, or a manifest, the one `CURRENT`
    /// names, whose edits don't build the version that the open engine
    /// reads. The file was replaced, or the record of it is wrong.
    DiffersFromManifest,
}

impl CorruptionDetail {
    /// The error behind the detail, for [`Error::source`].
    fn cause(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::MalformedHeader(error) | Self::MalformedFile(error) => Some(error),
            Self::Batch(error) => Some(error),
            Self::Sst(error) => Some(error),
            Self::Current(error) => Some(error),
            Self::Manifest(error) => Some(error),
            Self::Framing(_)
            | Self::MissingHeader
            | Self::BadMagic { .. }
            | Self::UnsupportedVersion { .. }
            | Self::ForeignDatabase { .. }
            | Self::WrongSegment { .. }
            | Self::SequenceGap { .. }
            | Self::BadChecksum
            | Self::MissingFile
            | Self::DiffersFromManifest => None,
        }
    }
}

impl fmt::Display for CorruptionDetail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Framing(damage) => write!(f, "{damage}"),
            Self::MissingHeader => f.write_str("the file has no header record"),
            Self::BadMagic { format } => {
                let magic = format.magic();
                let magic = magic.escape_ascii();
                match format {
                    Format::Wal | Format::Manifest => write!(
                        f,
                        "the header doesn't start with `{magic}`, the magic of a {format}"
                    ),
                    Format::Sst => write!(
                        f,
                        "the footer doesn't end with `{magic}`, the magic of an {format}"
                    ),
                    Format::Identity => write!(
                        f,
                        "the file doesn't start with `{magic}`, the magic of an {format}"
                    ),
                }
            }
            Self::UnsupportedVersion { format, found } => write!(
                f,
                "{format} format version {found} is not supported; this build reads version {}",
                format.version()
            ),
            Self::MalformedHeader(_) => {
                f.write_str("the header record is malformed, at an offset within the record")
            }
            Self::ForeignDatabase { expected, found } => write!(
                f,
                "the file belongs to database {found}, not to this database, {expected}"
            ),
            Self::WrongSegment { expected, found } => write!(
                f,
                "the header names WAL segment {found}, but the file is segment {expected}"
            ),
            Self::Batch(_) => f.write_str("the record there isn't a valid write batch"),
            Self::SequenceGap { expected, found } => write!(
                f,
                "a write batch starts at sequence number {found}, not at {expected}, right after the batch before it"
            ),
            Self::Sst(_) => f.write_str("a part of the SST file isn't valid"),
            Self::MalformedFile(_) => {
                f.write_str("the file is cut short or runs long, at an offset within it")
            }
            Self::BadChecksum => f.write_str("the checksum doesn't match the bytes before it"),
            Self::Current(_) => f.write_str("the CURRENT file isn't valid"),
            Self::Manifest(_) => f.write_str("the manifest isn't valid there"),
            Self::MissingFile => f.write_str("the file is missing, and the database needs it"),
            Self::DiffersFromManifest => f.write_str(
                "the file isn't what the manifest records: its size, keys, or sequence numbers differ",
            ),
        }
    }
}

/// What a caller passed that the engine doesn't take, in a
/// [`StorageError::InvalidInput`].
///
/// New variants may be added in any release.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum InvalidInput {
    /// A write batch with no operations. The WAL never holds one, because
    /// it would change nothing and take no sequence number.
    EmptyBatch,
    /// A batch's sequence numbers would start at 0, which no operation
    /// has, or run past [`Sequence::MAX`].
    SequenceOutOfRange {
        /// The first sequence number given.
        first: Sequence,
        /// The batch's operations, each taking one number.
        count: usize,
    },
    /// A batch appended to a WAL segment doesn't start right after the
    /// segment's last batch.
    SequenceGap {
        /// One more than the segment's last sequence number.
        expected: Sequence,
        /// The first sequence number given.
        found: Sequence,
    },
    /// A batch applied to a memtable doesn't start after the last
    /// sequence number the memtable holds, so its versions could repeat
    /// or come before ones already there.
    SequenceNotAfter {
        /// The memtable's last sequence number.
        last: Sequence,
        /// The first sequence number given.
        found: Sequence,
    },
    /// A commit's [`SyncPolicy::Interval`](crate::commit::SyncPolicy::Interval)
    /// has a zero interval, which would sync without pause.
    /// [`SyncPolicy::Always`](crate::commit::SyncPolicy::Always) syncs
    /// before each commit returns.
    ZeroInterval,
    /// An entry added to an SST file doesn't come after the entry before
    /// it in internal-key order: an SST holds each version once, sorted.
    KeyNotAfter,
    /// An SST file was finished with no entries. Every SST holds at least
    /// one, so its smallest and largest keys exist.
    EmptyTable,
    /// A checkpoint's destination holds files or directories. A checkpoint
    /// writes only into an empty or missing directory, so it never mixes
    /// its files with another database's.
    DestinationNotEmpty,
}

impl fmt::Display for InvalidInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyBatch => f.write_str("a write batch with no operations"),
            Self::SequenceOutOfRange { first, count } => write!(
                f,
                "sequence numbers from {first} for {count} operations aren't all between 1 and {}",
                Sequence::MAX
            ),
            Self::SequenceGap { expected, found } => write!(
                f,
                "a write batch starts at sequence number {found}, not at {expected}, right after the segment's last batch"
            ),
            Self::SequenceNotAfter { last, found } => write!(
                f,
                "a write batch starts at sequence number {found}, which isn't after the memtable's last, {last}"
            ),
            Self::ZeroInterval => f.write_str("an interval sync policy with an interval of zero"),
            Self::KeyNotAfter => f.write_str(
                "an SST entry whose key doesn't come after the key of the entry before it",
            ),
            Self::EmptyTable => f.write_str("an SST file with no entries"),
            Self::DestinationNotEmpty => {
                f.write_str("the checkpoint's destination isn't an empty directory")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use softshell_core::error::Chain;

    use super::*;

    fn corruption(detail: CorruptionDetail) -> StorageError {
        StorageError::Corruption {
            file: PathBuf::from("db/000007.wal"),
            offset: 32_768,
            detail,
        }
    }

    #[test]
    fn corruption_names_the_file_the_offset_and_the_detail() {
        let id = |n| Id::from_u128(n);
        let cases = [
            (
                CorruptionDetail::Framing(Damage::BadChecksum),
                "corruption in db/000007.wal at offset 32768: the checksum doesn't match the fragment's type and payload",
            ),
            (
                CorruptionDetail::MissingHeader,
                "corruption in db/000007.wal at offset 32768: the file has no header record",
            ),
            (
                CorruptionDetail::BadMagic {
                    format: Format::Wal,
                },
                "corruption in db/000007.wal at offset 32768: the header doesn't start with `SWAL`, the magic of a WAL segment",
            ),
            (
                CorruptionDetail::UnsupportedVersion {
                    format: Format::Wal,
                    found: 2,
                },
                "corruption in db/000007.wal at offset 32768: WAL segment format version 2 is not supported; this build reads version 1",
            ),
            (
                CorruptionDetail::ForeignDatabase {
                    expected: id(1),
                    found: id(2),
                },
                "corruption in db/000007.wal at offset 32768: the file belongs to database 00000000000000000000000002, not to this database, 00000000000000000000000001",
            ),
            (
                CorruptionDetail::WrongSegment {
                    expected: 7,
                    found: 8,
                },
                "corruption in db/000007.wal at offset 32768: the header names WAL segment 8, but the file is segment 7",
            ),
            (
                CorruptionDetail::SequenceGap {
                    expected: 11,
                    found: Sequence::new(13).unwrap(),
                },
                "corruption in db/000007.wal at offset 32768: a write batch starts at sequence number 13, not at 11, right after the batch before it",
            ),
            (
                CorruptionDetail::BadMagic {
                    format: Format::Sst,
                },
                "corruption in db/000007.wal at offset 32768: the footer doesn't end with `SSST`, the magic of an SST file",
            ),
            (
                CorruptionDetail::UnsupportedVersion {
                    format: Format::Sst,
                    found: 9,
                },
                "corruption in db/000007.wal at offset 32768: SST file format version 9 is not supported; this build reads version 1",
            ),
        ];
        for (detail, expected) in cases {
            let err = corruption(detail);
            assert_eq!(err.to_string(), expected);
            assert!(err.source().is_none(), "{expected}");
        }
    }

    #[test]
    fn a_malformed_header_or_batch_keeps_its_cause() {
        let cut = CoreError::UnexpectedEnd {
            offset: 4,
            needed: 4,
            available: 1,
        };
        let err = corruption(CorruptionDetail::MalformedHeader(cut.clone()));
        assert_eq!(
            Chain::new(&err).to_string(),
            "corruption in db/000007.wal at offset 32768: the header record is malformed, at an offset within the record: unexpected end of input at offset 4: needed 4 bytes, 1 left"
        );

        let err = corruption(CorruptionDetail::Batch(BatchError::Malformed(cut.clone())));
        assert_eq!(
            Chain::new(&err).to_string(),
            "corruption in db/000007.wal at offset 32768: the record there isn't a valid write batch: the batch is malformed, at an offset within the record: unexpected end of input at offset 4: needed 4 bytes, 1 left"
        );

        let err = corruption(CorruptionDetail::Sst(SstError::Malformed {
            part: crate::sst::Part::Index,
            error: cut,
        }));
        assert_eq!(
            Chain::new(&err).to_string(),
            "corruption in db/000007.wal at offset 32768: a part of the SST file isn't valid: the index block is malformed, at an offset within its decompressed bytes: unexpected end of input at offset 4: needed 4 bytes, 1 left"
        );
    }

    #[test]
    fn io_errors_keep_the_vfs_error_as_their_source() {
        let vfs = softshell_platform::mem::MemVfs::new();
        let missing = softshell_platform::vfs::Vfs::open_read(&vfs, Path::new("nowhere"))
            .err()
            .unwrap();
        let err = StorageError::Io(missing);
        assert_eq!(err.to_string(), "I/O error");
        assert_eq!(
            err.source().map(ToString::to_string),
            Some("failed to open nowhere for reading".to_owned())
        );
    }

    #[test]
    fn limits_name_what_was_measured_and_where() {
        let err = StorageError::Limit {
            what: Measure::Key,
            max: 8192,
            found: 9000,
            location: None,
        };
        assert_eq!(
            err.to_string(),
            "a key of 9000 bytes is over the limit of 8192 bytes"
        );
        let err = StorageError::Limit {
            what: Measure::Value,
            max: 4096,
            found: 4097,
            location: Some(Location {
                file: PathBuf::from("db/000003.wal"),
                offset: 39,
            }),
        };
        assert_eq!(
            err.to_string(),
            "a value of 4097 bytes is over the limit of 4096 bytes, in db/000003.wal at offset 39"
        );
        let err = StorageError::Limit {
            what: Measure::Batch,
            max: 100,
            found: 101,
            location: None,
        };
        assert_eq!(
            err.to_string(),
            "a write batch of 101 bytes is over the limit of 100 bytes"
        );
        assert!(err.source().is_none());
        let err = StorageError::Limit {
            what: Measure::Block,
            max: 4096,
            found: 70_000,
            location: Some(Location {
                file: PathBuf::from("db/000012.sst"),
                offset: 1234,
            }),
        };
        assert_eq!(
            err.to_string(),
            "a table block of 70000 bytes is over the limit of 4096 bytes, in db/000012.sst at offset 1234"
        );
    }

    #[test]
    fn invalid_input_says_what_was_wrong() {
        let seq = |n| Sequence::new(n).unwrap();
        let cases = [
            (
                InvalidInput::EmptyBatch,
                "invalid input: a write batch with no operations",
            ),
            (
                InvalidInput::SequenceOutOfRange {
                    first: Sequence::ZERO,
                    count: 3,
                },
                "invalid input: sequence numbers from 0 for 3 operations aren't all between 1 and 72057594037927935",
            ),
            (
                InvalidInput::SequenceGap {
                    expected: seq(5),
                    found: seq(9),
                },
                "invalid input: a write batch starts at sequence number 9, not at 5, right after the segment's last batch",
            ),
            (
                InvalidInput::SequenceNotAfter {
                    last: seq(7),
                    found: seq(7),
                },
                "invalid input: a write batch starts at sequence number 7, which isn't after the memtable's last, 7",
            ),
            (
                InvalidInput::ZeroInterval,
                "invalid input: an interval sync policy with an interval of zero",
            ),
            (
                InvalidInput::KeyNotAfter,
                "invalid input: an SST entry whose key doesn't come after the key of the entry before it",
            ),
            (
                InvalidInput::EmptyTable,
                "invalid input: an SST file with no entries",
            ),
        ];
        for (input, expected) in cases {
            let err = StorageError::InvalidInput(input);
            assert_eq!(err.to_string(), expected);
            assert!(err.source().is_none());
        }
    }

    #[test]
    fn halted_says_to_reopen() {
        let err = StorageError::Halted;
        assert_eq!(
            err.to_string(),
            "writes are halted after an earlier write or sync failed; reopen the database"
        );
        assert!(err.source().is_none());
    }

    #[test]
    fn stalled_names_the_timeout() {
        let err = StorageError::Stalled;
        assert_eq!(
            err.to_string(),
            "a commit waited longer than stall_timeout for flushes or compactions to catch up"
        );
        assert!(err.source().is_none());
    }

    #[test]
    fn a_thread_error_keeps_the_os_error() {
        let err = StorageError::Thread(std::io::Error::other("out of threads"));
        assert_eq!(err.to_string(), "couldn't start a storage engine thread");
        assert_eq!(
            err.source().map(ToString::to_string),
            Some("out of threads".to_owned())
        );
    }

    #[test]
    fn errors_cross_threads() {
        fn assert_send_sync<T: Send + Sync + 'static>() {}
        assert_send_sync::<StorageError>();
    }
}
