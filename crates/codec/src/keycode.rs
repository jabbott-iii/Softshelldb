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

//! Keycode, the encoding of keys whose byte order is their value order
//! (format version 1).
//!
//! A key is a tuple of [`Value`]s, each ascending or descending. [`encode`]
//! writes each one as an element, and comparing two keys byte by byte gives
//! the same answer as comparing their tuples in the value order of
//! [`Value`], with each descending element's order reversed. So a range
//! scan over keycode keys returns them in value order. Document IDs, index
//! entries, and graph keys all use it.
//!
//! | Element | Encoding |
//! | :- | :- |
//! | Null | `0x10` |
//! | false, true | `0x20`, `0x21` |
//! | Number | `0x30`, an 8-byte order key, then a 2-byte correction |
//! | NaN | `0x31` |
//! | String | `0x40`, the UTF-8 bytes with each `0x00` written as `0x00 0xFF`, then `0x00 0x01` |
//! | Bytes | `0x50`, escaped and ended like a String |
//! | Id | `0x60`, 16 bytes, big-endian |
//! | Timestamp | `0x70`, the nanoseconds as an `i64` with its sign bit flipped, big-endian |
//! | Array | `0x80`, each element, then `0x00` |
//! | Object | `0x90`, each key as a String element followed by its value, then `0x00` |
//!
//! **Numbers.** `Int` and `Float` share one encoding, so equal numbers are
//! one key whatever their variant: `5` and `5.0` encode alike, and so do
//! `-0.0` and `0.0`. The order key is the bits of the nearest `f64`,
//! big-endian, with the sign bit set for a positive number and every bit
//! inverted for a negative one, so the bytes sort as the floats do. The
//! correction is the exact difference between an `Int` and its nearest
//! `f64`, which an `f64` can't hold past 2^53: a signed 16-bit integer with
//! its sign bit flipped, big-endian. It is zero for every `Float` and for
//! every `Int` an `f64` holds exactly, and at most 512 either way, since
//! `f64`s near 2^63 are 1,024 apart. Every number carries one, so every
//! number element is 11 bytes. NaN has its own tag, which sorts after every
//! other number.
//!
//! **Prefix-free.** No element's encoding is the start of another's: a
//! String's bytes never hold `0x00 0x01` before their end, and a container
//! ends in a `0x00` that no element starts with. So the elements of a
//! concatenation of keys can be told apart, and a key that is a prefix of
//! another, as a tuple, sorts first. A descending element is the ascending
//! encoding with every byte inverted, which reverses its order. The 11 tags
//! and their inverses are 22 different bytes, so [`decode`] tells each
//! element's order from its first byte.
//!
//! **One encoding per value.** [`decode`] accepts exactly the bytes
//! [`encode`] writes. Because numbers share one encoding, it returns an
//! integral number that fits an `i64` as `Int` and any other as `Float`,
//! so it keeps value order but not the numeric variant. A caller that needs
//! the variant reads the record the key points to.
//!
//! **Limits.** [`decode`] checks the input against
//! [`Limits::max_key_bytes`] before reading it, and the nesting of arrays
//! and objects against [`Limits::max_depth`]. Every string and container
//! takes at least one byte of the key per byte or entry, so the key's
//! length bounds them.
//!
//! ```
//! use softshell_codec::keycode::{self, KeyPart, KeycodeErrorKind, Order};
//! use softshell_codec::value::Value;
//! use softshell_core::limits::Limits;
//!
//! let (ana, five, six) = (Value::from("Ana"), Value::Int(5), Value::Float(6.0));
//! let first = keycode::encode(&[KeyPart::asc(&ana), KeyPart::desc(&five)]);
//! let second = keycode::encode(&[KeyPart::asc(&ana), KeyPart::desc(&six)]);
//! // Descending, so 6 sorts before 5.
//! assert!(second < first);
//!
//! // Decoding gives each element's value and order; 6.0 comes back as 6.
//! let parts = keycode::decode(&second, Limits::default())?;
//! assert_eq!(parts, [(ana, Order::Asc), (Value::Int(6), Order::Desc)]);
//!
//! // A byte that starts no element is an error at its offset.
//! let err = keycode::decode(&[0x10, 0x11], Limits::default()).unwrap_err();
//! assert_eq!(err.kind(), &KeycodeErrorKind::UnknownTag { tag: 0x11 });
//! assert_eq!(err.offset(), 1);
//! assert_eq!(err.to_string(), "keycode at offset 1: byte 0x11 starts no element");
//! # Ok::<(), keycode::KeycodeError>(())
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

/// The keycode format version this build writes and reads. Keys carry no
/// version of their own, so a database records it in its manifest's
/// `formats` field instead.
pub const VERSION: u32 = 1;

/// The tags of format version 1, as an ascending element holds them.
const NULL: u8 = 0x10;
const FALSE: u8 = 0x20;
const TRUE: u8 = 0x21;
const NUMBER: u8 = 0x30;
const NAN: u8 = 0x31;
const STRING: u8 = 0x40;
const BYTES: u8 = 0x50;
const ID: u8 = 0x60;
const TIMESTAMP: u8 = 0x70;
const ARRAY: u8 = 0x80;
const OBJECT: u8 = 0x90;

/// The byte that ends an array or an object.
const END: u8 = 0x00;
/// The first byte of an escape in a String or Bytes element.
const ESCAPE: u8 = 0x00;
/// After [`ESCAPE`], a `0x00` byte of the string.
const ESCAPED_ZERO: u8 = 0xFF;
/// After [`ESCAPE`], the end of the string.
const STRING_END: u8 = 0x01;

/// The sign bit of a 64-bit order key or timestamp.
const SIGN_64: u64 = 1 << 63;
/// The sign bit of a 16-bit correction.
const SIGN_16: u16 = 1 << 15;

/// The bits NaN decodes as (ADR-0013, one canonical NaN).
const CANONICAL_NAN: u64 = 0x7FF8_0000_0000_0000;

/// Whether an element sorts in value order or in reverse.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Order {
    /// In value order: smaller values first.
    Asc,
    /// In reverse value order: larger values first. The element's bytes are
    /// the ascending encoding with every byte inverted.
    Desc,
}

/// One element of a key: a value, and whether it sorts ascending or
/// descending.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyPart<'a> {
    /// The value to encode.
    pub value: &'a Value,
    /// Its direction.
    pub order: Order,
}

impl<'a> KeyPart<'a> {
    /// `value`, ascending.
    #[must_use]
    pub const fn asc(value: &'a Value) -> Self {
        Self {
            value,
            order: Order::Asc,
        }
    }

    /// `value`, descending.
    #[must_use]
    pub const fn desc(value: &'a Value) -> Self {
        Self {
            value,
            order: Order::Desc,
        }
    }
}

/// `parts` as a keycode key: each part's element, in order.
///
/// Writing can't fail. Equal values give equal bytes, whatever their
/// variant: `Int(5)` and `Float(5.0)`, `0.0` and `-0.0`, and every NaN. No
/// part is required, and no parts give an empty key.
///
/// The encoder checks no limit, so it writes a key longer than
/// [`Limits::max_key_bytes`], or nested deeper than
/// [`Limits::max_depth`], and a reader with those limits rejects it. A
/// caller that stores keys compares the length with its limit before
/// writing. Like every operation that walks a value, the encoder recurses
/// once per level of nesting.
#[must_use]
pub fn encode(parts: &[KeyPart<'_>]) -> Vec<u8> {
    write::encode(parts)
}

/// Decodes a keycode key into its elements' values and orders.
///
/// Each element's order comes from its first byte. An integral number that
/// fits an `i64` decodes as `Int`, and any other number as `Float`, so the
/// result equals the encoded values but may not be
/// [`identical`](Value::identical) to them. Empty input is a key of no
/// elements. The decoder recurses once per level of nesting, up to
/// `limits.max_depth`, so keep that limit at its default of 64 unless the
/// thread's stack is known to be large enough.
///
/// # Errors
///
/// A [`KeycodeError`] at the offset of the first problem found, read in
/// byte order, with two exceptions. The input's length is checked first
/// ([`KeycodeErrorKind::TooLong`]). And a repeated key is found when its
/// object ends, so an error later inside that object is reported first.
/// The kinds are:
///
/// - [`TooLong`](KeycodeErrorKind::TooLong) and
///   [`TooDeep`](KeycodeErrorKind::TooDeep) when the input is over one of
///   the `limits`;
/// - [`UnknownTag`](KeycodeErrorKind::UnknownTag) for a byte that starts no
///   element;
/// - [`NonCanonicalNumber`](KeycodeErrorKind::NonCanonicalNumber),
///   [`InvalidEscape`](KeycodeErrorKind::InvalidEscape),
///   [`InvalidUtf8`](KeycodeErrorKind::InvalidUtf8),
///   [`KeyNotString`](KeycodeErrorKind::KeyNotString), and
///   [`DuplicateKey`](KeycodeErrorKind::DuplicateKey) for bytes that
///   [`encode`] never writes;
/// - [`Malformed`](KeycodeErrorKind::Malformed) when the input ends inside
///   an element.
pub fn decode(bytes: &[u8], limits: Limits) -> Result<Vec<(Value, Order)>, KeycodeError> {
    read::decode(bytes, limits)
}

/// Why keycode bytes were rejected, and where.
///
/// Its `Display` names the offset and the problem, and never shows the
/// input's bytes, strings, or keys, apart from a byte that starts no
/// element, so it is safe to log. For [`KeycodeErrorKind::Malformed`], its
/// [`source`](Error::source) says what was being read and what went wrong
/// there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeycodeError {
    kind: KeycodeErrorKind,
    offset: u64,
}

impl KeycodeError {
    const fn new(offset: u64, kind: KeycodeErrorKind) -> Self {
        Self { kind, offset }
    }

    /// What was wrong.
    #[must_use]
    pub const fn kind(&self) -> &KeycodeErrorKind {
        &self.kind
    }

    /// The byte offset in the input where the problem starts: `0` for the
    /// input's length, the first byte of an element that starts with an
    /// unknown byte, of a non-canonical number, of an object entry that
    /// isn't a String, of a repeated key, or of too deep a container, the
    /// `0x00` (or, descending, `0xFF`) that starts an invalid escape, and
    /// the first byte of a string that isn't UTF-8. For
    /// [`KeycodeErrorKind::Malformed`], it is where the read that ran past
    /// the end of the input began.
    #[must_use]
    pub const fn offset(&self) -> u64 {
        self.offset
    }
}

impl fmt::Display for KeycodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "keycode at offset {}: {}", self.offset, self.kind)
    }
}

impl Error for KeycodeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match &self.kind {
            KeycodeErrorKind::InvalidUtf8(e) => Some(e),
            KeycodeErrorKind::Malformed(e) => Some(e),
            KeycodeErrorKind::TooLong { .. }
            | KeycodeErrorKind::UnknownTag { .. }
            | KeycodeErrorKind::NonCanonicalNumber
            | KeycodeErrorKind::InvalidEscape
            | KeycodeErrorKind::KeyNotString
            | KeycodeErrorKind::DuplicateKey { .. }
            | KeycodeErrorKind::TooDeep { .. } => None,
        }
    }
}

/// What was wrong with keycode bytes.
///
/// The two limit kinds ([`TooLong`](Self::TooLong) and
/// [`TooDeep`](Self::TooDeep)) mean the bytes may be a valid key over the
/// caller's `Limits`. Every other kind means they aren't one.
///
/// New variants may be added in any release.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeycodeErrorKind {
    /// The input is longer than [`Limits::max_key_bytes`].
    TooLong {
        /// The limit.
        max: usize,
        /// The input's length in bytes.
        found: usize,
    },
    /// A byte where an element starts that names no type in that element's
    /// order. At the start of a key's element, that is a byte that is
    /// neither a tag nor an inverted tag; inside an element, it is a byte
    /// that isn't a tag in the element's order.
    UnknownTag {
        /// The byte, as it is in the input.
        tag: u8,
    },
    /// A number that [`encode`] would write differently: an order key of
    /// NaN, which has its own tag, or of `-0.0`, which is written as `0.0`,
    /// or a correction that doesn't make the number an `i64` whose nearest
    /// `f64` is the order key's.
    NonCanonicalNumber,
    /// A String or Bytes element with an escape other than `0x00 0xFF` (an
    /// escaped `0x00`) or `0x00 0x01` (the end), inverted in a descending
    /// element.
    InvalidEscape,
    /// A String element, or an object key, that isn't UTF-8 once
    /// unescaped; the error is its source, and its offsets count from the
    /// start of the unescaped string.
    InvalidUtf8(Utf8Error),
    /// An object entry that doesn't start with a String element.
    KeyNotString,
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
    /// The input ends inside an element. The context, which is the source,
    /// says what was being read.
    Malformed(Context<CoreError>),
}

impl fmt::Display for KeycodeErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong { max, found } => {
                write!(f, "the key is {found} bytes, over the limit of {max}")
            }
            Self::UnknownTag { tag } => write!(f, "byte 0x{tag:02X} starts no element"),
            Self::NonCanonicalNumber => f.write_str("a number is not in its one encoding"),
            Self::InvalidEscape => f.write_str("a string or byte string has an invalid escape"),
            Self::InvalidUtf8(_) => f.write_str("a string or key is not UTF-8"),
            Self::KeyNotString => f.write_str("an object key is not a string"),
            Self::DuplicateKey { .. } => {
                f.write_str("a key repeats an earlier key of the same object")
            }
            Self::TooDeep { max } => {
                write!(f, "arrays and objects are nested more than {max} deep")
            }
            Self::Malformed(_) => f.write_str("the key ends inside an element"),
        }
    }
}
