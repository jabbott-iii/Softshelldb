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

//! The keycode encoder. It writes each part's ascending element, then
//! inverts the element's bytes if the part is descending. It recurses once
//! per level of nesting and visits each value once.

use super::{
    ARRAY, BYTES, END, ESCAPE, ESCAPED_ZERO, FALSE, ID, KeyPart, NAN, NULL, NUMBER, OBJECT, Order,
    SIGN_16, SIGN_64, STRING, STRING_END, TIMESTAMP, TRUE,
};
use crate::value::Value;

pub(super) fn encode(parts: &[KeyPart<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    for part in parts {
        let start = out.len();
        element(&mut out, part.value);
        if part.order == Order::Desc {
            for byte in out.iter_mut().skip(start) {
                *byte = !*byte;
            }
        }
    }
    out
}

/// Appends `value`'s ascending element to `out`.
fn element(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Null => out.push(NULL),
        Value::Bool(false) => out.push(FALSE),
        Value::Bool(true) => out.push(TRUE),
        Value::Int(i) => {
            let (nearest, correction) = split_int(*i);
            number(out, nearest, correction);
        }
        Value::Float(f) if f.is_nan() => out.push(NAN),
        Value::Float(f) => number(out, *f, 0),
        Value::String(s) => escaped(out, STRING, s.as_bytes()),
        Value::Bytes(b) => escaped(out, BYTES, b),
        Value::Id(id) => {
            out.push(ID);
            out.extend_from_slice(&id.to_bytes());
        }
        Value::Timestamp(t) => {
            out.push(TIMESTAMP);
            out.extend_from_slice(&(t.as_nanos().cast_unsigned() ^ SIGN_64).to_be_bytes());
        }
        Value::Array(items) => {
            out.push(ARRAY);
            for item in items {
                element(out, item);
            }
            out.push(END);
        }
        Value::Object(object) => {
            out.push(OBJECT);
            for (key, value) in object {
                escaped(out, STRING, key.as_bytes());
                element(out, value);
            }
            out.push(END);
        }
    }
}

/// `i` as its nearest `f64` and the exact difference from it.
pub(super) fn split_int(i: i64) -> (f64, i16) {
    // `as` rounds to the nearest `f64`, ties to even; `From` has no
    // conversion that rounds.
    let nearest = i as f64;
    // `nearest` is a whole number in [-2^63, 2^63], so `as` gives it
    // exactly, and the subtraction can't overflow an `i128`.
    let difference = i128::from(i) - nearest as i128;
    let correction = i16::try_from(difference)
        .expect("an `i64` is at most 512 from its nearest `f64`, which a 1,024 gap leaves");
    (nearest, correction)
}

/// Appends a Number element: the order key of `nearest`, a finite or
/// infinite non-NaN float, then `correction`.
fn number(out: &mut Vec<u8>, nearest: f64, correction: i16) {
    out.push(NUMBER);
    out.extend_from_slice(&order_key(nearest).to_be_bytes());
    out.extend_from_slice(&(correction.cast_unsigned() ^ SIGN_16).to_be_bytes());
}

/// The bits of `f`, mapped so that they sort as the floats do: the sign
/// bit set for a positive float, and every bit inverted for a negative one.
/// `-0.0` maps as `0.0`.
pub(super) fn order_key(f: f64) -> u64 {
    // `-0.0 == 0.0`, so this replaces `-0.0` with `0.0`.
    let f = if f == 0.0 { 0.0 } else { f };
    let bits = f.to_bits();
    if bits & SIGN_64 == 0 {
        bits | SIGN_64
    } else {
        !bits
    }
}

/// Appends `tag`, then `bytes` with each `0x00` escaped, then the end.
fn escaped(out: &mut Vec<u8>, tag: u8, bytes: &[u8]) {
    out.push(tag);
    for &byte in bytes {
        if byte == ESCAPE {
            out.extend_from_slice(&[ESCAPE, ESCAPED_ZERO]);
        } else {
            out.push(byte);
        }
    }
    out.extend_from_slice(&[ESCAPE, STRING_END]);
}
