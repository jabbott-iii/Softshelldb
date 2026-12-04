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

use std::cell::Cell;
use std::cmp::Ordering;
use std::error::Error as _;

use softshell_core::clock::Timestamp;
use softshell_core::error::{Chain, Context, CoreError};
use softshell_core::id::Id;
use softshell_core::limits::Limits;
use softshell_core::rng::Pcg32;
use softshell_core::testing::check_sized;

use super::*;
use crate::test_values;
use crate::value::{Object, value};

use KeycodeErrorKind as K;

const TWO_POW_53: i64 = 1 << 53;
const TWO_POW_62: i64 = 1 << 62;
const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;

fn defaults() -> Limits {
    Limits::default()
}

/// The key of `parts`, each given as a value and an order.
fn key(parts: &[(Value, Order)]) -> Vec<u8> {
    let parts: Vec<KeyPart<'_>> = parts
        .iter()
        .map(|(value, order)| KeyPart {
            value,
            order: *order,
        })
        .collect();
    encode(&parts)
}

fn asc(value: &Value) -> Vec<u8> {
    encode(&[KeyPart::asc(value)])
}

fn desc(value: &Value) -> Vec<u8> {
    encode(&[KeyPart::desc(value)])
}

fn decoded(bytes: &[u8]) -> Vec<(Value, Order)> {
    decode(bytes, defaults()).unwrap_or_else(|e| panic!("{bytes:02X?}: {e}"))
}

/// What `decode` returns for `value`: every whole number in the `i64`
/// range as `Int`, and every other number as `Float`.
fn normalized(value: &Value) -> Value {
    match value {
        Value::Float(f) if f.trunc() == *f && (-TWO_POW_63..TWO_POW_63).contains(f) => {
            Value::Int(*f as i64)
        }
        Value::Array(items) => Value::Array(items.iter().map(normalized).collect()),
        Value::Object(object) => Value::Object(
            Object::try_from(
                object
                    .iter()
                    .map(|(k, v)| (k.to_owned(), normalized(v)))
                    .collect::<Vec<_>>(),
            )
            .unwrap(),
        ),
        other => other.clone(),
    }
}

/// Asserts that `found` holds the values of `expected`, identical, in the
/// same orders.
#[track_caller]
fn assert_parts(found: &[(Value, Order)], expected: &[(Value, Order)]) {
    assert_eq!(found.len(), expected.len(), "{found:?}");
    for ((value, order), (want, want_order)) in found.iter().zip(expected) {
        assert!(
            value.identical(want) && order == want_order,
            "found {found:?}, expected {expected:?}"
        );
    }
}

/// Asserts that `result` is the error `kind` at `offset`.
#[track_caller]
fn assert_error<T: fmt::Debug>(
    result: Result<T, KeycodeError>,
    offset: u64,
    kind: &KeycodeErrorKind,
) {
    let err = result.unwrap_err();
    assert_eq!((err.offset(), err.kind()), (offset, kind), "{err}");
}

/// Asserts that `result` is [`KeycodeErrorKind::Malformed`] at the offset
/// of `error`, which happened while `doing`.
#[track_caller]
fn assert_malformed<T: fmt::Debug>(
    result: Result<T, KeycodeError>,
    doing: &'static str,
    error: CoreError,
) {
    let offset = error.offset().unwrap();
    assert_error(result, offset, &K::Malformed(Context::new(doing, error)));
}

/// A Number element of order key `key` and correction `correction`, both
/// as stored.
fn number_element(key: u64, correction: u16) -> Vec<u8> {
    let mut bytes = vec![NUMBER];
    bytes.extend_from_slice(&key.to_be_bytes());
    bytes.extend_from_slice(&correction.to_be_bytes());
    bytes
}

/// The two tuples compared as keys of one schema: element by element in
/// each element's order, then a shorter prefix first.
fn compare_tuples(a: &[(Value, Order)], b: &[(Value, Order)]) -> Ordering {
    for ((x, order), (y, _)) in a.iter().zip(b) {
        let ordering = match order {
            Order::Asc => x.cmp(y),
            Order::Desc => x.cmp(y).reverse(),
        };
        if ordering.is_ne() {
            return ordering;
        }
    }
    a.len().cmp(&b.len())
}

/// The nesting `value` needs: 1 for an array or object of scalars.
fn depth_of(value: &Value) -> usize {
    match value {
        Value::Array(items) => 1 + items.iter().map(depth_of).max().unwrap_or(0),
        Value::Object(object) => 1 + object.values().map(depth_of).max().unwrap_or(0),
        _ => 0,
    }
}

#[test]
fn encodes_each_type_as_the_spec_lays_out() {
    let id = Id::from_u128(0x0001_0203_0405_0607_0809_0A0B_0C0D_0E0F);
    let cases: Vec<(Value, Vec<u8>)> = vec![
        (Value::Null, vec![0x10]),
        (Value::Bool(false), vec![0x20]),
        (Value::Bool(true), vec![0x21]),
        (
            Value::Int(0),
            vec![0x30, 0x80, 0, 0, 0, 0, 0, 0, 0, 0x80, 0x00],
        ),
        (
            Value::Int(1),
            vec![0x30, 0xBF, 0xF0, 0, 0, 0, 0, 0, 0, 0x80, 0x00],
        ),
        (
            Value::Int(-1),
            vec![
                0x30, 0x40, 0x0F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x80, 0x00,
            ],
        ),
        (
            Value::Float(0.5),
            vec![0x30, 0xBF, 0xE0, 0, 0, 0, 0, 0, 0, 0x80, 0x00],
        ),
        (
            Value::Float(f64::INFINITY),
            vec![0x30, 0xFF, 0xF0, 0, 0, 0, 0, 0, 0, 0x80, 0x00],
        ),
        (
            Value::Float(f64::NEG_INFINITY),
            vec![
                0x30, 0x00, 0x0F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x80, 0x00,
            ],
        ),
        (Value::Float(f64::NAN), vec![0x31]),
        (
            Value::from("a\0b"),
            vec![0x40, 0x61, 0x00, 0xFF, 0x62, 0x00, 0x01],
        ),
        (Value::from(""), vec![0x40, 0x00, 0x01]),
        (Value::Bytes(vec![]), vec![0x50, 0x00, 0x01]),
        (
            Value::Bytes(vec![0, 1, 0xFF]),
            vec![0x50, 0x00, 0xFF, 0x01, 0xFF, 0x00, 0x01],
        ),
        (
            Value::Id(id),
            vec![0x60, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
        ),
        (
            Value::Timestamp(Timestamp::UNIX_EPOCH),
            vec![0x70, 0x80, 0, 0, 0, 0, 0, 0, 0],
        ),
        (
            Value::Timestamp(Timestamp::from_nanos(-1)),
            vec![0x70, 0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF],
        ),
        (
            Value::Timestamp(Timestamp::MIN),
            vec![0x70, 0, 0, 0, 0, 0, 0, 0, 0],
        ),
        (Value::Array(vec![]), vec![0x80, 0x00]),
        (value!([null, true]), vec![0x80, 0x10, 0x21, 0x00]),
        (Value::Object(Object::new()), vec![0x90, 0x00]),
        (
            value!({ "a": null }),
            vec![0x90, 0x40, 0x61, 0x00, 0x01, 0x10, 0x00],
        ),
    ];
    for (value, bytes) in &cases {
        assert_eq!(asc(value), *bytes, "{value:?}");
        assert_parts(&decoded(bytes), &[(value.clone(), Order::Asc)]);
    }
}

#[test]
fn a_correction_holds_the_exact_difference_from_the_nearest_float() {
    // (the Int, the order key of its nearest f64, the stored correction)
    let cases = [
        // 2^53 + 1 rounds to 2^53, the even neighbor.
        (TWO_POW_53 + 1, 0xC340_0000_0000_0000_u64, 0x8001_u16),
        (TWO_POW_53 + 3, 0xC340_0000_0000_0002, 0x7FFF),
        (-TWO_POW_53 - 1, 0x3CBF_FFFF_FFFF_FFFF, 0x7FFF),
        // f64s near 2^62 are 1,024 apart: a tie rounds to the even one, at
        // the full 512 either way.
        (TWO_POW_62 + 512, 0xC3D0_0000_0000_0000, 0x8200),
        (TWO_POW_62 + 1536, 0xC3D0_0000_0000_0002, 0x7E00),
        // i64::MAX rounds up to 2^63, which no i64 is.
        (i64::MAX, 0xC3E0_0000_0000_0000, 0x7FFF),
        (i64::MAX - 510, 0xC3E0_0000_0000_0000, 0x7E01),
        (i64::MAX - 511, 0xC3E0_0000_0000_0000, 0x7E00),
        (i64::MIN, 0x3C1F_FFFF_FFFF_FFFF, 0x8000),
    ];
    for (int, order_key, correction) in cases {
        let bytes = number_element(order_key, correction);
        assert_eq!(asc(&Value::Int(int)), bytes, "{int}");
        assert_parts(&decoded(&bytes), &[(Value::Int(int), Order::Asc)]);
    }
}

#[test]
fn equal_numbers_encode_alike_whatever_their_variant() {
    let pairs = [
        (Value::Int(5), Value::Float(5.0)),
        (Value::Int(0), Value::Float(-0.0)),
        (Value::Float(0.0), Value::Float(-0.0)),
        (
            Value::Int(TWO_POW_53),
            Value::Float(9_007_199_254_740_992.0),
        ),
        (Value::Int(i64::MIN), Value::Float(-TWO_POW_63)),
        (
            Value::Float(f64::NAN),
            Value::Float(f64::from_bits(0xFFF8_0000_0000_0001)),
        ),
        (
            Value::Float(f64::NAN),
            Value::Float(f64::from_bits(0x7FF0_0000_0000_0001)),
        ),
        (value!([1, { "a": 2 }]), value!([1.0, { "a": 2.0 }])),
    ];
    for (a, b) in &pairs {
        assert_eq!(asc(a), asc(b), "{a:?} and {b:?}");
        assert_eq!(desc(a), desc(b), "{a:?} and {b:?}");
    }
}

#[test]
fn decoding_gives_int_for_whole_numbers_in_range_and_float_otherwise() {
    let cases = [
        (Value::Float(5.0), Value::Int(5)),
        (Value::Float(-0.0), Value::Int(0)),
        (Value::Float(-TWO_POW_63), Value::Int(i64::MIN)),
        (Value::Float(TWO_POW_63), Value::Float(TWO_POW_63)),
        (Value::Float(1e300), Value::Float(1e300)),
        (Value::Float(-1.5), Value::Float(-1.5)),
        (
            Value::Float(f64::NEG_INFINITY),
            Value::Float(f64::NEG_INFINITY),
        ),
        (
            Value::Float(f64::from_bits(0x7FF0_0000_0000_0001)),
            Value::Float(f64::NAN),
        ),
    ];
    for (value, expected) in &cases {
        assert_parts(&decoded(&asc(value)), &[(expected.clone(), Order::Asc)]);
        assert_parts(&decoded(&desc(value)), &[(expected.clone(), Order::Desc)]);
    }
    let nan = decoded(&asc(&Value::Float(f64::NAN)));
    assert_eq!(nan[0].0.as_f64().map(f64::to_bits), Some(CANONICAL_NAN));
}

#[test]
fn a_descending_element_is_the_ascending_one_inverted() {
    let values = [
        Value::Null,
        Value::Int(-7),
        Value::Float(f64::NAN),
        value!("a\0"),
        value!([1, [], { "k": [null] }]),
    ];
    for value in &values {
        let inverted: Vec<u8> = asc(value).iter().map(|b| !b).collect();
        assert_eq!(desc(value), inverted, "{value:?}");
        assert_parts(&decoded(&inverted), &[(normalized(value), Order::Desc)]);
    }
}

#[test]
fn each_order_is_told_from_the_first_byte() {
    // The 11 tags and their inverses are 22 different bytes.
    let tags = [
        NULL, FALSE, TRUE, NUMBER, NAN, STRING, BYTES, ID, TIMESTAMP, ARRAY, OBJECT,
    ];
    let mut firsts: Vec<u8> = tags.iter().flat_map(|&t| [t, !t]).collect();
    firsts.sort_unstable();
    firsts.dedup();
    assert_eq!(firsts.len(), 22);

    let (a, b) = (value!("x"), Value::Int(3));
    let bytes = encode(&[KeyPart::desc(&a), KeyPart::asc(&b), KeyPart::desc(&b)]);
    assert_parts(
        &decoded(&bytes),
        &[(a, Order::Desc), (b.clone(), Order::Asc), (b, Order::Desc)],
    );
}

#[test]
fn keys_concatenate_into_one_tuple() {
    let first = [(value!("ana"), Order::Asc), (Value::Int(2), Order::Desc)];
    let second = [(Value::Id(Id::from_u128(9)), Order::Asc)];
    let mut joined = key(&first);
    joined.extend_from_slice(&key(&second));
    let all: Vec<_> = first.iter().chain(&second).cloned().collect();
    assert_eq!(joined, key(&all));
    assert_parts(&decoded(&joined), &all);
}

#[test]
fn no_parts_are_an_empty_key() {
    assert_eq!(encode(&[]), Vec::<u8>::new());
    assert_eq!(decoded(&[]), []);
}

/// Numbers next to the places where an `f64` stops holding every `i64`:
/// ±2^53, where the gap between `f64`s grows past 1, and ±2^63, the ends
/// of the `i64` range; and the floats around them.
fn boundary_numbers() -> Vec<Value> {
    let mut ints: Vec<i64> = Vec::new();
    for center in [0, TWO_POW_53, -TWO_POW_53, TWO_POW_62] {
        ints.extend(center - 3..=center + 3);
    }
    ints.extend([TWO_POW_62 + 511, TWO_POW_62 + 512, TWO_POW_62 + 513]);
    ints.extend([TWO_POW_62 + 1535, TWO_POW_62 + 1536, TWO_POW_62 + 1537]);
    ints.extend(i64::MAX - 3..=i64::MAX);
    ints.extend([
        i64::MAX - 1025,
        i64::MAX - 1024,
        i64::MAX - 512,
        i64::MAX - 511,
    ]);
    ints.extend(i64::MIN..=i64::MIN + 3);
    ints.extend([i64::MIN + 512, i64::MIN + 513, i64::MIN + 1024]);
    let mut floats: Vec<f64> = vec![
        0.0,
        -0.0,
        0.5,
        -0.5,
        f64::MIN_POSITIVE,
        5e-324,
        -5e-324,
        f64::MAX,
        f64::MIN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
    ];
    for center in [
        9_007_199_254_740_992.0,
        -9_007_199_254_740_992.0,
        4_611_686_018_427_387_904.0,
        TWO_POW_63,
        -TWO_POW_63,
    ] {
        let (up, down) = (f64::next_up(center), f64::next_down(center));
        floats.extend([center, up, down, f64::next_up(up), f64::next_down(down)]);
        floats.extend([center + 0.5, center - 0.5]);
    }
    let mut values: Vec<Value> = ints.into_iter().map(Value::Int).collect();
    values.extend(floats.into_iter().map(Value::Float));
    values
}

#[test]
fn numbers_near_2_53_and_2_63_sort_exactly() {
    let numbers = boundary_numbers();
    for a in &numbers {
        for b in &numbers {
            let expected = a.cmp(b);
            assert_eq!(asc(a).cmp(&asc(b)), expected, "{a:?} against {b:?}");
            assert_eq!(
                desc(a).cmp(&desc(b)),
                expected.reverse(),
                "{a:?} against {b:?}, descending"
            );
        }
        assert_parts(&decoded(&asc(a)), &[(normalized(a), Order::Asc)]);
    }
}

/// A value for an order test: a number near a boundary a third of the
/// time, and otherwise one from small pools, so that equal and nearly
/// equal values are common.
fn key_value(rng: &mut Pcg32, size: u32, numbers: &[Value]) -> Value {
    if rng.range(0..3) == 0 {
        numbers[rng.range(0..numbers.len() as u64) as usize].clone()
    } else {
        test_values::narrow(rng, size)
    }
}

/// Two keys of one schema, each a prefix of it with up to three parts.
fn key_pair(rng: &mut Pcg32, size: u32, numbers: &[Value]) -> [Vec<(Value, Order)>; 2] {
    let orders: Vec<Order> = (0..3)
        .map(|_| {
            if rng.range(0..2) == 0 {
                Order::Asc
            } else {
                Order::Desc
            }
        })
        .collect();
    [(); 2].map(|()| {
        let len = rng.range(0..4) as usize;
        orders
            .iter()
            .take(len)
            .map(|&order| (key_value(rng, size, numbers), order))
            .collect()
    })
}

#[test]
fn keycode_order_matches_value_order() {
    let numbers = boundary_numbers();
    check_sized(
        "comparing keycode keys as bytes compares their tuples",
        5000,
        |rng, size| key_pair(rng, size, &numbers),
        |[a, b]| {
            let expected = compare_tuples(a, b);
            let found = key(a).cmp(&key(b));
            if found == expected {
                Ok(())
            } else {
                Err(format!(
                    "the bytes compare {found:?}, the tuples {expected:?}"
                ))
            }
        },
    );
}

#[test]
fn keycode_round_trips() {
    check_sized(
        "keycode round-trips at the tightest limits, and one less fails",
        3000,
        |rng, size| {
            let len = rng.range(0..4);
            (0..len)
                .map(|_| {
                    let order = if rng.range(0..2) == 0 {
                        Order::Asc
                    } else {
                        Order::Desc
                    };
                    (test_values::wide(rng, size), order)
                })
                .collect::<Vec<_>>()
        },
        |parts| {
            let bytes = key(parts);
            let depth = parts.iter().map(|(v, _)| depth_of(v)).max().unwrap_or(0);
            let mut exact = defaults();
            exact.max_key_bytes = bytes.len();
            exact.max_depth = depth;
            let back = decode(&bytes, exact).map_err(|e| format!("{e} under {exact:?}"))?;
            let expected: Vec<_> = parts.iter().map(|(v, o)| (normalized(v), *o)).collect();
            let same = back.len() == expected.len()
                && back
                    .iter()
                    .zip(&expected)
                    .all(|((v, o), (w, p))| v.identical(w) && o == p);
            if !same {
                return Err(format!("decoded as {back:?}"));
            }
            if key(&back) != bytes {
                return Err("the decoded key encodes differently".to_owned());
            }
            let mut tighter = Vec::new();
            if let Some(max) = depth.checked_sub(1) {
                let mut limits = exact;
                limits.max_depth = max;
                tighter.push((limits, K::TooDeep { max }));
            }
            if let Some(max) = bytes.len().checked_sub(1) {
                let mut limits = exact;
                limits.max_key_bytes = max;
                let found = bytes.len();
                tighter.push((limits, K::TooLong { max, found }));
            }
            for (limits, kind) in &tighter {
                match decode(&bytes, *limits) {
                    Err(e) if e.kind() == kind => {}
                    other => return Err(format!("under {limits:?}: {other:?}, not {kind:?}")),
                }
            }
            Ok(())
        },
    );
}

/// Changes `bytes` in one to three random ways.
fn mutate(rng: &mut Pcg32, bytes: &mut Vec<u8>) {
    for _ in 0..=rng.range(0..3) {
        let len = bytes.len() as u64;
        let at = rng.range(0..len.max(1)) as usize;
        match rng.range(0..5) {
            0 if !bytes.is_empty() => bytes[at] ^= 1 << rng.range(0..8),
            1 if !bytes.is_empty() => bytes[at] = rng.next_u32() as u8,
            2 if !bytes.is_empty() => {
                bytes.remove(at);
            }
            3 => bytes.insert(at.min(bytes.len()), rng.next_u32() as u8),
            _ => bytes.truncate(at),
        }
    }
}

#[test]
fn keycode_reencodes_identically() {
    let decoded = Cell::new(0_u32);
    let cases = 3000;
    check_sized(
        "whatever decodes encodes to the same bytes",
        cases,
        |rng, size| {
            let value = test_values::wide(rng, size);
            let order = if rng.range(0..2) == 0 {
                Order::Asc
            } else {
                Order::Desc
            };
            let mut bytes = key(&[(value, order)]);
            mutate(rng, &mut bytes);
            bytes
        },
        |bytes| {
            let Ok(parts) = decode(bytes, defaults()) else {
                return Ok(());
            };
            decoded.set(decoded.get() + 1);
            if key(&parts) == *bytes {
                Ok(())
            } else {
                Err(format!("decodes as {parts:?}, which encodes differently"))
            }
        },
    );
    // Enough mutated inputs decode for the property to mean something: 891
    // of the 3,000 do at the default seed.
    assert!(
        decoded.get() > cases / 20,
        "{} of {cases} decoded",
        decoded.get()
    );
}

#[test]
fn only_the_canonical_numbers_decode() {
    let rejected = [
        // NaN has its own tag: no order key may hold one.
        number_element(0xFFF8_0000_0000_0000, 0x8000),
        number_element(0xFFF0_0000_0000_0001, 0x8000),
        number_element(0x0007_FFFF_FFFF_FFFF, 0x8000),
        // -0.0 is written as 0.0.
        number_element(0x7FFF_FFFF_FFFF_FFFF, 0x8000),
        // An f64 holds every integer below 2^53, with no correction.
        number_element(0xBFF0_0000_0000_0000, 0x8001),
        // 2^53 + 1 is 2^53 corrected by +1, not 2^53 + 2 corrected by -1.
        number_element(0xC340_0000_0000_0001, 0x7FFF),
        // A whole number with a correction past half the gap.
        number_element(0xC3D0_0000_0000_0000, 0x8201),
        // A number that isn't whole, or isn't finite, has no correction.
        number_element(0xBFF8_0000_0000_0000, 0x8001),
        number_element(0xFFF0_0000_0000_0000, 0x7FFF),
        number_element(0x000F_FFFF_FFFF_FFFF, 0x8001),
        // 2^63 + 1 isn't an i64.
        number_element(0xC3E0_0000_0000_0000, 0x8001),
        // Nor is -2^63 - 1.
        number_element(0x3C1F_FFFF_FFFF_FFFF, 0x7FFF),
    ];
    for bytes in &rejected {
        assert_error(decode(bytes, defaults()), 0, &K::NonCanonicalNumber);
        let inverted: Vec<u8> = bytes.iter().map(|b| !b).collect();
        assert_error(decode(&inverted, defaults()), 0, &K::NonCanonicalNumber);
        // After another element, at the number's own tag.
        let mut later = vec![NULL];
        later.extend_from_slice(bytes);
        assert_error(decode(&later, defaults()), 1, &K::NonCanonicalNumber);
    }
    assert_parts(&decoded(&[NAN]), &[(Value::Float(f64::NAN), Order::Asc)]);
    assert_parts(&decoded(&[!NAN]), &[(Value::Float(f64::NAN), Order::Desc)]);
}

#[test]
fn rejects_every_byte_that_starts_no_element() {
    for byte in 0..=u8::MAX {
        let starts_one = [
            NULL, FALSE, TRUE, NUMBER, NAN, STRING, BYTES, ID, TIMESTAMP, ARRAY, OBJECT,
        ]
        .iter()
        .any(|&tag| byte == tag || byte == !tag);
        if !starts_one {
            assert_error(decode(&[byte], defaults()), 0, &K::UnknownTag { tag: byte });
            assert_error(
                decode(&[NULL, byte], defaults()),
                1,
                &K::UnknownTag { tag: byte },
            );
        }
        // Inside an element, only a tag of the element's order starts one,
        // and the end byte ends the container instead.
        let inner = [
            NULL, FALSE, TRUE, NUMBER, NAN, STRING, BYTES, ID, TIMESTAMP, ARRAY, OBJECT, END,
        ];
        if !inner.contains(&byte) {
            assert_error(
                decode(&[ARRAY, byte, END], defaults()),
                1,
                &K::UnknownTag { tag: byte },
            );
            assert_error(
                decode(&[!ARRAY, !byte, !END], defaults()),
                1,
                &K::UnknownTag { tag: !byte },
            );
            assert_error(
                decode(&[OBJECT, STRING, ESCAPE, STRING_END, byte, END], defaults()),
                4,
                &K::UnknownTag { tag: byte },
            );
        }
    }
}

#[test]
fn rejects_an_escape_other_than_a_zero_or_the_end() {
    for byte in 0..=u8::MAX {
        if byte == ESCAPED_ZERO || byte == STRING_END {
            continue;
        }
        for tag in [STRING, BYTES] {
            let bytes = [tag, 0x61, ESCAPE, byte, ESCAPE, STRING_END];
            assert_error(decode(&bytes, defaults()), 2, &K::InvalidEscape);
            let inverted: Vec<u8> = bytes.iter().map(|b| !b).collect();
            assert_error(decode(&inverted, defaults()), 2, &K::InvalidEscape);
        }
        let key = [OBJECT, STRING, ESCAPE, byte, ESCAPE, STRING_END, NULL, END];
        assert_error(decode(&key, defaults()), 2, &K::InvalidEscape);
    }
}

#[test]
fn rejects_strings_and_keys_that_are_not_utf8() {
    // "a", an escaped 0x00, then 0xC3 0x28, which isn't UTF-8: the error is
    // at 0xC3, the fifth byte, past the escape's two.
    let string = [
        STRING,
        0x61,
        ESCAPE,
        ESCAPED_ZERO,
        0xC3,
        0x28,
        ESCAPE,
        STRING_END,
    ];
    let err = decode(&string, defaults()).unwrap_err();
    assert_eq!(err.offset(), 4);
    let K::InvalidUtf8(utf8) = err.kind() else {
        panic!("{err:?}")
    };
    assert_eq!(utf8.valid_up_to(), 2);
    let inverted: Vec<u8> = string.iter().map(|b| !b).collect();
    assert_eq!(decode(&inverted, defaults()).unwrap_err().offset(), 4);

    let key = [OBJECT, STRING, 0xFF, ESCAPE, STRING_END, NULL, END];
    let err = decode(&key, defaults()).unwrap_err();
    assert_eq!(err.offset(), 2);
    assert!(matches!(err.kind(), K::InvalidUtf8(e) if e.valid_up_to() == 0));

    // Bytes are bytes: the same body decodes.
    let mut bytes = string;
    bytes[0] = BYTES;
    assert_parts(
        &decoded(&bytes),
        &[(Value::Bytes(vec![0x61, 0, 0xC3, 0x28]), Order::Asc)],
    );
}

#[test]
fn rejects_object_keys_that_are_not_strings() {
    let cases: [&[u8]; 3] = [
        &[OBJECT, NULL, NULL, END],
        &[OBJECT, BYTES, ESCAPE, STRING_END, NULL, END],
        &[OBJECT, STRING, ESCAPE, STRING_END, NULL, NUMBER],
    ];
    let offsets = [1, 1, 5];
    for (bytes, offset) in cases.iter().zip(offsets) {
        assert_error(decode(bytes, defaults()), offset, &K::KeyNotString);
        let inverted: Vec<u8> = bytes.iter().map(|b| !b).collect();
        assert_error(decode(&inverted, defaults()), offset, &K::KeyNotString);
    }
}

#[test]
fn rejects_a_repeated_key() {
    let bytes = asc(&value!({ "a": null, "b": true }));
    // Rename "b" to "a".
    let repeated: Vec<u8> = bytes
        .iter()
        .map(|&b| if b == 0x62 { 0x61 } else { b })
        .collect();
    let key = K::DuplicateKey {
        key: "a".to_owned(),
    };
    assert_error(decode(&repeated, defaults()), 6, &key);
    // The repeat is found when the object ends, after a later error inside
    // it.
    let mut later = repeated.clone();
    later.insert(later.len() - 1, 0xFF);
    assert_error(decode(&later, defaults()), 11, &K::KeyNotString);
}

#[test]
fn every_cut_inside_an_element_is_malformed() {
    let parts = [
        (value!({ "k": [1, "a\0", null] }), Order::Asc),
        (Value::Id(Id::from_u128(7)), Order::Desc),
        (Value::Timestamp(Timestamp::from_nanos(9)), Order::Asc),
        (value!([-2.5, { "": "" }]), Order::Desc),
    ];
    let mut ends = Vec::new();
    let mut bytes = Vec::new();
    for part in &parts {
        bytes.extend_from_slice(&key(std::slice::from_ref(part)));
        ends.push(bytes.len());
    }
    for cut in 0..bytes.len() {
        let result = decode(&bytes[..cut], defaults());
        if cut == 0 || ends.contains(&cut) {
            let whole = ends.iter().take_while(|&&end| end <= cut).count();
            let expected: Vec<_> = parts[..whole]
                .iter()
                .map(|(v, o)| (normalized(v), *o))
                .collect();
            assert_parts(&result.unwrap(), &expected);
            continue;
        }
        let err = result.unwrap_err();
        let K::Malformed(context) = err.kind() else {
            panic!("cut at {cut}: {err:?}")
        };
        let CoreError::UnexpectedEnd { offset, .. } = *context.error() else {
            panic!("cut at {cut}: {err:?}")
        };
        assert_eq!(err.offset(), offset, "cut at {cut}");
        assert!(offset <= cut as u64, "cut at {cut}: {err:?}");
    }
}

#[test]
fn a_cut_names_the_read_that_ran_out() {
    let end = |offset: u64, needed: u64, available: u64| CoreError::UnexpectedEnd {
        offset,
        needed,
        available,
    };
    assert_malformed(
        decode(&[NUMBER, 0x80], defaults()),
        "reading a number",
        end(1, 8, 1),
    );
    assert_malformed(
        decode(&[NUMBER, 0x80, 0, 0, 0, 0, 0, 0, 0, 0x80], defaults()),
        "reading a number's correction",
        end(9, 2, 1),
    );
    assert_malformed(
        decode(&[ID, 1, 2], defaults()),
        "reading an Id",
        end(1, 16, 2),
    );
    assert_malformed(
        decode(&[TIMESTAMP], defaults()),
        "reading a Timestamp",
        end(1, 8, 0),
    );
    assert_malformed(
        decode(&[STRING, 0x61, ESCAPE], defaults()),
        "reading a string",
        end(3, 1, 0),
    );
    assert_malformed(
        decode(&[BYTES], defaults()),
        "reading a byte string",
        end(1, 1, 0),
    );
    assert_malformed(
        decode(&[ARRAY, NULL], defaults()),
        "reading an array element",
        end(2, 1, 0),
    );
    assert_malformed(
        decode(&[OBJECT], defaults()),
        "reading an object key",
        end(1, 1, 0),
    );
    assert_malformed(
        decode(&[OBJECT, STRING, ESCAPE, STRING_END], defaults()),
        "reading a tag",
        end(4, 1, 0),
    );
}

#[test]
fn the_key_length_is_checked_first() {
    let bytes = asc(&value!("abcdef"));
    let mut limits = defaults();
    limits.max_key_bytes = bytes.len();
    assert_parts(
        &decode(&bytes, limits).unwrap(),
        &[(value!("abcdef"), Order::Asc)],
    );
    limits.max_key_bytes = bytes.len() - 1;
    let too_long = K::TooLong {
        max: bytes.len() - 1,
        found: bytes.len(),
    };
    assert_error(decode(&bytes, limits), 0, &too_long);
    // Even bytes that would fail later fail on their length.
    let mut garbage = bytes.clone();
    garbage[0] = 0x00;
    assert_error(decode(&garbage, limits), 0, &too_long);
    // The default is 8 KiB.
    let long = asc(&Value::Bytes(vec![1; 8189]));
    assert_eq!(long.len(), 8192);
    assert!(decode(&long, defaults()).is_ok());
    let longer = asc(&Value::Bytes(vec![1; 8190]));
    assert_error(
        decode(&longer, defaults()),
        0,
        &K::TooLong {
            max: 8192,
            found: 8193,
        },
    );
}

/// `levels` arrays, each holding the next, around `null`.
fn nested(levels: usize) -> Value {
    (0..levels).fold(Value::Null, |inner, _| Value::Array(vec![inner]))
}

/// `levels` objects, each holding the next under the key "k", around
/// `null`.
fn nested_objects(levels: usize) -> Value {
    (0..levels).fold(Value::Null, |inner, _| value!({ "k": inner }))
}

#[test]
fn nesting_up_to_max_depth_decodes_and_one_more_does_not() {
    for (deep, deeper, step) in [
        (nested(64), nested(65), 1),
        (nested_objects(64), nested_objects(65), 5),
    ] {
        for order in [Order::Asc, Order::Desc] {
            let bytes = key(&[(deep.clone(), order)]);
            assert_parts(&decoded(&bytes), &[(deep.clone(), order)]);
            let bytes = key(&[(deeper.clone(), order)]);
            assert_error(
                decode(&bytes, defaults()),
                64 * step,
                &K::TooDeep { max: 64 },
            );
        }
        // Each element of a key starts again at the top.
        let bytes = key(&[(deep.clone(), Order::Asc), (deep.clone(), Order::Desc)]);
        assert_eq!(decoded(&bytes).len(), 2);
    }
    let mut limits = defaults();
    limits.max_depth = 0;
    assert_parts(
        &decode(&asc(&Value::Int(1)), limits).unwrap(),
        &[(Value::Int(1), Order::Asc)],
    );
    assert_error(decode(&[ARRAY, END], limits), 0, &K::TooDeep { max: 0 });
}

#[test]
fn errors_name_the_offset_and_never_the_input() {
    let utf8 = String::from_utf8(vec![0xFF]).unwrap_err().utf8_error();
    let cases = [
        (
            KeycodeError::new(
                0,
                K::TooLong {
                    max: 8192,
                    found: 8193,
                },
            ),
            "keycode at offset 0: the key is 8193 bytes, over the limit of 8192",
        ),
        (
            KeycodeError::new(3, K::UnknownTag { tag: 0x0B }),
            "keycode at offset 3: byte 0x0B starts no element",
        ),
        (
            KeycodeError::new(4, K::NonCanonicalNumber),
            "keycode at offset 4: a number is not in its one encoding",
        ),
        (
            KeycodeError::new(5, K::InvalidEscape),
            "keycode at offset 5: a string or byte string has an invalid escape",
        ),
        (
            KeycodeError::new(6, K::InvalidUtf8(utf8)),
            "keycode at offset 6: a string or key is not UTF-8",
        ),
        (
            KeycodeError::new(7, K::KeyNotString),
            "keycode at offset 7: an object key is not a string",
        ),
        (
            KeycodeError::new(
                8,
                K::DuplicateKey {
                    key: "secret".to_owned(),
                },
            ),
            "keycode at offset 8: a key repeats an earlier key of the same object",
        ),
        (
            KeycodeError::new(9, K::TooDeep { max: 64 }),
            "keycode at offset 9: arrays and objects are nested more than 64 deep",
        ),
        (
            decode(&[STRING, 0x73], defaults()).unwrap_err(),
            "keycode at offset 2: the key ends inside an element",
        ),
    ];
    for (err, text) in &cases {
        assert_eq!(err.to_string(), *text);
    }
}

#[test]
fn errors_chain_to_their_cause() {
    let err = decode(&[ID, 1], defaults()).unwrap_err();
    assert_eq!(
        Chain::new(&err).to_string(),
        "keycode at offset 1: the key ends inside an element: while reading an Id: \
         unexpected end of input at offset 1: needed 16 bytes, 1 left"
    );
    let err = decode(&[STRING, 0xFF, ESCAPE, STRING_END], defaults()).unwrap_err();
    assert!(err.source().is_some(), "{err}");
    for err in [
        decode(&[0x0B], defaults()).unwrap_err(),
        decode(&[NUMBER, 0, 0, 0, 0, 0, 0, 0, 0, 0x80, 0], defaults()).unwrap_err(),
        decode(&[STRING, ESCAPE, 0x05], defaults()).unwrap_err(),
        decode(&[OBJECT, NULL], defaults()).unwrap_err(),
        decode(&[ARRAY, END], {
            let mut limits = defaults();
            limits.max_depth = 0;
            limits
        })
        .unwrap_err(),
        decode(&[NULL, NULL], {
            let mut limits = defaults();
            limits.max_key_bytes = 1;
            limits
        })
        .unwrap_err(),
    ] {
        assert!(err.source().is_none(), "{err}");
    }
}
