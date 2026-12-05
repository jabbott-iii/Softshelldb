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

//! Write batches: puts and deletes that commit together, and their
//! encoding as one record of the write-ahead log (WAL).
//!
//! A [`WriteBatch`] keeps its operations encoded as the WAL stores them, so
//! appending it to the WAL copies its bytes once. A batch record is:
//!
//! ```text
//! batch     := first sequence u64 LE, operation count u32 LE, operation*
//! operation := kind u8, key length varint, key, [value length varint, value]
//! ```
//!
//! The kind is [`ValueKind::Put`] (1), which has a value, or
//! [`ValueKind::Delete`] (0), which doesn't. The operations take the
//! sequence numbers from the first one up, in order, so a later operation
//! on the same key wins.
//!
//! [`WriteBatch::decode`] reads a record from a file, which may be
//! damaged, so it checks every size before it allocates and accepts only
//! what [`WriteBatch::encode`] writes.

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

#[cfg(test)]
mod tests;

use std::error::Error;
use std::fmt;
use std::iter::FusedIterator;
use std::num::NonZeroUsize;

use softshell_codec::framing::MAX_RECORD_BYTES;
use softshell_core::bytes::{ByteReader, ByteWriter};
use softshell_core::error::CoreError;
use softshell_core::limits::Limits;
use softshell_core::varint;

use crate::error::{InvalidInput, Measure, StorageError};
use crate::key::{Sequence, ValueKind};

/// The bytes before a batch's operations: the first sequence number and
/// the operation count.
pub const BATCH_HEADER_BYTES: usize = 12;

/// The largest encoded batch: [`MAX_RECORD_BYTES`], 64 MiB, the largest
/// record the WAL's framing holds.
pub const MAX_BATCH_BYTES: usize = MAX_RECORD_BYTES;

/// The fewest bytes an operation takes: a delete of an empty key, its kind
/// and a key length of 0.
const MIN_OPERATION_BYTES: NonZeroUsize = NonZeroUsize::MIN.saturating_add(1);

/// One operation of a [`WriteBatch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Op<'a> {
    /// Sets `key` to `value`.
    Put {
        /// The user key.
        key: &'a [u8],
        /// The value.
        value: &'a [u8],
    },
    /// Removes `key`, with a tombstone.
    Delete {
        /// The user key.
        key: &'a [u8],
    },
}

impl<'a> Op<'a> {
    /// The user key the operation changes.
    #[must_use]
    pub const fn key(&self) -> &'a [u8] {
        match *self {
            Self::Put { key, .. } | Self::Delete { key } => key,
        }
    }

    /// The value a put sets, or `None` for a delete.
    #[must_use]
    pub const fn value(&self) -> Option<&'a [u8]> {
        match *self {
            Self::Put { value, .. } => Some(value),
            Self::Delete { .. } => None,
        }
    }

    /// Whether the operation writes a value or a tombstone.
    #[must_use]
    pub const fn kind(&self) -> ValueKind {
        match self {
            Self::Put { .. } => ValueKind::Put,
            Self::Delete { .. } => ValueKind::Delete,
        }
    }
}

/// Puts and deletes, in order, that commit together: all of them or none.
///
/// A batch is made with its bounds: the most bytes its encoding may take,
/// and the [`Limits`] its keys and values must fit. [`put`](Self::put) and
/// [`delete`](Self::delete) refuse an operation that would pass them, and
/// leave the batch as it was, so every batch can be written to the WAL and
/// read back under the same limits.
///
/// Two batches are equal when they hold the same operations in the same
/// order, whatever their bounds.
///
/// ```
/// use softshell_core::limits::Limits;
/// use softshell_storage::batch::{Op, WriteBatch};
/// use softshell_storage::error::{Measure, StorageError};
/// use softshell_storage::key::Sequence;
///
/// let limits = Limits::default();
/// let mut batch = WriteBatch::new(1024, &limits);
/// batch.put(b"tide", b"high")?;
/// batch.delete(b"moon")?;
/// assert_eq!(batch.len(), 2);
///
/// // Too big for the batch's bound: refused, and the batch is unchanged.
/// let err = batch.put(b"wave", &[0; 1024]).unwrap_err();
/// assert!(matches!(err, StorageError::Limit { what: Measure::Batch, max: 1024, .. }));
/// assert_eq!(batch.len(), 2);
///
/// // The record the WAL stores, and back.
/// let first = Sequence::new(41).ok_or("out of range")?;
/// let record = batch.encode(first)?;
/// assert_eq!(record.len(), batch.encoded_len());
/// let (read_first, read) = WriteBatch::decode(&record, &limits)?;
/// assert_eq!((read_first, &read), (first, &batch));
/// assert_eq!(read.last_sequence(read_first).map(Sequence::get), Some(42));
/// let ops: Vec<Op<'_>> = read.iter().collect();
/// assert_eq!(ops, [Op::Put { key: b"tide", value: b"high" }, Op::Delete { key: b"moon" }]);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone)]
pub struct WriteBatch {
    /// The operations, encoded as the WAL stores them.
    ops: ByteWriter,
    /// How many operations `ops` holds.
    count: u32,
    /// The most bytes [`encoded_len`](Self::encoded_len) may reach.
    max_bytes: usize,
    /// The longest key an operation may have.
    max_key_bytes: usize,
    /// The longest value a put may have.
    max_value_bytes: usize,
}

impl WriteBatch {
    /// An empty batch whose encoding may grow to `max_bytes`, or to
    /// [`MAX_BATCH_BYTES`] if that is smaller, with keys of at most
    /// `limits.max_key_bytes` and values of at most
    /// `limits.max_document_bytes`.
    #[must_use]
    pub fn new(max_bytes: usize, limits: &Limits) -> Self {
        Self {
            ops: ByteWriter::new(),
            count: 0,
            max_bytes: max_bytes.min(MAX_BATCH_BYTES),
            max_key_bytes: limits.max_key_bytes,
            max_value_bytes: limits.max_document_bytes,
        }
    }

    /// Adds a put of `value` at `key`.
    ///
    /// # Errors
    ///
    /// [`StorageError::Limit`] when the key or the value is longer than
    /// the batch's limits allow, or the batch's encoding would pass its
    /// bound. The batch is then unchanged.
    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), StorageError> {
        self.push(Op::Put { key, value })
    }

    /// Adds a delete of `key`.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put).
    pub fn delete(&mut self, key: &[u8]) -> Result<(), StorageError> {
        self.push(Op::Delete { key })
    }

    /// Adds `op`.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put).
    pub fn push(&mut self, op: Op<'_>) -> Result<(), StorageError> {
        let key = op.key();
        check_len(Measure::Key, key.len(), self.max_key_bytes)?;
        let value = op.value();
        if let Some(value) = value {
            check_len(Measure::Value, value.len(), self.max_value_bytes)?;
        }
        let total = operation_bytes(key.len(), value.map(<[u8]>::len))
            .and_then(|bytes| self.encoded_len().checked_add(bytes));
        let count = self.count.checked_add(1);
        let (Some(total), Some(count)) = (total, count) else {
            return Err(too_large(Measure::Batch, self.max_bytes, usize::MAX));
        };
        check_len(Measure::Batch, total, self.max_bytes)?;
        self.ops.write_u8(op.kind().to_byte());
        varint::write_len(&mut self.ops, key.len());
        self.ops.write_bytes(key);
        if let Some(value) = value {
            varint::write_len(&mut self.ops, value.len());
            self.ops.write_bytes(value);
        }
        self.count = count;
        Ok(())
    }

    /// The number of operations.
    #[must_use]
    pub fn len(&self) -> usize {
        // A `u32` always fits the `usize` of the 64-bit targets (ADR-0006).
        usize::try_from(self.count).unwrap_or(usize::MAX)
    }

    /// Whether the batch has no operations.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The bytes the batch's record takes: [`BATCH_HEADER_BYTES`] and its
    /// operations.
    #[must_use]
    pub const fn encoded_len(&self) -> usize {
        // At most `MAX_BATCH_BYTES`, so it never saturates.
        BATCH_HEADER_BYTES.saturating_add(self.ops.len())
    }

    /// The operations, in order.
    #[must_use]
    pub fn iter(&self) -> Ops<'_> {
        Ops {
            reader: ByteReader::new(self.ops.as_slice()),
            remaining: self.count,
        }
    }

    /// The sequence number of the last operation, when the first is
    /// `first`. `None` when the batch is empty, `first` is
    /// [`Sequence::ZERO`], or the numbers would pass [`Sequence::MAX`]:
    /// exactly when [`encode`](Self::encode) refuses `first`.
    #[must_use]
    pub const fn last_sequence(&self, first: Sequence) -> Option<Sequence> {
        last_sequence(first, self.count)
    }

    /// The batch's WAL record, with its operations numbered from `first`.
    ///
    /// # Errors
    ///
    /// - [`InvalidInput::EmptyBatch`] when the batch has no operations.
    /// - [`InvalidInput::SequenceOutOfRange`] when `first` is
    ///   [`Sequence::ZERO`], or the last operation's number would pass
    ///   [`Sequence::MAX`].
    pub fn encode(&self, first: Sequence) -> Result<Vec<u8>, StorageError> {
        if self.is_empty() {
            return Err(StorageError::InvalidInput(InvalidInput::EmptyBatch));
        }
        if self.last_sequence(first).is_none() {
            return Err(StorageError::InvalidInput(
                InvalidInput::SequenceOutOfRange {
                    first,
                    count: self.len(),
                },
            ));
        }
        let mut record = Vec::with_capacity(self.encoded_len());
        record.extend_from_slice(&first.get().to_le_bytes());
        record.extend_from_slice(&self.count.to_le_bytes());
        record.extend_from_slice(self.ops.as_slice());
        Ok(record)
    }

    /// Reads a batch record, as [`encode`](Self::encode) writes it, and
    /// returns its first sequence number and its operations. The batch's
    /// bounds are [`MAX_BATCH_BYTES`] and `limits`.
    ///
    /// It checks the operation count against the bytes that remain, two at
    /// least for each, and each length against its limit and the bytes
    /// that remain, before it allocates. It allocates once, no more than
    /// the record's length.
    ///
    /// # Errors
    ///
    /// The first problem it finds, in record order, as a [`BatchError`].
    pub fn decode(record: &[u8], limits: &Limits) -> Result<(Sequence, Self), BatchError> {
        let mut r = ByteReader::new(record);
        let first = r.read_u64_le().map_err(BatchError::Malformed)?;
        let count = r.read_u32_le().map_err(BatchError::Malformed)?;
        if count == 0 {
            return Err(BatchError::Empty);
        }
        let Some(start) = Sequence::new(first).filter(|&s| last_sequence(s, count).is_some())
        else {
            return Err(BatchError::SequenceOutOfRange { first, count });
        };
        r.check_count(u64::from(count), MIN_OPERATION_BYTES)
            .map_err(BatchError::Malformed)?;
        // The two reads above took exactly the header's bytes.
        let ops = record.get(BATCH_HEADER_BYTES..).unwrap_or_default();
        for _ in 0..count {
            read_op(&mut r, limits.max_key_bytes, limits.max_document_bytes)?;
        }
        r.finish().map_err(BatchError::Malformed)?;
        let mut batch = Self::new(MAX_BATCH_BYTES, limits);
        batch.ops.write_bytes(ops);
        batch.count = count;
        Ok((start, batch))
    }
}

impl PartialEq for WriteBatch {
    fn eq(&self, other: &Self) -> bool {
        self.count == other.count && self.ops.as_slice() == other.ops.as_slice()
    }
}

impl Eq for WriteBatch {}

impl fmt::Debug for WriteBatch {
    /// Shows the operation count and the encoded size, never a key or a
    /// value.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WriteBatch")
            .field("len", &self.count)
            .field("encoded_len", &self.encoded_len())
            .field("max_bytes", &self.max_bytes)
            .finish_non_exhaustive()
    }
}

impl<'a> IntoIterator for &'a WriteBatch {
    type Item = Op<'a>;
    type IntoIter = Ops<'a>;

    fn into_iter(self) -> Ops<'a> {
        self.iter()
    }
}

/// The operations of a [`WriteBatch`], in order, from
/// [`WriteBatch::iter`].
#[derive(Clone, Debug)]
pub struct Ops<'a> {
    /// The encoded operations not yet returned.
    reader: ByteReader<'a>,
    /// How many there are.
    remaining: u32,
}

impl<'a> Iterator for Ops<'a> {
    type Item = Op<'a>;

    fn next(&mut self) -> Option<Op<'a>> {
        self.remaining = self.remaining.checked_sub(1)?;
        let op = read_op(&mut self.reader, usize::MAX, usize::MAX)
            .expect("a `WriteBatch` holds only operations that `push` wrote or `decode` checked");
        Some(op)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = usize::try_from(self.remaining).unwrap_or(usize::MAX);
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for Ops<'_> {}

impl FusedIterator for Ops<'_> {}

/// Why a batch record doesn't decode, from [`WriteBatch::decode`].
///
/// Offsets count from the record's first byte. Its `Display` shows no byte
/// of a key or a value, so it is safe to log. New variants may be added in
/// any release.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BatchError {
    /// The record ends before a field does, a length isn't a canonical
    /// varint, or bytes follow the last operation. The [`CoreError`] says
    /// which, and where.
    Malformed(CoreError),
    /// The operation count is 0; [`WriteBatch::encode`] never writes an
    /// empty batch.
    Empty,
    /// The first sequence number is 0, or the last operation's would pass
    /// [`Sequence::MAX`].
    SequenceOutOfRange {
        /// The first sequence number the record gives.
        first: u64,
        /// The operation count the record gives.
        count: u32,
    },
    /// An operation's kind is neither 0 (delete) nor 1 (put).
    UnknownKind {
        /// The offset of the kind byte.
        offset: u64,
        /// The kind byte.
        found: u8,
    },
    /// A key or a value is longer than its limit allows.
    TooLarge {
        /// The offset of the length's varint.
        offset: u64,
        /// A key or a value.
        what: Measure,
        /// The limit.
        max: u64,
        /// The length the record gives.
        found: u64,
    },
}

impl BatchError {
    /// Whether this is [`BatchError::TooLarge`], the one error a larger
    /// limit would avoid.
    #[must_use]
    pub const fn is_limit(&self) -> bool {
        matches!(self, Self::TooLarge { .. })
    }
}

impl fmt::Display for BatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(_) => {
                f.write_str("the batch is malformed, at an offset within the record")
            }
            Self::Empty => f.write_str("the batch has no operations"),
            Self::SequenceOutOfRange { first, count } => write!(
                f,
                "sequence numbers from {first} for {count} operations aren't all between 1 and {}",
                Sequence::MAX
            ),
            Self::UnknownKind { offset, found } => write!(
                f,
                "the operation at record offset {offset} has kind {found}, neither 0 (delete) nor 1 (put)"
            ),
            Self::TooLarge {
                offset,
                what,
                max,
                found,
            } => write!(
                f,
                "a {what} of {found} bytes at record offset {offset} is over the limit of {max} bytes"
            ),
        }
    }
}

impl Error for BatchError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Malformed(error) => Some(error),
            Self::Empty
            | Self::SequenceOutOfRange { .. }
            | Self::UnknownKind { .. }
            | Self::TooLarge { .. } => None,
        }
    }
}

/// The sequence number of the last of `count` operations numbered from
/// `first`: `None` when `count` is 0, `first` is [`Sequence::ZERO`], or
/// the last would pass [`Sequence::MAX`].
const fn last_sequence(first: Sequence, count: u32) -> Option<Sequence> {
    match count.checked_sub(1) {
        Some(_) if first.get() == 0 => None,
        Some(rest) => first.checked_add(rest as u64),
        None => None,
    }
}

/// Reads one operation, checking the key's length against `max_key` and
/// the value's against `max_value`, and each against the bytes that
/// remain.
fn read_op<'a>(
    r: &mut ByteReader<'a>,
    max_key: usize,
    max_value: usize,
) -> Result<Op<'a>, BatchError> {
    let offset = r.offset();
    let byte = r.read_u8().map_err(BatchError::Malformed)?;
    let kind = ValueKind::from_byte(byte).ok_or(BatchError::UnknownKind {
        offset,
        found: byte,
    })?;
    let key = read_field(r, Measure::Key, max_key)?;
    Ok(match kind {
        ValueKind::Put => Op::Put {
            key,
            value: read_field(r, Measure::Value, max_value)?,
        },
        ValueKind::Delete => Op::Delete { key },
    })
}

/// Reads a length-prefixed key or value of at most `max` bytes.
fn read_field<'a>(
    r: &mut ByteReader<'a>,
    what: Measure,
    max: usize,
) -> Result<&'a [u8], BatchError> {
    let len = varint::read_len(r, max).map_err(|error| match error {
        CoreError::LimitExceeded { offset, max, found } => BatchError::TooLarge {
            offset,
            what,
            max,
            found,
        },
        other => BatchError::Malformed(other),
    })?;
    // `read_len` checked that `len` bytes remain.
    r.read_bytes(len).map_err(BatchError::Malformed)
}

/// The bytes an operation takes, for a key of `key` bytes and, for a put,
/// a value of `value` bytes; `None` if the sum overflows.
fn operation_bytes(key: usize, value: Option<usize>) -> Option<usize> {
    let key_bytes = varint_bytes(key).checked_add(key)?;
    let value_bytes = match value {
        Some(value) => varint_bytes(value).checked_add(value)?,
        None => 0,
    };
    key_bytes.checked_add(value_bytes)?.checked_add(1)
}

/// The bytes the varint of `n` takes: 1 to 10.
const fn varint_bytes(n: usize) -> usize {
    // 7 bits per byte, and at least one byte for 0; at most 70 bits, so
    // nothing here overflows.
    let bits = usize::BITS.saturating_sub(n.leading_zeros());
    let bytes = bits.saturating_add(6) / 7;
    if bytes == 0 { 1 } else { bytes as usize }
}

/// `found` bytes of `what` against `max`.
fn check_len(what: Measure, found: usize, max: usize) -> Result<(), StorageError> {
    if found <= max {
        Ok(())
    } else {
        Err(too_large(what, max, found))
    }
}

/// The limit error for `found` bytes of `what`, over `max`.
fn too_large(what: Measure, max: usize, found: usize) -> StorageError {
    StorageError::Limit {
        what,
        max: u64::try_from(max).unwrap_or(u64::MAX),
        found: u64::try_from(found).unwrap_or(u64::MAX),
        location: None,
    }
}
