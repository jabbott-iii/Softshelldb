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

//! SLZ, the block compression of SST files (format version 1).
//!
//! SLZ is an LZ77 format: it replaces a run of bytes that appeared earlier
//! with a back reference to the earlier copy. A stream is a varint, the
//! length of the bytes it decompresses to, then sequences until that many
//! bytes are produced. Each sequence is laid out as LZ4's is:
//!
//! ```text
//! token | [literal length - 15] | literals | offset | [match length - 19]
//! ```
//!
//! - The token's high four bits are the literal length, and its low four
//!   bits are the match length minus four. A field of 15 means a varint
//!   of the rest follows: right after the token for the literal length,
//!   and right after the offset for the match length.
//! - The literals are copied to the output as they are.
//! - The offset is a little-endian `u16` from 1 to 65,535: how far back
//!   in the output the match starts. A match may overlap the bytes it
//!   produces, so offset 1 repeats the last byte.
//! - A sequence whose literals complete the output is the last. Its
//!   token's low four bits are zero, it has no offset or match, and the
//!   stream ends after it. So every stream ends with a literals-only
//!   sequence, which holds no literals when a match completed the output.
//!
//! Varints are the canonical LEB128 of [`softshell_core::varint`]. A
//! stream carries no version byte: the SST block that holds it says which
//! version it is.
//!
//! **Many streams, one output.** Unlike SDOC and keycode, SLZ doesn't give
//! each input one encoding: many streams decompress to the same bytes, and
//! [`decompress`] accepts each of them. [`compress`] is deterministic, so
//! it always writes the same stream for the same input.
//!
//! **Limits.** [`decompress`] checks the declared length against
//! [`Limits::max_decompressed_bytes`] before it allocates, and reserves at
//! most 64 KiB of it up front, so a corrupt length can't make it reserve
//! more before the stream's bytes produce it. It checks every offset
//! against the bytes already produced, and every length against the
//! output that remains, so it never reads outside its output and never
//! produces more than the declared length.
//!
//! ```
//! use softshell_codec::slz::{self, SlzErrorKind};
//! use softshell_core::limits::Limits;
//!
//! let block = b"tide tables, tide tables, tide tables".repeat(4);
//! let compressed = slz::compress(&block);
//! assert!(compressed.len() < block.len() / 4);
//! assert_eq!(slz::decompress(&compressed, Limits::default())?, block);
//!
//! // "aaaaa": one literal, then a match of 4 at offset 1, which overlaps
//! // its own output, then the last sequence, which holds no literals.
//! assert_eq!(slz::compress(b"aaaaa"), [0x05, 0x10, b'a', 0x01, 0x00, 0x00]);
//!
//! // An offset that reaches before the start of the output is an error at
//! // the offset's first byte.
//! let err = slz::decompress(&[0x05, 0x10, b'a', 0x02, 0x00, 0x00], Limits::default())
//!     .unwrap_err();
//! assert_eq!(err.kind(), &SlzErrorKind::OffsetOutOfRange { offset: 2, produced: 1 });
//! assert_eq!(err.offset(), 3);
//! assert_eq!(
//!     err.to_string(),
//!     "SLZ at offset 3: match offset 2 is outside the output, whose length so far is 1",
//! );
//! # Ok::<(), slz::SlzError>(())
//! ```

mod read;
#[cfg(test)]
mod tests;
mod write;

use std::error::Error;
use std::fmt;

use softshell_core::error::{Context, CoreError};
use softshell_core::limits::Limits;

/// The shortest match a sequence holds; its token stores the match length
/// minus this.
const MIN_MATCH: usize = 4;

/// A token field of this value means a varint of the rest of the length
/// follows.
const MORE: u8 = 15;

/// `input` as an SLZ stream.
///
/// The encoder is greedy: at each position it looks up the last earlier
/// position whose four bytes hashed the same, in a table of 4,096 entries,
/// and takes a match there if the four bytes are equal and at most 65,535
/// bytes back. The table is a stack array, so the output is the only heap
/// allocation. The stream is at most `n + n / 128 + 12` bytes for an input
/// of `n` bytes, which bounds how much incompressible input grows.
///
/// Compressing can't fail, and checks no limit: a reader whose
/// `max_decompressed_bytes` is below `input.len()` rejects the stream.
#[must_use]
pub fn compress(input: &[u8]) -> Vec<u8> {
    write::compress(input)
}

/// Decompresses an SLZ stream.
///
/// # Errors
///
/// An [`SlzError`] at the offset of the first problem found, read in byte
/// order. The kinds are:
///
/// - [`TooLarge`](SlzErrorKind::TooLarge) when the declared length is over
///   `limits.max_decompressed_bytes`;
/// - [`LiteralsPastEnd`](SlzErrorKind::LiteralsPastEnd) and
///   [`MatchPastEnd`](SlzErrorKind::MatchPastEnd) when a length is more
///   than the output still needs;
/// - [`OffsetOutOfRange`](SlzErrorKind::OffsetOutOfRange) when an offset
///   is zero or reaches before the start of the output;
/// - [`MatchInLastSequence`](SlzErrorKind::MatchInLastSequence) when the
///   sequence that completes the output also gives a match length;
/// - [`Malformed`](SlzErrorKind::Malformed) when the input ends early, a
///   varint isn't canonical, or bytes follow the last sequence.
pub fn decompress(input: &[u8], limits: Limits) -> Result<Vec<u8>, SlzError> {
    read::decompress(input, limits)
}

/// Why an SLZ stream was rejected, and where.
///
/// Its `Display` names the offset and the problem, and never shows the
/// input's bytes, so it is safe to log. For [`SlzErrorKind::Malformed`],
/// its [`source`](Error::source) says what was being read and what went
/// wrong there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlzError {
    kind: SlzErrorKind,
    offset: u64,
}

impl SlzError {
    const fn new(offset: u64, kind: SlzErrorKind) -> Self {
        Self { kind, offset }
    }

    /// What was wrong.
    #[must_use]
    pub const fn kind(&self) -> &SlzErrorKind {
        &self.kind
    }

    /// The byte offset in the input where the problem starts: `0` for the
    /// declared length, the token of a sequence whose literal length or
    /// match length runs past the end, or whose match comes after the
    /// output is complete, and the first byte of an offset out of range.
    /// For [`SlzErrorKind::Malformed`], it is the offset its source names.
    #[must_use]
    pub const fn offset(&self) -> u64 {
        self.offset
    }
}

impl fmt::Display for SlzError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SLZ at offset {}: {}", self.offset, self.kind)
    }
}

impl Error for SlzError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match &self.kind {
            SlzErrorKind::Malformed(e) => Some(e),
            SlzErrorKind::TooLarge { .. }
            | SlzErrorKind::LiteralsPastEnd { .. }
            | SlzErrorKind::OffsetOutOfRange { .. }
            | SlzErrorKind::MatchPastEnd { .. }
            | SlzErrorKind::MatchInLastSequence => None,
        }
    }
}

/// What was wrong with an SLZ stream.
///
/// [`TooLarge`](Self::TooLarge) means the stream may be valid but
/// decompresses to more than the caller's `Limits` allow. Every other kind
/// means the bytes aren't a stream that [`compress`] or any other encoder
/// of version 1 writes.
///
/// New variants may be added in any release.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SlzErrorKind {
    /// The declared length is over [`Limits::max_decompressed_bytes`].
    TooLarge {
        /// The limit.
        max: usize,
        /// The declared length.
        found: u64,
    },
    /// A sequence's literal length is more than the output still needs.
    LiteralsPastEnd {
        /// The literal length, saturated at `u64::MAX`.
        found: u64,
        /// The bytes the output still needed.
        remaining: usize,
    },
    /// A match's offset is zero, or more than the bytes produced so far,
    /// so it names no byte of the output.
    OffsetOutOfRange {
        /// The offset.
        offset: u16,
        /// The bytes produced before the match.
        produced: usize,
    },
    /// A match length is more than the output still needs.
    MatchPastEnd {
        /// The match length, saturated at `u64::MAX`.
        found: u64,
        /// The bytes the output still needed.
        remaining: usize,
    },
    /// The sequence whose literals complete the output has a token whose
    /// low four bits aren't zero, so it gives a match length, but the last
    /// sequence holds literals only.
    MatchInLastSequence,
    /// Bytes that don't form a stream: the input ends early, a varint
    /// isn't canonical, or bytes are left over after the last sequence.
    /// The context, which is the source, says what was being read.
    Malformed(Context<CoreError>),
}

impl fmt::Display for SlzErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { max, found } => {
                write!(f, "a declared length of {found} is over the limit of {max}")
            }
            Self::LiteralsPastEnd { found, remaining } => write!(
                f,
                "a literal length of {found} runs past the declared length, with {remaining} left to produce"
            ),
            Self::OffsetOutOfRange { offset, produced } => write!(
                f,
                "match offset {offset} is outside the output, whose length so far is {produced}"
            ),
            Self::MatchPastEnd { found, remaining } => write!(
                f,
                "a match length of {found} runs past the declared length, with {remaining} left to produce"
            ),
            Self::MatchInLastSequence => f.write_str(
                "the sequence that completes the output gives a match length; the last sequence holds literals only",
            ),
            Self::Malformed(_) => f.write_str("the bytes are malformed"),
        }
    }
}
