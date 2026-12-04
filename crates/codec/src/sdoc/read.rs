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

//! The SDOC decoder, and the field reader that steps over values without
//! decoding them. Every read goes through a [`ByteReader`], so no input
//! can index out of bounds, and every declared size is checked against
//! its limit and the bytes that remain before it sizes anything.

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

use std::num::NonZeroUsize;

use softshell_core::bytes::ByteReader;
use softshell_core::clock::Timestamp;
use softshell_core::error::{Context, CoreError};
use softshell_core::id::Id;
use softshell_core::limits::Limits;
use softshell_core::varint;

use super::{
    ARRAY, BYTES, CANONICAL_NAN, FALSE, FLOAT, ID, INT, NULL, OBJECT, STRING, SdocError,
    SdocErrorKind, TIMESTAMP, TRUE, VERSION,
};
use crate::value::{self, Object, Value};

/// The most entries a container's vector is given room for before its
/// entries decode. A count is checked against the bytes of its own
/// container, but each level of nesting counts against the same bytes, so
/// reserving the full count at every level could reserve far more than the
/// input holds. Past this, the vector grows as entries decode.
const MAX_RESERVED: usize = 1024;

/// The fewest bytes an array element takes: its tag.
const MIN_ELEMENT_BYTES: NonZeroUsize = NonZeroUsize::MIN;

/// The fewest bytes an object field takes: a key length of zero, and a
/// tag.
const MIN_FIELD_BYTES: NonZeroUsize = match NonZeroUsize::new(2) {
    Some(n) => n,
    None => NonZeroUsize::MIN,
};

pub(super) fn decode(bytes: &[u8], limits: Limits) -> Result<Value, SdocError> {
    let mut r = document(bytes, limits)?;
    let value = Decoder { limits }.value(&mut r, 0)?;
    finish(&r, "checking that the document ends after its value")?;
    Ok(value)
}

pub(super) fn decode_value(bytes: &[u8], limits: Limits) -> Result<Value, SdocError> {
    check_size(bytes, limits)?;
    let mut r = ByteReader::new(bytes);
    let value = Decoder { limits }.value(&mut r, 0)?;
    finish(&r, "checking that the input ends after its value")?;
    Ok(value)
}

pub(super) fn field<'a>(
    bytes: &'a [u8],
    name: &str,
    limits: Limits,
) -> Result<Option<&'a [u8]>, SdocError> {
    let mut r = document(bytes, limits)?;
    let mut top = r.clone();
    if read_tag(&mut top)? != OBJECT {
        skip(&mut r, limits)?;
        finish(&r, "checking that the document ends after its value")?;
        return Ok(None);
    }
    let mut body = container(&mut top)?;
    finish(&top, "checking that the document ends after its value")?;
    let count = count(&mut body, limits, MIN_FIELD_BYTES)?;
    for _ in 0..count {
        let (_, key) = string_bytes(&mut body, limits)?;
        let value = skip(&mut body, limits)?;
        if key == name.as_bytes() {
            return Ok(Some(value));
        }
    }
    finish(&body, "checking that an object ends after its last field")?;
    Ok(None)
}

/// A reader over `bytes` past the version byte, once the length and the
/// version are checked.
fn document(bytes: &[u8], limits: Limits) -> Result<ByteReader<'_>, SdocError> {
    check_size(bytes, limits)?;
    let mut r = ByteReader::new(bytes);
    let version = r
        .read_u8()
        .map_err(|e| malformed(e, "reading the version byte"))?;
    if version != VERSION {
        return Err(SdocError::new(
            0,
            SdocErrorKind::UnsupportedVersion { found: version },
        ));
    }
    Ok(r)
}

fn check_size(bytes: &[u8], limits: Limits) -> Result<(), SdocError> {
    if bytes.len() > limits.max_document_bytes {
        return Err(SdocError::new(
            0,
            SdocErrorKind::TooLarge {
                max: limits.max_document_bytes,
                found: bytes.len(),
            },
        ));
    }
    Ok(())
}

/// Decodes values under one set of limits.
struct Decoder {
    limits: Limits,
}

impl Decoder {
    /// Decodes the value at `r`, which `depth` arrays and objects enclose.
    fn value(&self, r: &mut ByteReader<'_>, depth: usize) -> Result<Value, SdocError> {
        let at = r.offset();
        let value = match read_tag(r)? {
            NULL => Value::Null,
            FALSE => Value::Bool(false),
            TRUE => Value::Bool(true),
            INT => Value::Int(varint::read_i64(r).map_err(|e| malformed(e, "reading an Int"))?),
            FLOAT => Value::Float(float(r, at)?),
            STRING => Value::String(string(r, self.limits)?.to_owned()),
            BYTES => Value::Bytes(string_bytes(r, self.limits)?.1.to_vec()),
            TIMESTAMP => {
                let nanos = varint::read_i64(r).map_err(|e| malformed(e, "reading a Timestamp"))?;
                Value::Timestamp(Timestamp::from_nanos(nanos))
            }
            ID => {
                let bytes = r.read_array().map_err(|e| malformed(e, "reading an Id"))?;
                Value::Id(Id::from_bytes(bytes))
            }
            ARRAY => {
                let level = self.nest(depth, at)?;
                Value::Array(self.array(r, level)?)
            }
            OBJECT => {
                let level = self.nest(depth, at)?;
                Value::Object(self.object(r, level)?)
            }
            tag => return Err(SdocError::new(at, SdocErrorKind::UnknownTag { tag })),
        };
        Ok(value)
    }

    /// The nesting level of a container at `at` that `depth` containers
    /// enclose, or [`SdocErrorKind::TooDeep`] if it is over the limit.
    fn nest(&self, depth: usize, at: u64) -> Result<usize, SdocError> {
        let level = depth.saturating_add(1);
        if level > self.limits.max_depth {
            return Err(SdocError::new(
                at,
                SdocErrorKind::TooDeep {
                    max: self.limits.max_depth,
                },
            ));
        }
        Ok(level)
    }

    /// An array's body, at nesting `level`.
    fn array(&self, r: &mut ByteReader<'_>, level: usize) -> Result<Vec<Value>, SdocError> {
        let mut body = container(r)?;
        let count = count(&mut body, self.limits, MIN_ELEMENT_BYTES)?;
        let mut items = Vec::with_capacity(count.min(MAX_RESERVED));
        for _ in 0..count {
            items.push(self.value(&mut body, level)?);
        }
        finish(&body, "checking that an array ends after its last element")?;
        Ok(items)
    }

    /// An object's body, at nesting `level`.
    fn object(&self, r: &mut ByteReader<'_>, level: usize) -> Result<Object, SdocError> {
        let start = r.offset();
        let mut body = container(r)?;
        let count = count(&mut body, self.limits, MIN_FIELD_BYTES)?;
        let reserve = count.min(MAX_RESERVED);
        let mut entries = Vec::with_capacity(reserve);
        let mut key_offsets = Vec::with_capacity(reserve);
        for _ in 0..count {
            key_offsets.push(body.offset());
            let key = string(&mut body, self.limits)?.to_owned();
            let value = self.value(&mut body, level)?;
            entries.push((key, value));
        }
        finish(&body, "checking that an object ends after its last field")?;
        if let Some(index) = value::first_duplicate(&entries) {
            let at = key_offsets.get(index).copied().unwrap_or(start);
            let key = entries
                .into_iter()
                .nth(index)
                .map(|(key, _)| key)
                .unwrap_or_default();
            return Err(SdocError::new(at, SdocErrorKind::DuplicateKey { key }));
        }
        Ok(Object::from_unique(entries))
    }
}

/// Steps over the value at `r` and returns its bytes, tag included. It
/// reads only the value's framing: tags, varints, and lengths, with
/// strings against `max_string_bytes`. It never recurses: a container is
/// stepped over by its byte length.
fn skip<'a>(r: &mut ByteReader<'a>, limits: Limits) -> Result<&'a [u8], SdocError> {
    let mut start = r.clone();
    let at = r.offset();
    match read_tag(r)? {
        NULL | FALSE | TRUE => {}
        INT => {
            varint::read_u64(r).map_err(|e| malformed(e, "reading an Int"))?;
        }
        TIMESTAMP => {
            varint::read_u64(r).map_err(|e| malformed(e, "reading a Timestamp"))?;
        }
        FLOAT => {
            r.read_u64_le()
                .map_err(|e| malformed(e, "reading a Float"))?;
        }
        STRING | BYTES => {
            string_bytes(r, limits)?;
        }
        ID => {
            r.read_array::<16>()
                .map_err(|e| malformed(e, "reading an Id"))?;
        }
        ARRAY | OBJECT => {
            container(r)?;
        }
        tag => return Err(SdocError::new(at, SdocErrorKind::UnknownTag { tag })),
    }
    // `r` is `start` advanced past the value, so this never fails.
    let len = r.position().saturating_sub(start.position());
    start
        .read_bytes(len)
        .map_err(|e| malformed(e, "taking the bytes of a value"))
}

fn read_tag(r: &mut ByteReader<'_>) -> Result<u8, SdocError> {
    r.read_u8().map_err(|e| malformed(e, "reading a tag"))
}

/// A float's payload, after its tag at `at`.
fn float(r: &mut ByteReader<'_>, at: u64) -> Result<f64, SdocError> {
    let bits = r
        .read_u64_le()
        .map_err(|e| malformed(e, "reading a Float"))?;
    let float = f64::from_bits(bits);
    if float.is_nan() && bits != CANONICAL_NAN {
        return Err(SdocError::new(at, SdocErrorKind::NonCanonicalNan { bits }));
    }
    Ok(float)
}

/// A string's or key's length and bytes, checked as UTF-8.
fn string<'a>(r: &mut ByteReader<'a>, limits: Limits) -> Result<&'a str, SdocError> {
    let (at, bytes) = string_bytes(r, limits)?;
    std::str::from_utf8(bytes).map_err(|e| {
        let valid = u64::try_from(e.valid_up_to()).unwrap_or(u64::MAX);
        SdocError::new(at.saturating_add(valid), SdocErrorKind::InvalidUtf8(e))
    })
}

/// A length against `max_string_bytes`, then that many bytes, with the
/// offset of the first.
fn string_bytes<'a>(r: &mut ByteReader<'a>, limits: Limits) -> Result<(u64, &'a [u8]), SdocError> {
    let max = limits.max_string_bytes;
    let len = varint::read_len(r, max).map_err(|e| match e {
        CoreError::LimitExceeded { offset, found, .. } => {
            SdocError::new(offset, SdocErrorKind::StringTooLong { max, found })
        }
        e => malformed(e, "reading a string length"),
    })?;
    let at = r.offset();
    let bytes = r
        .read_bytes(len)
        .map_err(|e| malformed(e, "reading a string"))?;
    Ok((at, bytes))
}

/// A container's byte length, then a reader over that many bytes. The
/// length is checked against the input only: the document's own limit
/// already bounds it.
fn container<'a>(r: &mut ByteReader<'a>) -> Result<ByteReader<'a>, SdocError> {
    let len = varint::read_len(r, usize::MAX)
        .map_err(|e| malformed(e, "reading a container's byte length"))?;
    r.sub_reader(len)
        .map_err(|e| malformed(e, "reading a container"))
}

/// A container's count against `max_entries`, and against the bytes of
/// its body, at `min_item_bytes` an entry.
fn count(
    body: &mut ByteReader<'_>,
    limits: Limits,
    min_item_bytes: NonZeroUsize,
) -> Result<usize, SdocError> {
    let max = limits.max_entries;
    varint::read_count(body, max, min_item_bytes).map_err(|e| match e {
        CoreError::LimitExceeded { offset, found, .. } => {
            SdocError::new(offset, SdocErrorKind::TooManyEntries { max, found })
        }
        e => malformed(e, "reading a count"),
    })
}

fn finish(r: &ByteReader<'_>, doing: &'static str) -> Result<(), SdocError> {
    r.finish().map_err(|e| malformed(e, doing))
}

/// [`SdocErrorKind::Malformed`] at the offset `error` names.
fn malformed(error: CoreError, doing: &'static str) -> SdocError {
    let offset = error.offset().unwrap_or(0);
    SdocError::new(offset, SdocErrorKind::Malformed(Context::new(doing, error)))
}
