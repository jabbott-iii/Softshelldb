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

//! The write-ahead log (WAL): numbered segment files that record every
//! write batch before the memtable holds it, so a crash loses no batch
//! that was synced (format version 1).
//!
//! A segment, `NNNNNN.wal`, is a framed file
//! ([`softshell_codec::framing`]): 32 KiB blocks of checksummed fragments,
//! so a torn write (a write cut short by a crash) damages only the records
//! it touched. Its first record is the header, and each record after it is
//! one batch, as [`WriteBatch::encode`] writes it:
//!
//! ```text
//! segment := header_record batch_record*
//! header  := magic "SWAL" (4 bytes), format version u32 LE (1),
//!            database ID (16 bytes, big-endian), segment number u64 LE
//! ```
//!
//! [`SegmentWriter`] creates a segment and appends batches to it.
//! [`Replayer`] reads segments back in order and checks that each belongs
//! to this database, has the number its file name gives, and holds batches
//! whose sequence numbers follow one another with no gap, across segments
//! too. Damage of the kind a crash leaves, at the end of the newest
//! segment, is a [`TornTail`]: replay ends there, and the caller starts a
//! new segment instead of appending after it. Any other damage is a
//! [`StorageError::Corruption`], because there is no mode that skips
//! records.

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};

use softshell_codec::framing::{self, FilePosition, FramingError, FramingErrorKind};
use softshell_core::bytes::ByteReader;
use softshell_core::id::Id;
use softshell_core::limits::Limits;
use softshell_core::log;
use softshell_platform::vfs::{Vfs, WritableFile};

use crate::batch::{BatchError, WriteBatch};
use crate::error::{CorruptionDetail, Format, InvalidInput, Location, Measure, StorageError};
use crate::key::Sequence;

/// The magic bytes that start a segment's header.
pub const MAGIC: [u8; 4] = *b"SWAL";

/// The format version this build writes, and the only one it reads.
pub const VERSION: u32 = 1;

/// The size of a segment's header record.
pub const SEGMENT_HEADER_BYTES: usize = 32;

/// The file name of segment `number`: the number in at least six decimal
/// digits, then `.wal`, such as `000042.wal`.
#[must_use]
pub fn segment_name(number: u64) -> String {
    format!("{number:06}.wal")
}

/// What a segment's header says: which database and which segment it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SegmentHeader {
    /// The database's ID, from its `IDENTITY` file.
    pub database: Id,
    /// The segment's number, which its file name also gives.
    pub number: u64,
}

impl SegmentHeader {
    /// The header record: the magic, the version, the database ID, and the
    /// segment number.
    #[must_use]
    pub fn encode(&self) -> [u8; SEGMENT_HEADER_BYTES] {
        let mut header = [0; SEGMENT_HEADER_BYTES];
        let fields = MAGIC
            .into_iter()
            .chain(VERSION.to_le_bytes())
            .chain(self.database.to_bytes())
            .chain(self.number.to_le_bytes());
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
    ///   a field does, or bytes follow the segment number.
    pub fn decode(record: &[u8]) -> Result<Self, CorruptionDetail> {
        let mut r = ByteReader::new(record);
        let magic: [u8; 4] = r.read_array().map_err(CorruptionDetail::MalformedHeader)?;
        if magic != MAGIC {
            return Err(CorruptionDetail::BadMagic {
                format: Format::Wal,
            });
        }
        let version = r.read_u32_le().map_err(CorruptionDetail::MalformedHeader)?;
        if version != VERSION {
            return Err(CorruptionDetail::UnsupportedVersion {
                format: Format::Wal,
                found: version,
            });
        }
        let database = Id::from_bytes(r.read_array().map_err(CorruptionDetail::MalformedHeader)?);
        let number = r.read_u64_le().map_err(CorruptionDetail::MalformedHeader)?;
        r.finish().map_err(CorruptionDetail::MalformedHeader)?;
        Ok(Self { database, number })
    }
}

/// Appends write batches to one new segment.
///
/// [`create`](Self::create) makes the file, writes its header, and syncs
/// the directory, so the file's name is durable before any batch in it is
/// synced. Each [`append`](Self::append) writes its batch's record to the
/// file in one call, keeping no bytes back, and [`sync`](Self::sync) makes
/// everything appended so far durable.
///
/// After any error from `append` or `sync`, how much of the segment
/// reached the file, or the disk, is unknown: stop using the writer and
/// halt writes, never retry (ADR-0011, a failed sync halts writes).
///
/// ```
/// use std::collections::BTreeSet;
/// use std::path::Path;
///
/// use softshell_core::id::Id;
/// use softshell_core::limits::Limits;
/// use softshell_platform::mem::MemVfs;
/// use softshell_platform::vfs::Vfs;
/// use softshell_storage::batch::WriteBatch;
/// use softshell_storage::key::Sequence;
/// use softshell_storage::wal::{Replayer, SegmentHeader, SegmentWriter};
///
/// let vfs = MemVfs::new();
/// let dir = Path::new("db");
/// vfs.create_dir_all(dir)?;
/// let limits = Limits::default();
/// let database = Id::from_u128(7);
///
/// let mut segment = SegmentWriter::create(&vfs, dir, SegmentHeader { database, number: 3 })?;
/// let mut batch = WriteBatch::new(1 << 20, &limits);
/// batch.put(b"tide", b"high")?;
/// batch.delete(b"moon")?;
/// let first = Sequence::new(1).ok_or("out of range")?;
/// segment.append(first, &batch)?;
/// segment.sync()?;
///
/// let mut replayer = Replayer::new(database, Sequence::ZERO, limits);
/// let mut replayed = Vec::new();
/// let torn = replayer.replay(&vfs, dir, &BTreeSet::from([3]), |first, batch| {
///     replayed.push((first, batch));
///     Ok(())
/// })?;
/// assert_eq!(torn, None);
/// assert_eq!(replayed, [(first, batch)]);
/// assert_eq!(replayer.last_sequence().get(), 2);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct SegmentWriter {
    /// The segment file, open for appending.
    file: Box<dyn WritableFile>,
    /// Its path.
    path: PathBuf,
    /// Its number.
    number: u64,
    /// Where the next record starts, for the framing.
    framing: framing::Writer,
    /// The sequence number of the last operation appended, if any.
    last: Option<Sequence>,
}

impl SegmentWriter {
    /// Creates segment `header.number` in `dir`, writes its header, and
    /// syncs `dir`. The header itself is durable after the first
    /// [`sync`](Self::sync).
    ///
    /// # Errors
    ///
    /// [`StorageError::Io`] when the file already exists or can't be
    /// created, or the write or the directory sync fails.
    pub fn create(vfs: &dyn Vfs, dir: &Path, header: SegmentHeader) -> Result<Self, StorageError> {
        let path = dir.join(segment_name(header.number));
        let file = vfs.create_new(&path).map_err(StorageError::Io)?;
        let mut writer = Self {
            file,
            path,
            number: header.number,
            framing: framing::Writer::new(),
            last: None,
        };
        writer.write_record(&header.encode())?;
        vfs.sync_dir(dir).map_err(StorageError::Io)?;
        Ok(writer)
    }

    /// Appends `batch`, its operations numbered from `first`. After the
    /// segment's first batch, `first` must be one more than the last
    /// operation's number before it.
    ///
    /// # Errors
    ///
    /// - [`InvalidInput::EmptyBatch`] for a batch with no operations.
    /// - [`InvalidInput::SequenceOutOfRange`] when `first` is
    ///   [`Sequence::ZERO`] or the batch's numbers would pass
    ///   [`Sequence::MAX`].
    /// - [`InvalidInput::SequenceGap`] when `first` doesn't follow the
    ///   segment's last batch.
    /// - [`StorageError::Io`] when the write fails.
    ///
    /// Nothing is written after an `InvalidInput` error.
    pub fn append(&mut self, first: Sequence, batch: &WriteBatch) -> Result<(), StorageError> {
        if let Some(last) = self.last {
            match last.checked_add(1) {
                Some(expected) if expected == first => {}
                Some(expected) => {
                    return Err(StorageError::InvalidInput(InvalidInput::SequenceGap {
                        expected,
                        found: first,
                    }));
                }
                None => {
                    return Err(StorageError::InvalidInput(
                        InvalidInput::SequenceOutOfRange {
                            first,
                            count: batch.len(),
                        },
                    ));
                }
            }
        }
        let record = batch.encode(first)?;
        self.write_record(&record)?;
        self.last = batch.last_sequence(first);
        Ok(())
    }

    /// Makes every byte appended so far durable, with
    /// [`WritableFile::sync_data`].
    ///
    /// # Errors
    ///
    /// [`StorageError::Io`] when the sync fails. Never retry it.
    pub fn sync(&mut self) -> Result<(), StorageError> {
        self.file.sync_data().map_err(StorageError::Io)
    }

    /// The segment's number.
    #[must_use]
    pub const fn number(&self) -> u64 {
        self.number
    }

    /// The segment file's path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The bytes written to the segment so far, its header included.
    pub(crate) fn offset(&self) -> u64 {
        self.framing.offset()
    }

    /// Frames `record` and writes it, with any padding before it, in one
    /// call.
    fn write_record(&mut self, record: &[u8]) -> Result<(), StorageError> {
        let mut framed = Vec::new();
        // A batch's encoding is at most `MAX_BATCH_BYTES`, which is the
        // framing's limit, so this never fails.
        self.framing
            .append(record, &mut framed)
            .map_err(|err| StorageError::Limit {
                what: Measure::Batch,
                max: u64::try_from(framing::MAX_RECORD_BYTES).unwrap_or(u64::MAX),
                found: u64::try_from(err.found()).unwrap_or(u64::MAX),
                location: None,
            })?;
        self.file.append(&framed).map_err(StorageError::Io)
    }
}

impl fmt::Debug for SegmentWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SegmentWriter")
            .field("path", &self.path)
            .field("number", &self.number)
            .field("offset", &self.framing.offset())
            .field("last", &self.last)
            .finish_non_exhaustive()
    }
}

/// Where replay stopped at a torn tail: damage of the kind a crash leaves,
/// in the last block of the newest segment. The bytes from `offset` on
/// were never synced, or a write was cut short there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TornTail {
    /// The segment's number.
    pub segment: u64,
    /// Where the whole records end, and the dropped bytes start.
    pub offset: u64,
    /// How many bytes replay dropped: the file's length minus `offset`.
    pub bytes: u64,
}

/// Reads WAL segments in order, checking each one, and hands each batch to
/// the caller.
///
/// A replayer is made with the database's ID and `after`, the last
/// sequence number that is already in a sorted file (the manifest's
/// `last_sequence`, or [`Sequence::ZERO`] for a new database). The first
/// batch must then start at `after + 1`, and each batch right after the
/// one before it, across segments too, so a missing, repeated, or
/// reordered batch is corruption, not a silent gap.
///
/// It reads each segment whole into memory, one at a time. A record of a
/// segment is at most 64 MiB, and every length in it is checked against
/// the replayer's [`Limits`] and the bytes that remain before anything is
/// allocated (ADR-0017).
#[derive(Clone, Debug)]
pub struct Replayer {
    /// This database's ID, which every segment's header must give.
    database: Id,
    /// The limits each batch is read under.
    limits: Limits,
    /// The last sequence number replayed, or `after` before the first.
    last: Sequence,
    /// Whether the next batch must start right after `last`. Only
    /// [`forget_anchor`](Self::forget_anchor) clears it, until a batch is
    /// read.
    anchored: bool,
}

impl Replayer {
    /// A replayer for the database `database`, whose batches start right
    /// after `after`, read under `limits`.
    #[must_use]
    pub const fn new(database: Id, after: Sequence, limits: Limits) -> Self {
        Self {
            database,
            limits,
            last: after,
            anchored: true,
        }
    }

    /// Lets the next batch start at any sequence number, as the first of a
    /// log whose earlier batches are unknown. `Storage::check` reads the
    /// live segments of an open database this way after a segment it
    /// couldn't read, so one damaged or deleted segment isn't reported
    /// again as a gap in the next.
    pub(crate) const fn forget_anchor(&mut self) {
        self.anchored = false;
    }

    /// The last sequence number replayed so far, or `after` before the
    /// first batch.
    #[must_use]
    pub const fn last_sequence(&self) -> Sequence {
        self.last
    }

    /// Reads the segments numbered `segments` in `dir`, in order, and
    /// calls `apply` with each batch and its first sequence number. The
    /// highest number is the newest segment, where damage of the kind a
    /// crash leaves is a torn tail; it is logged at `warn`.
    ///
    /// Returns `None` when every segment read to its end, or the torn
    /// tail that ended the newest one.
    ///
    /// # Errors
    ///
    /// - [`StorageError::Io`] when a segment can't be read.
    /// - The errors of [`read_segment`](Self::read_segment), and any error
    ///   `apply` returns, which stops the replay.
    pub fn replay(
        &mut self,
        vfs: &dyn Vfs,
        dir: &Path,
        segments: &BTreeSet<u64>,
        mut apply: impl FnMut(Sequence, WriteBatch) -> Result<(), StorageError>,
    ) -> Result<Option<TornTail>, StorageError> {
        let newest = segments.last().copied();
        for &number in segments {
            let path = dir.join(segment_name(number));
            let bytes = read_file(vfs, &path)?;
            let position = if Some(number) == newest {
                FilePosition::Last
            } else {
                FilePosition::Earlier
            };
            if let Some(torn) = self.read_segment(&path, number, &bytes, position, &mut apply)? {
                log::warn!(
                    "WAL segment {} ends in a torn tail at offset {}: replay dropped its last {} bytes",
                    path.display(),
                    torn.offset,
                    torn.bytes
                );
                return Ok(Some(torn));
            }
        }
        Ok(None)
    }

    /// Reads one segment, numbered `number`, whose whole contents are
    /// `bytes`, read from `path`, at `position` among the log's segments.
    /// Calls `apply` with each batch and its first sequence number, in
    /// order.
    ///
    /// Returns `None` when the segment read to its end, or the torn tail
    /// that ended it, which only a [`FilePosition::Last`] segment can
    /// have. An empty newest segment, which a crash right after its
    /// creation leaves, is a torn tail of 0 bytes at offset 0.
    ///
    /// # Errors
    ///
    /// [`StorageError::Corruption`] at the first problem, with the offset
    /// of the damaged fragment or of the record that doesn't decode:
    ///
    /// - [`CorruptionDetail::Framing`] for damage to the framing that
    ///   isn't a torn tail.
    /// - [`CorruptionDetail::MissingHeader`] for an empty segment that
    ///   isn't the newest.
    /// - [`CorruptionDetail::BadMagic`],
    ///   [`CorruptionDetail::UnsupportedVersion`], and
    ///   [`CorruptionDetail::MalformedHeader`] from
    ///   [`SegmentHeader::decode`].
    /// - [`CorruptionDetail::ForeignDatabase`] when the header names
    ///   another database, and [`CorruptionDetail::WrongSegment`] when it
    ///   names another segment number.
    /// - [`CorruptionDetail::Batch`] for a batch record that
    ///   [`WriteBatch::decode`] rejects, and
    ///   [`CorruptionDetail::SequenceGap`] for one that doesn't start
    ///   right after the last batch before it.
    ///
    /// [`StorageError::Limit`] for a key or value longer than the
    /// replayer's limits allow, with the record's location. And any error
    /// `apply` returns. Batches before the error have been applied.
    pub fn read_segment(
        &mut self,
        path: &Path,
        number: u64,
        bytes: &[u8],
        position: FilePosition,
        mut apply: impl FnMut(Sequence, WriteBatch) -> Result<(), StorageError>,
    ) -> Result<Option<TornTail>, StorageError> {
        let mut reader = framing::Reader::new(bytes, position);
        let header = match reader.next() {
            Some(Ok(record)) => {
                SegmentHeader::decode(&record).map_err(|detail| corruption(path, 0, detail))?
            }
            Some(Err(err)) => return stop(path, number, bytes, &reader, &err),
            // Only an empty file holds no record and no damage.
            None => {
                return match position {
                    FilePosition::Last => Ok(Some(TornTail {
                        segment: number,
                        offset: 0,
                        bytes: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                    })),
                    FilePosition::Earlier => {
                        Err(corruption(path, 0, CorruptionDetail::MissingHeader))
                    }
                };
            }
        };
        if header.database != self.database {
            return Err(corruption(
                path,
                0,
                CorruptionDetail::ForeignDatabase {
                    expected: self.database,
                    found: header.database,
                },
            ));
        }
        if header.number != number {
            return Err(corruption(
                path,
                0,
                CorruptionDetail::WrongSegment {
                    expected: number,
                    found: header.number,
                },
            ));
        }
        loop {
            let offset = reader.offset();
            match reader.next() {
                None => return Ok(None),
                Some(Err(err)) => return stop(path, number, bytes, &reader, &err),
                Some(Ok(record)) => self.replay_batch(path, offset, &record, &mut apply)?,
            }
        }
    }

    /// Decodes the batch `record`, which starts at `offset` in `path`,
    /// checks its sequence numbers, and hands it to `apply`.
    fn replay_batch(
        &mut self,
        path: &Path,
        offset: u64,
        record: &[u8],
        apply: &mut impl FnMut(Sequence, WriteBatch) -> Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        let (first, batch) = WriteBatch::decode(record, &self.limits)
            .map_err(|err| batch_error(path, offset, err))?;
        // `Sequence::MAX` is below `u64::MAX`, so this never saturates.
        let expected = self.last.get().saturating_add(1);
        if self.anchored && first.get() != expected {
            return Err(corruption(
                path,
                offset,
                CorruptionDetail::SequenceGap {
                    expected,
                    found: first,
                },
            ));
        }
        // `decode` returns only batches whose numbers fit.
        let last = batch.last_sequence(first).ok_or_else(|| {
            corruption(
                path,
                offset,
                CorruptionDetail::Batch(BatchError::SequenceOutOfRange {
                    first: first.get(),
                    count: u32::try_from(batch.len()).unwrap_or(u32::MAX),
                }),
            )
        })?;
        apply(first, batch)?;
        self.last = last;
        self.anchored = true;
        Ok(())
    }
}

/// The whole contents of the file at `path`.
pub(crate) fn read_file(vfs: &dyn Vfs, path: &Path) -> Result<Vec<u8>, StorageError> {
    let file = vfs.open_read(path).map_err(StorageError::Io)?;
    // A `u64` always fits the `usize` of the 64-bit targets (ADR-0006).
    let len = usize::try_from(file.len()).unwrap_or(usize::MAX);
    let mut bytes = vec![0; len];
    file.read_exact_at(0, &mut bytes)
        .map_err(StorageError::Io)?;
    Ok(bytes)
}

/// How a segment's replay ends at the framing error `err`: a torn tail
/// after the records `reader` returned, or corruption.
fn stop(
    path: &Path,
    number: u64,
    bytes: &[u8],
    reader: &framing::Reader<'_>,
    err: &FramingError,
) -> Result<Option<TornTail>, StorageError> {
    match err.kind() {
        FramingErrorKind::TornTail(_) => {
            let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
            Ok(Some(TornTail {
                segment: number,
                offset: reader.offset(),
                bytes: len.saturating_sub(reader.offset()),
            }))
        }
        FramingErrorKind::Corruption(damage) => Err(corruption(
            path,
            err.offset(),
            CorruptionDetail::Framing(damage.clone()),
        )),
    }
}

/// A batch record's error, at `offset` in `path`: a limit error for a key
/// or value too long, and corruption for anything else.
fn batch_error(path: &Path, offset: u64, err: BatchError) -> StorageError {
    match err {
        BatchError::TooLarge {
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
        err @ (BatchError::Malformed(_)
        | BatchError::Empty
        | BatchError::SequenceOutOfRange { .. }
        | BatchError::UnknownKind { .. }) => corruption(path, offset, CorruptionDetail::Batch(err)),
    }
}

/// The corruption `detail` at `offset` in `path`.
fn corruption(path: &Path, offset: u64, detail: CorruptionDetail) -> StorageError {
    StorageError::Corruption {
        file: path.to_path_buf(),
        offset,
        detail,
    }
}
