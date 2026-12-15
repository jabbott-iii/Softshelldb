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

//! The block format of data, index, and metaindex blocks: sorted entries,
//! each key stored as the part it doesn't share with the key before it.
//!
//! ```text
//! block   := entry* restart* restart_count
//! entry   := shared varint, unshared varint, value_len varint,
//!            unshared key bytes, value bytes
//! restart := u32 LE, the offset of every 16th entry, from entry 0
//! restart_count := u32 LE
//! ```
//!
//! An entry's key is the first `shared` bytes of the key before it,
//! followed by its `unshared` bytes. A restart point stores its whole key,
//! with `shared` 0, so a reader can binary-search the restart points and
//! then scan at most 16 entries. Every other entry shares the longest
//! prefix it can, so each sorted list of entries has exactly one block.

use std::cmp::Ordering;
use std::fmt;
use std::sync::Arc;

use softshell_core::bytes::{ByteReader, ByteWriter};
use softshell_core::error::CoreError;
use softshell_core::limits::Limits;
use softshell_core::varint;

use super::{Part, SstError, check_key_len};
use crate::error::Measure;
use crate::key::{self, ValueKind};

/// Every this many entries, a block has a restart point.
pub const RESTART_INTERVAL: usize = 16;

/// The size of a restart offset, and of the restart count.
const U32_BYTES: usize = 4;

/// Which kind of block holds entries, which sets the order of its keys and
/// what they must be.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BlockKind {
    /// A data block: internal keys, each with its value, and an empty
    /// value for a tombstone.
    Data,
    /// The index block: the last internal key of each data block, with
    /// that block's handle.
    Index,
    /// The metaindex block: the names of the other blocks, sorted
    /// bytewise, with their handles.
    Metaindex,
}

impl BlockKind {
    /// Whether the block's keys are internal keys.
    const fn internal(self) -> bool {
        match self {
            Self::Data | Self::Index => true,
            Self::Metaindex => false,
        }
    }

    /// Compares two of the block's keys.
    fn compare(self, a: &[u8], b: &[u8]) -> Ordering {
        if self.internal() {
            key::compare_encoded(a, b)
        } else {
            a.cmp(b)
        }
    }
}

impl From<BlockKind> for Part {
    fn from(kind: BlockKind) -> Self {
        match kind {
            BlockKind::Data => Self::Data,
            BlockKind::Index => Self::Index,
            BlockKind::Metaindex => Self::Metaindex,
        }
    }
}

/// The number of bytes `value`'s varint takes.
fn varint_len(value: usize) -> usize {
    let bits = usize::BITS.saturating_sub(value.leading_zeros()).max(1);
    // At most 10 for a 64-bit value.
    usize::try_from(bits.div_ceil(7)).unwrap_or(usize::MAX)
}

/// The length of the longest prefix that `a` and `b` share.
fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

/// Builds a block's contents from entries added in the block's order.
///
/// It doesn't check the order, or the keys: [`Block::decode`] rejects a
/// block whose keys are out of order, or aren't what its kind holds.
/// Restart offsets are `u32`s, so a block's entries must take less than
/// 4 GiB; the SST writer keeps blocks within
/// [`Limits::max_decompressed_bytes`], which a reader requires anyway.
///
/// ```
/// use std::sync::Arc;
///
/// use softshell_core::limits::Limits;
/// use softshell_storage::sst::{Block, BlockBuilder, BlockCursor, BlockKind};
///
/// let mut builder = BlockBuilder::new();
/// builder.add(b"filter", b"\x00\x08");
/// builder.add(b"properties", b"\x0D\x20");
/// let contents = builder.finish();
/// assert_eq!(contents.len(), (3 + 6 + 2) + (3 + 10 + 2) + 4 + 4);
///
/// let block = Arc::new(Block::decode(contents, BlockKind::Metaindex, &Limits::default())?);
/// let mut cursor = BlockCursor::new(block);
/// cursor.seek(b"p")?;
/// assert_eq!(cursor.key(), b"properties");
/// assert_eq!(cursor.value(), b"\x0D\x20");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Default)]
pub struct BlockBuilder {
    /// The entries so far.
    entries: ByteWriter,
    /// The offset of each restart point.
    restarts: Vec<u32>,
    /// The number of entries.
    len: usize,
    /// The last entry's key.
    last_key: Vec<u8>,
}

impl BlockBuilder {
    /// A builder holding no entries.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: ByteWriter::new(),
            restarts: Vec::new(),
            len: 0,
            last_key: Vec::new(),
        }
    }

    /// Adds an entry. Its key must come after the last entry's.
    pub fn add(&mut self, key: &[u8], value: &[u8]) {
        let shared = if self.len.is_multiple_of(RESTART_INTERVAL) {
            // A block over 4 GiB can't be decoded; see the type's docs.
            self.restarts
                .push(u32::try_from(self.entries.len()).unwrap_or(u32::MAX));
            0
        } else {
            common_prefix(&self.last_key, key)
        };
        let unshared = key.get(shared..).unwrap_or_default();
        varint::write_len(&mut self.entries, shared);
        varint::write_len(&mut self.entries, unshared.len());
        varint::write_len(&mut self.entries, value.len());
        self.entries.write_bytes(unshared);
        self.entries.write_bytes(value);
        self.last_key.truncate(shared);
        self.last_key.extend_from_slice(unshared);
        self.len = self.len.saturating_add(1);
    }

    /// The number of entries added.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether no entry was added.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The size the block's contents would have if it were finished now.
    #[must_use]
    pub fn size(&self) -> usize {
        self.restarts
            .len()
            .saturating_add(1)
            .saturating_mul(U32_BYTES)
            .saturating_add(self.entries.len())
    }

    /// The size the block's contents would have if `key` and `value` were
    /// added, then the block finished.
    pub(crate) fn size_with(&self, key: &[u8], value: &[u8]) -> usize {
        let restart = self.len.is_multiple_of(RESTART_INTERVAL);
        let shared = if restart {
            0
        } else {
            common_prefix(&self.last_key, key)
        };
        let unshared = key.len().saturating_sub(shared);
        [
            varint_len(shared),
            varint_len(unshared),
            varint_len(value.len()),
            unshared,
            value.len(),
            if restart { U32_BYTES } else { 0 },
        ]
        .into_iter()
        .fold(self.size(), usize::saturating_add)
    }

    /// The block's contents: the entries, the restart offsets, and their
    /// count. The builder is then empty, ready for the next block.
    ///
    /// A builder with no entries gives a block of no restart points,
    /// which [`Block::decode`] rejects: add an entry first.
    pub fn finish(&mut self) -> Vec<u8> {
        let mut contents = std::mem::take(&mut self.entries);
        for &restart in &self.restarts {
            contents.write_u32_le(restart);
        }
        contents.write_u32_le(u32::try_from(self.restarts.len()).unwrap_or(u32::MAX));
        self.restarts.clear();
        self.len = 0;
        self.last_key.clear();
        contents.into_vec()
    }
}

impl fmt::Debug for BlockBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlockBuilder")
            .field("len", &self.len)
            .field("size", &self.size())
            .finish_non_exhaustive()
    }
}

/// A block's contents, checked entry by entry: every [`BlockCursor`] over
/// it reads the entries that [`Block::decode`] checked.
#[derive(Clone)]
pub struct Block {
    /// The contents: the entries, then the restart offsets and their
    /// count.
    contents: Vec<u8>,
    /// What the block holds.
    kind: BlockKind,
    /// Where the entries end and the restart offsets start.
    entries_end: usize,
    /// The number of restart points, at least 1.
    restarts: usize,
    /// The number of entries, at least 1.
    len: usize,
}

impl Block {
    /// Reads a block's contents, after decompression, as a block of
    /// `kind`, and checks every entry, so that a cursor over it never
    /// meets a problem.
    ///
    /// Each entry is checked in this order: its restart offset, if it is a
    /// restart point; its three lengths; that its shared length is no
    /// longer than the key before it, and is 0 at a restart point; that
    /// its key and value are within `limits`; that its bytes are there;
    /// that it shares the longest prefix it can; that its key is an
    /// internal key, for a data or index block; that its key comes after
    /// the key before it; and that a tombstone's value is empty, for a
    /// data block. After the last entry, no restart offset may be left.
    ///
    /// # Errors
    ///
    /// The first problem found, with offsets that count from the block's
    /// first byte:
    ///
    /// - [`SstError::Malformed`] when the restart count or offsets are cut
    ///   short, a length isn't a canonical varint, or an entry runs past
    ///   the restart offsets.
    /// - [`SstError::BadRestarts`] when the restart offsets aren't the
    ///   offsets of entries 0, 16, 32, and so on, which includes a block
    ///   with no entries.
    /// - [`SstError::BadPrefix`], [`SstError::NotInternalKey`],
    ///   [`SstError::OutOfOrder`], and [`SstError::TombstoneWithValue`]
    ///   for an entry that breaks those rules.
    /// - [`SstError::TooLarge`] when a key's user key is longer than
    ///   `limits.max_key_bytes`, or a value longer than
    ///   `limits.max_document_bytes`.
    pub fn decode(contents: Vec<u8>, kind: BlockKind, limits: &Limits) -> Result<Self, SstError> {
        let part = Part::from(kind);
        let malformed = |error| SstError::Malformed { part, error };
        let mut entries = ByteReader::new(&contents);
        let count = entries
            .split_tail(U32_BYTES)
            .and_then(|mut tail| tail.read_u32_le())
            .map_err(malformed)?;
        // A `u32` always fits the `usize` of the 64-bit targets (ADR-0006).
        let restarts = usize::try_from(count).unwrap_or(usize::MAX);
        let mut offsets = entries
            .split_tail(restarts.saturating_mul(U32_BYTES))
            .map_err(malformed)?;
        let entries_end = entries.remaining();
        let len = check_entries(kind, &mut entries, &mut offsets, limits)?;
        if len == 0 || offsets.remaining() > 0 {
            return Err(SstError::BadRestarts { part });
        }
        Ok(Self {
            contents,
            kind,
            entries_end,
            restarts,
            len,
        })
    }

    /// The number of entries, at least 1.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether the block has no entries: never, since
    /// [`decode`](Self::decode) rejects such a block.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// What the block holds.
    #[must_use]
    pub const fn kind(&self) -> BlockKind {
        self.kind
    }

    /// The size of the block's contents, after decompression: what the
    /// block cache charges for it.
    pub(crate) const fn size(&self) -> usize {
        self.contents.len()
    }

    /// The offset of restart point `index`.
    fn restart_offset(&self, index: usize) -> Result<usize, SstError> {
        let at = index
            .saturating_mul(U32_BYTES)
            .saturating_add(self.entries_end);
        let mut r = ByteReader::new(self.contents.get(at..).unwrap_or_default());
        let offset = r.read_u32_le().map_err(|error| self.malformed(error))?;
        Ok(usize::try_from(offset).unwrap_or(usize::MAX))
    }

    /// The entry that starts at `offset`, after a key of `previous_len`
    /// bytes: its shared length, its unshared key bytes, its value's
    /// offset, and where the next entry starts.
    fn entry_at(&self, offset: usize, previous_len: usize) -> Result<Entry<'_>, SstError> {
        let region = self
            .contents
            .get(offset..self.entries_end)
            .ok_or_else(|| self.malformed(self.end_error(offset)))?;
        let base = u64::try_from(offset).unwrap_or(u64::MAX);
        let mut r = ByteReader::with_base(region, base);
        let header = read_header(&mut r).map_err(|error| self.malformed(error))?;
        if header.shared > previous_len {
            return Err(SstError::BadPrefix {
                part: self.kind.into(),
                offset: base,
            });
        }
        let unshared = r
            .read_bytes(header.unshared)
            .map_err(|error| self.malformed(error))?;
        let value_start = offset.saturating_add(r.position());
        r.read_bytes(header.value)
            .map_err(|error| self.malformed(error))?;
        Ok(Entry {
            shared: header.shared,
            unshared,
            value: value_start..offset.saturating_add(r.position()),
        })
    }

    /// A [`SstError::Malformed`] for this block.
    fn malformed(&self, error: CoreError) -> SstError {
        SstError::Malformed {
            part: self.kind.into(),
            error,
        }
    }

    /// The error for an entry that would start at `offset`, past the end
    /// of the entries.
    fn end_error(&self, offset: usize) -> CoreError {
        CoreError::UnexpectedEnd {
            offset: u64::try_from(offset).unwrap_or(u64::MAX),
            needed: 1,
            available: 0,
        }
    }
}

impl fmt::Debug for Block {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Block")
            .field("kind", &self.kind)
            .field("len", &self.len)
            .field("bytes", &self.contents.len())
            .finish_non_exhaustive()
    }
}

/// An entry's three lengths.
struct Header {
    shared: usize,
    unshared: usize,
    value: usize,
}

/// Reads an entry's three lengths. A length past `usize::MAX`, which no
/// block holds, saturates, and the read of its bytes then fails.
fn read_header(r: &mut ByteReader<'_>) -> Result<Header, CoreError> {
    let mut read = || varint::read_u64(r).map(|n| usize::try_from(n).unwrap_or(usize::MAX));
    Ok(Header {
        shared: read()?,
        unshared: read()?,
        value: read()?,
    })
}

/// An entry as [`Block::entry_at`] reads it.
struct Entry<'a> {
    shared: usize,
    unshared: &'a [u8],
    value: std::ops::Range<usize>,
}

/// Checks every entry in `entries`, against the restart offsets in
/// `offsets`, as [`Block::decode`] describes, and returns their number.
fn check_entries(
    kind: BlockKind,
    entries: &mut ByteReader<'_>,
    offsets: &mut ByteReader<'_>,
    limits: &Limits,
) -> Result<usize, SstError> {
    let part = Part::from(kind);
    let malformed = |error| SstError::Malformed { part, error };
    let mut key: Vec<u8> = Vec::new();
    let mut next: Vec<u8> = Vec::new();
    let mut len: usize = 0;
    while entries.remaining() > 0 {
        let offset = entries.offset();
        let restart = len.is_multiple_of(RESTART_INTERVAL);
        if restart && offsets.read_u32_le().map(u64::from) != Ok(offset) {
            return Err(SstError::BadRestarts { part });
        }
        let header = read_header(entries).map_err(malformed)?;
        if header.shared > key.len() || (restart && header.shared != 0) {
            return Err(SstError::BadPrefix { part, offset });
        }
        let key_len = header.shared.saturating_add(header.unshared);
        check_key_len(part, offset, key_len, kind.internal(), limits)?;
        if header.value > limits.max_document_bytes {
            return Err(SstError::TooLarge {
                part,
                what: Measure::Value,
                max: u64::try_from(limits.max_document_bytes).unwrap_or(u64::MAX),
                found: u64::try_from(header.value).unwrap_or(u64::MAX),
                offset,
            });
        }
        let unshared = entries.read_bytes(header.unshared).map_err(malformed)?;
        let value = entries.read_bytes(header.value).map_err(malformed)?;
        let previous = key.get(..header.shared).unwrap_or_default();
        if !restart && header.shared < key.len() && unshared.first() == key.get(header.shared) {
            return Err(SstError::BadPrefix { part, offset });
        }
        next.clear();
        next.extend_from_slice(previous);
        next.extend_from_slice(unshared);
        if kind.internal() && key::kind_of(&next).is_none() {
            return Err(SstError::NotInternalKey { part, offset });
        }
        if len > 0 && kind.compare(&key, &next) != Ordering::Less {
            return Err(SstError::OutOfOrder { part, offset });
        }
        if kind == BlockKind::Data
            && key::kind_of(&next) == Some(ValueKind::Delete)
            && !value.is_empty()
        {
            return Err(SstError::TombstoneWithValue { offset });
        }
        std::mem::swap(&mut key, &mut next);
        len = len.saturating_add(1);
    }
    Ok(len)
}

/// A position in a [`Block`]: on one entry, or on none.
///
/// A cursor owns a reference to its block, so it can outlive the call that
/// loaded the block. Moving it can only fail if [`Block::decode`] let a
/// problem through; it then returns the problem as an [`SstError`] instead
/// of panicking.
#[derive(Clone)]
pub struct BlockCursor {
    /// The block.
    block: Arc<Block>,
    /// Where the current entry starts, or the end of the entries when the
    /// cursor is on none.
    offset: usize,
    /// Where the entry after the current one starts.
    next: usize,
    /// The current entry's key.
    key: Vec<u8>,
    /// Where the current entry's value is in the block's contents.
    value: std::ops::Range<usize>,
}

impl BlockCursor {
    /// A cursor on no entry of `block`. Seek before reading.
    #[must_use]
    pub fn new(block: Arc<Block>) -> Self {
        let end = block.entries_end;
        Self {
            block,
            offset: end,
            next: end,
            key: Vec::new(),
            value: 0..0,
        }
    }

    /// Whether the cursor is on an entry.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.offset < self.block.entries_end
    }

    /// The current entry's key, or nothing when the cursor is on none.
    #[must_use]
    pub fn key(&self) -> &[u8] {
        &self.key
    }

    /// The current entry's value, or nothing when the cursor is on none.
    #[must_use]
    pub fn value(&self) -> &[u8] {
        self.block
            .contents
            .get(self.value.clone())
            .expect("the cursor read this value's range from the block, which never changes")
    }

    /// Where the current entry starts in the block, which orders the
    /// entries; past every entry when the cursor is on none.
    #[must_use]
    pub fn offset(&self) -> usize {
        self.offset
    }

    /// Where the current entry's value starts in the block.
    #[must_use]
    pub fn value_offset(&self) -> usize {
        self.value.start
    }

    /// The block.
    #[must_use]
    pub fn block(&self) -> &Arc<Block> {
        &self.block
    }

    /// Moves to the first entry.
    ///
    /// # Errors
    ///
    /// An [`SstError`] only if the block's checks let a problem through.
    pub fn seek_to_first(&mut self) -> Result<(), SstError> {
        self.start_at_restart(0)?;
        self.step()
    }

    /// Moves to the last entry.
    ///
    /// # Errors
    ///
    /// An [`SstError`] only if the block's checks let a problem through.
    pub fn seek_to_last(&mut self) -> Result<(), SstError> {
        self.start_at_restart(self.block.restarts.saturating_sub(1))?;
        self.step()?;
        while self.next < self.block.entries_end {
            self.step()?;
        }
        Ok(())
    }

    /// Moves to the first entry whose key is at or after `target`, in the
    /// block's order, or to none when every key is before it.
    ///
    /// # Errors
    ///
    /// An [`SstError`] only if the block's checks let a problem through.
    pub fn seek(&mut self, target: &[u8]) -> Result<(), SstError> {
        // The last restart point whose key is before `target`, or the
        // first. Restart points store their whole key, so each is read
        // without the entries before it.
        let (mut low, mut high) = (0, self.block.restarts.saturating_sub(1));
        while low < high {
            let mid = low.saturating_add(high.saturating_sub(low).div_ceil(2));
            let offset = self.block.restart_offset(mid)?;
            let entry = self.block.entry_at(offset, 0)?;
            if self.block.kind.compare(entry.unshared, target) == Ordering::Less {
                low = mid;
            } else {
                high = mid.saturating_sub(1);
            }
        }
        self.start_at_restart(low)?;
        self.step()?;
        while self.is_valid() && self.block.kind.compare(&self.key, target) == Ordering::Less {
            self.step()?;
        }
        Ok(())
    }

    /// Moves to the next entry, or to none after the last. A cursor on
    /// none stays there.
    ///
    /// # Errors
    ///
    /// An [`SstError`] only if the block's checks let a problem through.
    pub fn advance(&mut self) -> Result<(), SstError> {
        if self.is_valid() { self.step() } else { Ok(()) }
    }

    /// Moves to the entry before, or to none before the first. A cursor on
    /// none stays there.
    ///
    /// # Errors
    ///
    /// An [`SstError`] only if the block's checks let a problem through.
    pub fn retreat(&mut self) -> Result<(), SstError> {
        if !self.is_valid() {
            return Ok(());
        }
        let current = self.offset;
        if current == 0 {
            self.clear();
            return Ok(());
        }
        // The last restart point before the current entry: restart point
        // 0 is at offset 0, so there is one.
        let (mut low, mut high) = (0, self.block.restarts.saturating_sub(1));
        while low < high {
            let mid = low.saturating_add(high.saturating_sub(low).div_ceil(2));
            if self.block.restart_offset(mid)? < current {
                low = mid;
            } else {
                high = mid.saturating_sub(1);
            }
        }
        self.start_at_restart(low)?;
        self.step()?;
        while self.is_valid() && self.next < current {
            self.step()?;
        }
        Ok(())
    }

    /// Readies the cursor to read restart point `index` with
    /// [`step`](Self::step).
    fn start_at_restart(&mut self, index: usize) -> Result<(), SstError> {
        let offset = self.block.restart_offset(index)?;
        self.clear();
        self.next = offset;
        Ok(())
    }

    /// Reads the entry at `next`, or moves to none when there is no more.
    fn step(&mut self) -> Result<(), SstError> {
        if self.next >= self.block.entries_end {
            self.clear();
            return Ok(());
        }
        let entry = self.block.entry_at(self.next, self.key.len())?;
        self.key.truncate(entry.shared);
        self.key.extend_from_slice(entry.unshared);
        self.offset = self.next;
        self.next = entry.value.end;
        self.value = entry.value;
        Ok(())
    }

    /// Puts the cursor on no entry.
    fn clear(&mut self) {
        self.offset = self.block.entries_end;
        self.next = self.block.entries_end;
        self.key.clear();
        self.value = 0..0;
    }
}

impl fmt::Debug for BlockCursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlockCursor")
            .field("block", &self.block)
            .field("offset", &self.offset)
            .field("valid", &self.is_valid())
            .finish_non_exhaustive()
    }
}
