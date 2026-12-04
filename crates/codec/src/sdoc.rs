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

//! SDOC, the binary encoding of a [`Value`] on disk (format version 1).
//!
//! A document is the version byte `0x01` followed by one value: a tag byte
//! and its payload.
//!
//! | Tag | Type | Payload |
//! | :- | :- | :- |
//! | `0x00` | Null | none |
//! | `0x01`, `0x02` | false, true | none |
//! | `0x03` | Int | zigzag varint |
//! | `0x04` | Float | 8 bytes, little-endian IEEE 754 bits; NaN only as `0x7ff8000000000000` |
//! | `0x05` | String | varint length, then UTF-8 bytes |
//! | `0x06` | Bytes | varint length, then the bytes |
//! | `0x07` | Timestamp | zigzag varint nanoseconds since the Unix epoch |
//! | `0x08` | Id | 16 bytes, big-endian |
//! | `0x09` | Array | varint byte length of the rest, varint count, then the values |
//! | `0x0A` | Object | varint byte length of the rest, varint count, then per field a varint key length, the key, and the value |
//!
//! Varints are the canonical LEB128 of [`softshell_core::varint`], and
//! zigzag maps `0, -1, 1, -2, …` to `0, 1, 2, 3, …`. A container's byte
//! length counts every byte after the length varint: the count and the
//! entries. Containers carry it so that [`field`] can step over one
//! top-level field to reach the next without decoding it.
//!
//! **One encoding per value.** [`decode`] accepts exactly the bytes
//! [`encode`] writes: minimal varints, no tag from `0x0B` up, no NaN but
//! the canonical one, no bytes left over, and no key twice in one object.
//! So for every input that decodes, encoding the value gives the input
//! back.
//!
//! **Limits.** Every size is checked against [`Limits`] before it is
//! allocated: the whole input against `max_document_bytes`, the nesting of
//! arrays and objects against `max_depth`, each string, byte string, and
//! key against `max_string_bytes`, and each array's and object's count
//! against `max_entries`. Each declared length and count is also checked
//! against the bytes that remain, so a corrupt one is an error, never a
//! large allocation.
//!
//! ```
//! use softshell_codec::sdoc::{self, SdocErrorKind};
//! use softshell_codec::value::{Value, value};
//! use softshell_core::limits::Limits;
//!
//! let doc = value!({ "title": "Tide tables", "pages": 12 });
//! let bytes = sdoc::encode(&doc);
//! assert!(sdoc::decode(&bytes, Limits::default())?.identical(&doc));
//!
//! // One top-level field, without decoding the others.
//! let pages = sdoc::field(&bytes, "pages", Limits::default())?;
//! assert_eq!(pages, Some(&[0x03, 0x18][..]));
//! let pages = pages.map(|value| sdoc::decode_value(value, Limits::default())).transpose()?;
//! assert_eq!(pages, Some(Value::Int(12)));
//!
//! // A tag that names no type is an error at its offset.
//! let err = sdoc::decode(&[0x01, 0x0B], Limits::default()).unwrap_err();
//! assert_eq!(err.kind(), &SdocErrorKind::UnknownTag { tag: 0x0B });
//! assert_eq!(err.offset(), 1);
//! assert_eq!(err.to_string(), "SDOC at offset 1: tag 0x0B names no type");
//! # Ok::<(), sdoc::SdocError>(())
//! ```

mod read;
#[cfg(test)]
mod tests;
mod write;

use std::error::Error;
use std::fmt;
use std::str::Utf8Error;

use softshell_core::error::{Context, CoreError};
use softshell_core::limits::Limits;

use crate::value::Value;

/// The format version this build writes, and the only one it reads.
const VERSION: u8 = 0x01;

/// The tags of format version 1.
const NULL: u8 = 0x00;
const FALSE: u8 = 0x01;
const TRUE: u8 = 0x02;
const INT: u8 = 0x03;
const FLOAT: u8 = 0x04;
const STRING: u8 = 0x05;
const BYTES: u8 = 0x06;
const TIMESTAMP: u8 = 0x07;
const ID: u8 = 0x08;
const ARRAY: u8 = 0x09;
const OBJECT: u8 = 0x0A;

/// The bits every NaN is stored as (ADR-0013, one canonical NaN).
const CANONICAL_NAN: u64 = 0x7FF8_0000_0000_0000;

/// `value` as an SDOC document: the version byte, then the value.
///
/// Writing can't fail, and every NaN is written as the canonical NaN. The
/// encoder checks no limit, so a value too large or too deep for the
/// `Limits` a reader uses encodes, and that reader rejects it. Like every
/// operation that walks a value, the encoder recurses once per level of
/// nesting.
#[must_use]
pub fn encode(value: &Value) -> Vec<u8> {
    write::encode(value)
}

/// Decodes an SDOC document that [`encode`] wrote.
///
/// The decoder recurses once per level of nesting, up to
/// `limits.max_depth`, so keep that limit at its default of 64 unless the
/// thread's stack is known to be large enough.
///
/// # Errors
///
/// An [`SdocError`] at the offset of the first problem found, read in byte
/// order, with two exceptions. The input's length is checked first
/// ([`SdocErrorKind::TooLarge`]). And a repeated key is found when its
/// object ends, so an error later inside that object is reported first.
/// The kinds are:
///
/// - [`TooLarge`](SdocErrorKind::TooLarge), [`TooDeep`](SdocErrorKind::TooDeep),
///   [`StringTooLong`](SdocErrorKind::StringTooLong), and
///   [`TooManyEntries`](SdocErrorKind::TooManyEntries) when the input is over
///   one of the `limits`;
/// - [`UnsupportedVersion`](SdocErrorKind::UnsupportedVersion) when the first
///   byte isn't `0x01`;
/// - [`UnknownTag`](SdocErrorKind::UnknownTag) for a tag of `0x0B` or above;
/// - [`NonCanonicalNan`](SdocErrorKind::NonCanonicalNan),
///   [`InvalidUtf8`](SdocErrorKind::InvalidUtf8), and
///   [`DuplicateKey`](SdocErrorKind::DuplicateKey) for a value that no valid
///   document holds;
/// - [`Malformed`](SdocErrorKind::Malformed) for bytes that don't form a
///   value at all.
pub fn decode(bytes: &[u8], limits: Limits) -> Result<Value, SdocError> {
    read::decode(bytes, limits)
}

/// Decodes one value with no version byte in front: the bytes [`field`]
/// returns. It reads them as [`decode`] reads a document's value, with
/// the same limits and errors, and the bytes must hold exactly one value.
///
/// # Errors
///
/// As [`decode`], except that there is no version byte to check.
pub fn decode_value(bytes: &[u8], limits: Limits) -> Result<Value, SdocError> {
    read::decode_value(bytes, limits)
}

/// The bytes of the top-level field `name` of an SDOC document: its
/// value's tag and payload, which [`decode_value`] reads. `None` if the
/// document's value is an object with no field of that name, or isn't an
/// object.
///
/// It steps over the fields before `name` without decoding them, using
/// each one's length, and doesn't read past the field it returns. So it
/// checks less than [`decode`] does: the version, the document's length
/// against `max_document_bytes`, the object's byte length, its count
/// against `max_entries`, and each key and each skipped value's framing up
/// to the field, with strings and keys against `max_string_bytes`. It
/// doesn't check the contents of what it steps over or returns, and it
/// returns the first field named `name`. A document that `decode` rejects
/// can still give a field here; one that `decode` accepts gives each of its
/// fields, as `decode` reads them. When `name` isn't there, every field is
/// stepped over, and the object must end after the last.
///
/// # Errors
///
/// An [`SdocError`] for a problem in what it reads, as [`decode`] reports
/// it. A document whose value isn't an object is stepped over the same way,
/// so its framing errors are reported too.
pub fn field<'a>(
    bytes: &'a [u8],
    name: &str,
    limits: Limits,
) -> Result<Option<&'a [u8]>, SdocError> {
    read::field(bytes, name, limits)
}

/// Why SDOC bytes were rejected, and where.
///
/// Its `Display` names the offset and the problem, and never shows the
/// input's bytes, strings, or keys, so it is safe to log. For
/// [`SdocErrorKind::Malformed`], its [`source`](Error::source) says what
/// was being read and what went wrong there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SdocError {
    kind: SdocErrorKind,
    offset: u64,
}

impl SdocError {
    const fn new(offset: u64, kind: SdocErrorKind) -> Self {
        Self { kind, offset }
    }

    /// What was wrong.
    #[must_use]
    pub const fn kind(&self) -> &SdocErrorKind {
        &self.kind
    }

    /// The byte offset in the input where the problem starts: `0` for the
    /// input's length and version, the tag of a value with an unknown tag,
    /// a non-canonical NaN, or too deep a container, the first byte that
    /// isn't UTF-8, the length varint of a string over its limit or of a
    /// repeated key, and the count varint of a container over its limit.
    /// For [`SdocErrorKind::Malformed`], it is the offset its source names.
    #[must_use]
    pub const fn offset(&self) -> u64 {
        self.offset
    }
}

impl fmt::Display for SdocError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SDOC at offset {}: {}", self.offset, self.kind)
    }
}

impl Error for SdocError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match &self.kind {
            SdocErrorKind::InvalidUtf8(e) => Some(e),
            SdocErrorKind::Malformed(e) => Some(e),
            SdocErrorKind::TooLarge { .. }
            | SdocErrorKind::UnsupportedVersion { .. }
            | SdocErrorKind::UnknownTag { .. }
            | SdocErrorKind::NonCanonicalNan { .. }
            | SdocErrorKind::DuplicateKey { .. }
            | SdocErrorKind::TooDeep { .. }
            | SdocErrorKind::StringTooLong { .. }
            | SdocErrorKind::TooManyEntries { .. } => None,
        }
    }
}

/// What was wrong with SDOC bytes.
///
/// The four limit kinds ([`TooLarge`](Self::TooLarge),
/// [`TooDeep`](Self::TooDeep), [`StringTooLong`](Self::StringTooLong), and
/// [`TooManyEntries`](Self::TooManyEntries)) mean the bytes may be a valid
/// document over the caller's `Limits`. Every other kind means they aren't
/// one.
///
/// New variants may be added in any release.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SdocErrorKind {
    /// The input is longer than [`Limits::max_document_bytes`].
    TooLarge {
        /// The limit.
        max: usize,
        /// The input's length in bytes.
        found: usize,
    },
    /// The first byte isn't `0x01`, the only format version this build
    /// reads.
    UnsupportedVersion {
        /// The first byte.
        found: u8,
    },
    /// A tag byte that names no type: `0x0B` and above.
    UnknownTag {
        /// The tag.
        tag: u8,
    },
    /// A float stored as a NaN other than the canonical
    /// `0x7ff8000000000000`.
    NonCanonicalNan {
        /// The stored bits.
        bits: u64,
    },
    /// A string or key that isn't UTF-8; the error is its source, and its
    /// offsets count from the start of the string.
    InvalidUtf8(Utf8Error),
    /// An object key that an earlier key of the same object already is.
    DuplicateKey {
        /// The key.
        key: String,
    },
    /// Arrays and objects nested deeper than [`Limits::max_depth`].
    TooDeep {
        /// The limit.
        max: usize,
    },
    /// A string, byte string, or key longer than
    /// [`Limits::max_string_bytes`].
    StringTooLong {
        /// The limit.
        max: usize,
        /// The declared length.
        found: u64,
    },
    /// An array or object with more than [`Limits::max_entries`] entries.
    TooManyEntries {
        /// The limit.
        max: usize,
        /// The declared count.
        found: u64,
    },
    /// Bytes that don't form a value: the input ends early, a varint isn't
    /// canonical, a declared length or count needs more bytes than hold it,
    /// or bytes are left over after a value or at the end of a container.
    /// The context, which is the source, says what was being read.
    Malformed(Context<CoreError>),
}

impl fmt::Display for SdocErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { max, found } => {
                write!(f, "the document is {found} bytes, over the limit of {max}")
            }
            Self::UnsupportedVersion { found } => write!(
                f,
                "format version {found} is not supported; this build reads version {VERSION}"
            ),
            Self::UnknownTag { tag } => write!(f, "tag 0x{tag:02X} names no type"),
            Self::NonCanonicalNan { .. } => write!(
                f,
                "a float is a NaN other than the canonical 0x{CANONICAL_NAN:016x}"
            ),
            Self::InvalidUtf8(_) => f.write_str("a string or key is not UTF-8"),
            Self::DuplicateKey { .. } => {
                f.write_str("a key repeats an earlier key of the same object")
            }
            Self::TooDeep { max } => {
                write!(f, "arrays and objects are nested more than {max} deep")
            }
            Self::StringTooLong { max, found } => {
                write!(f, "a string of {found} bytes is over the limit of {max}")
            }
            Self::TooManyEntries { max, found } => write!(
                f,
                "an array or object of {found} entries is over the limit of {max}"
            ),
            Self::Malformed(_) => f.write_str("the bytes are malformed"),
        }
    }
}
