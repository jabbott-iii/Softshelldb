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

//! The SDOC encoder. A container's byte length comes before its entries,
//! so the encoder makes two passes: [`measure`] works out every
//! container's length, children before parents, and [`write`] writes the
//! bytes. Both recurse once per level of nesting, and together they visit
//! each value twice, so encoding takes time linear in the value's size.

use std::vec;

use softshell_core::bytes::ByteWriter;
use softshell_core::varint;

use super::{
    ARRAY, BYTES, CANONICAL_NAN, FALSE, FLOAT, ID, INT, NULL, OBJECT, STRING, TIMESTAMP, TRUE,
    VERSION,
};
use crate::value::Value;

pub(super) fn encode(value: &Value) -> Vec<u8> {
    let mut lengths = Vec::new();
    measure(value, &mut lengths);
    let mut w = ByteWriter::new();
    w.write_u8(VERSION);
    write(&mut w, value, &mut lengths.into_iter());
    w.into_vec()
}

/// The size of `value`'s encoding, tag included. Records each container's
/// byte length in `lengths`, in the order [`write`] reaches the
/// containers: a parent before its children.
fn measure(value: &Value, lengths: &mut Vec<usize>) -> usize {
    match value {
        Value::Null | Value::Bool(_) => 1,
        Value::Int(i) => 1_usize.saturating_add(varint_len(zigzag(*i))),
        Value::Float(_) => 9,
        Value::String(s) => tagged(s.len()),
        Value::Bytes(b) => tagged(b.len()),
        Value::Timestamp(t) => 1_usize.saturating_add(varint_len(zigzag(t.as_nanos()))),
        Value::Id(_) => 17,
        Value::Array(items) => {
            let slot = reserve(lengths);
            let body = items.iter().fold(len_len(items.len()), |sum, item| {
                sum.saturating_add(measure(item, lengths))
            });
            record(lengths, slot, body)
        }
        Value::Object(object) => {
            let slot = reserve(lengths);
            let body = object
                .iter()
                .fold(len_len(object.len()), |sum, (key, value)| {
                    sum.saturating_add(len_len(key.len()))
                        .saturating_add(key.len())
                        .saturating_add(measure(value, lengths))
                });
            record(lengths, slot, body)
        }
    }
}

/// Holds a place in `lengths` for a container whose length isn't known
/// until its children are measured.
fn reserve(lengths: &mut Vec<usize>) -> usize {
    lengths.push(0);
    lengths.len().saturating_sub(1)
}

/// Fills in the container length held at `slot`, and returns the
/// container's whole size.
fn record(lengths: &mut [usize], slot: usize, body: usize) -> usize {
    if let Some(length) = lengths.get_mut(slot) {
        *length = body;
    }
    tagged(body)
}

/// The size of a tag, a length varint, and `len` bytes.
fn tagged(len: usize) -> usize {
    1_usize.saturating_add(len_len(len)).saturating_add(len)
}

/// The size of the varint of `len`.
fn len_len(len: usize) -> usize {
    varint_len(u64::try_from(len).unwrap_or(u64::MAX))
}

/// The size of the canonical varint of `n`: one byte per started group of
/// 7 bits, and one byte for zero.
const fn varint_len(mut n: u64) -> usize {
    let mut len = 1;
    while n >= 0x80 {
        n >>= 7;
        len += 1;
    }
    len
}

/// Zigzag, as [`varint::write_i64`] applies it: `0, -1, 1, -2, …` become
/// `0, 1, 2, 3, …`.
const fn zigzag(value: i64) -> u64 {
    value.cast_unsigned().wrapping_shl(1) ^ value.wrapping_shr(63).cast_unsigned()
}

fn write(w: &mut ByteWriter, value: &Value, lengths: &mut vec::IntoIter<usize>) {
    match value {
        Value::Null => w.write_u8(NULL),
        Value::Bool(false) => w.write_u8(FALSE),
        Value::Bool(true) => w.write_u8(TRUE),
        Value::Int(i) => {
            w.write_u8(INT);
            varint::write_i64(w, *i);
        }
        Value::Float(f) => {
            w.write_u8(FLOAT);
            let bits = if f.is_nan() {
                CANONICAL_NAN
            } else {
                f.to_bits()
            };
            w.write_u64_le(bits);
        }
        Value::String(s) => {
            w.write_u8(STRING);
            varint::write_len(w, s.len());
            w.write_bytes(s.as_bytes());
        }
        Value::Bytes(b) => {
            w.write_u8(BYTES);
            varint::write_len(w, b.len());
            w.write_bytes(b);
        }
        Value::Timestamp(t) => {
            w.write_u8(TIMESTAMP);
            varint::write_i64(w, t.as_nanos());
        }
        Value::Id(id) => {
            w.write_u8(ID);
            w.write_bytes(&id.to_bytes());
        }
        Value::Array(items) => {
            w.write_u8(ARRAY);
            varint::write_len(w, next_length(lengths));
            varint::write_len(w, items.len());
            for item in items {
                write(w, item, lengths);
            }
        }
        Value::Object(object) => {
            w.write_u8(OBJECT);
            varint::write_len(w, next_length(lengths));
            varint::write_len(w, object.len());
            for (key, value) in object.iter() {
                varint::write_len(w, key.len());
                w.write_bytes(key.as_bytes());
                write(w, value, lengths);
            }
        }
    }
}

fn next_length(lengths: &mut vec::IntoIter<usize>) -> usize {
    lengths
        .next()
        .expect("`measure` records one length per container, in the order `write` reaches them")
}
