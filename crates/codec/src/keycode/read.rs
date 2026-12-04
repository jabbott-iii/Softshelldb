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

//! The keycode decoder. Every read goes through a [`ByteReader`], so no
//! input can index out of bounds. Each byte is inverted back to its
//! ascending form as it is read, so one decoder reads both orders. Nothing
//! is sized from the input: strings and containers grow as their bytes
//! are read, and the key's length, checked first, bounds them.

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

use softshell_core::bytes::ByteReader;
use softshell_core::clock::Timestamp;
use softshell_core::error::{Context, CoreError};
use softshell_core::id::Id;
use softshell_core::limits::Limits;

use super::write::split_int;
use super::{
    ARRAY, BYTES, CANONICAL_NAN, END, ESCAPE, ESCAPED_ZERO, FALSE, ID, KeycodeError,
    KeycodeErrorKind, NAN, NULL, NUMBER, OBJECT, Order, SIGN_16, SIGN_64, STRING, STRING_END,
    TIMESTAMP, TRUE,
};
use crate::value::{self, Object, Value};

/// 2^63, the first `f64` above every `i64`.
const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;

/// The bits of `-0.0`, which no number element holds.
const NEGATIVE_ZERO: u64 = SIGN_64;

pub(super) fn decode(bytes: &[u8], limits: Limits) -> Result<Vec<(Value, Order)>, KeycodeError> {
    if bytes.len() > limits.max_key_bytes {
        return Err(KeycodeError::new(
            0,
            KeycodeErrorKind::TooLong {
                max: limits.max_key_bytes,
                found: bytes.len(),
            },
        ));
    }
    let mut decoder = Decoder {
        r: ByteReader::new(bytes),
        mask: 0,
        max_depth: limits.max_depth,
    };
    let mut parts = Vec::new();
    while decoder.r.remaining() > 0 {
        let at = decoder.r.offset();
        let first = decoder
            .r
            .read_u8()
            .map_err(|e| malformed(e, "reading a tag"))?;
        let order = if is_tag(first) {
            Order::Asc
        } else if is_tag(!first) {
            Order::Desc
        } else {
            return Err(KeycodeError::new(
                at,
                KeycodeErrorKind::UnknownTag { tag: first },
            ));
        };
        decoder.mask = match order {
            Order::Asc => 0x00,
            Order::Desc => 0xFF,
        };
        let value = decoder.value(first, at, 0)?;
        parts.push((value, order));
    }
    Ok(parts)
}

/// Whether `byte` is the tag of an ascending element.
const fn is_tag(byte: u8) -> bool {
    matches!(
        byte,
        NULL | FALSE | TRUE | NUMBER | NAN | STRING | BYTES | ID | TIMESTAMP | ARRAY | OBJECT
    )
}

/// Decodes the elements of one key, one order at a time.
struct Decoder<'a> {
    r: ByteReader<'a>,
    /// `0x00` in an ascending element, and `0xFF` in a descending one: each
    /// byte read is XORed with it to give the ascending byte.
    mask: u8,
    max_depth: usize,
}

impl Decoder<'_> {
    /// The next byte, in its ascending form.
    fn byte(&mut self, doing: &'static str) -> Result<u8, KeycodeError> {
        let byte = self.r.read_u8().map_err(|e| malformed(e, doing))?;
        Ok(byte ^ self.mask)
    }

    /// The next `N` bytes, in their ascending form.
    fn bytes<const N: usize>(&mut self, doing: &'static str) -> Result<[u8; N], KeycodeError> {
        let mut bytes = self.r.read_array::<N>().map_err(|e| malformed(e, doing))?;
        for byte in &mut bytes {
            *byte ^= self.mask;
        }
        Ok(bytes)
    }

    /// The next element, which `depth` arrays and objects enclose.
    fn element(&mut self, depth: usize) -> Result<Value, KeycodeError> {
        let at = self.r.offset();
        let raw = self
            .r
            .read_u8()
            .map_err(|e| malformed(e, "reading a tag"))?;
        self.value(raw, at, depth)
    }

    /// The rest of the element whose first byte, `raw`, as it is in the
    /// input, was at `at`.
    fn value(&mut self, raw: u8, at: u64, depth: usize) -> Result<Value, KeycodeError> {
        let value = match raw ^ self.mask {
            NULL => Value::Null,
            FALSE => Value::Bool(false),
            TRUE => Value::Bool(true),
            NUMBER => self.number(at)?,
            NAN => Value::Float(f64::from_bits(CANONICAL_NAN)),
            STRING => Value::String(self.string()?),
            BYTES => Value::Bytes(self.escaped("reading a byte string")?),
            ID => Value::Id(Id::from_bytes(self.bytes("reading an Id")?)),
            TIMESTAMP => {
                let flipped = u64::from_be_bytes(self.bytes("reading a Timestamp")?);
                Value::Timestamp(Timestamp::from_nanos((flipped ^ SIGN_64).cast_signed()))
            }
            ARRAY => {
                let level = self.nest(depth, at)?;
                Value::Array(self.array(level)?)
            }
            OBJECT => {
                let level = self.nest(depth, at)?;
                Value::Object(self.object(level)?)
            }
            _ => {
                return Err(KeycodeError::new(
                    at,
                    KeycodeErrorKind::UnknownTag { tag: raw },
                ));
            }
        };
        Ok(value)
    }

    /// The nesting level of a container at `at` that `depth` containers
    /// enclose, or [`KeycodeErrorKind::TooDeep`] if it is over the limit.
    fn nest(&self, depth: usize, at: u64) -> Result<usize, KeycodeError> {
        let level = depth.saturating_add(1);
        if level > self.max_depth {
            return Err(KeycodeError::new(
                at,
                KeycodeErrorKind::TooDeep {
                    max: self.max_depth,
                },
            ));
        }
        Ok(level)
    }

    /// A Number element's order key and correction, after its tag at `at`.
    fn number(&mut self, at: u64) -> Result<Value, KeycodeError> {
        let key = u64::from_be_bytes(self.bytes("reading a number")?);
        let correction = u16::from_be_bytes(self.bytes("reading a number's correction")?);
        let bits = if key & SIGN_64 == 0 {
            !key
        } else {
            key ^ SIGN_64
        };
        number(bits, (correction ^ SIGN_16).cast_signed())
            .ok_or(KeycodeError::new(at, KeycodeErrorKind::NonCanonicalNumber))
    }

    /// A String element's text, after its tag.
    fn string(&mut self) -> Result<String, KeycodeError> {
        let start = self.r.offset();
        let bytes = self.escaped("reading a string")?;
        String::from_utf8(bytes).map_err(|e| {
            // Each `0x00` before the first invalid byte took two bytes of
            // the input.
            let valid = e.utf8_error().valid_up_to();
            let zeros = e.as_bytes().iter().take(valid).filter(|&&b| b == 0).count();
            let skipped = u64::try_from(valid.saturating_add(zeros)).unwrap_or(u64::MAX);
            KeycodeError::new(
                start.saturating_add(skipped),
                KeycodeErrorKind::InvalidUtf8(e.utf8_error()),
            )
        })
    }

    /// The unescaped bytes of a String or Bytes element, after its tag,
    /// through its end.
    fn escaped(&mut self, doing: &'static str) -> Result<Vec<u8>, KeycodeError> {
        let mut bytes = Vec::new();
        loop {
            let at = self.r.offset();
            match self.byte(doing)? {
                ESCAPE => match self.byte(doing)? {
                    ESCAPED_ZERO => bytes.push(0),
                    STRING_END => return Ok(bytes),
                    _ => return Err(KeycodeError::new(at, KeycodeErrorKind::InvalidEscape)),
                },
                byte => bytes.push(byte),
            }
        }
    }

    /// An array's elements through its end, at nesting `level`.
    fn array(&mut self, level: usize) -> Result<Vec<Value>, KeycodeError> {
        let mut items = Vec::new();
        loop {
            let at = self.r.offset();
            let raw = self
                .r
                .read_u8()
                .map_err(|e| malformed(e, "reading an array element"))?;
            if raw ^ self.mask == END {
                return Ok(items);
            }
            items.push(self.value(raw, at, level)?);
        }
    }

    /// An object's entries through its end, at nesting `level`.
    fn object(&mut self, level: usize) -> Result<Object, KeycodeError> {
        let mut entries = Vec::new();
        let mut key_offsets = Vec::new();
        loop {
            let at = self.r.offset();
            match self.byte("reading an object key")? {
                END => break,
                STRING => {
                    key_offsets.push(at);
                    let key = self.string()?;
                    let value = self.element(level)?;
                    entries.push((key, value));
                }
                _ => return Err(KeycodeError::new(at, KeycodeErrorKind::KeyNotString)),
            }
        }
        if let Some(index) = value::first_duplicate(&entries) {
            let at = key_offsets.get(index).copied().unwrap_or(0);
            let key = entries
                .into_iter()
                .nth(index)
                .map(|(key, _)| key)
                .unwrap_or_default();
            return Err(KeycodeError::new(
                at,
                KeycodeErrorKind::DuplicateKey { key },
            ));
        }
        Ok(Object::from_unique(entries))
    }
}

/// The number whose order key holds the float `bits` and whose correction
/// is `correction`, or `None` if [`encode`](super::encode) never writes
/// that pair.
fn number(bits: u64, correction: i16) -> Option<Value> {
    let nearest = f64::from_bits(bits);
    if nearest.is_nan() || bits == NEGATIVE_ZERO {
        return None;
    }
    if correction == 0 {
        let whole = nearest.trunc() == nearest && (-TWO_POW_63..TWO_POW_63).contains(&nearest);
        // A whole number in [-2^63, 2^63) is exactly an `i64`.
        return Some(if whole {
            Value::Int(nearest as i64)
        } else {
            Value::Float(nearest)
        });
    }
    // `as` truncates a float that isn't whole and saturates one outside the
    // `i128` range. Either way, no `i64` has it as its nearest `f64`, so the
    // check below rejects it.
    let int = (nearest as i128).checked_add(i128::from(correction))?;
    let int = i64::try_from(int).ok()?;
    // `int` is `nearest` plus `correction`, so when `nearest` is the
    // nearest `f64` to `int`, `correction` is the one `encode` writes.
    let (again, _) = split_int(int);
    (again.to_bits() == bits).then_some(Value::Int(int))
}

/// [`KeycodeErrorKind::Malformed`] at the offset `error` names.
fn malformed(error: CoreError, doing: &'static str) -> KeycodeError {
    let offset = error.offset().unwrap_or(0);
    KeycodeError::new(
        offset,
        KeycodeErrorKind::Malformed(Context::new(doing, error)),
    )
}
