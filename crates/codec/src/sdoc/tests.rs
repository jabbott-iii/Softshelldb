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
use std::error::Error as _;

use softshell_core::bytes::ByteWriter;
use softshell_core::clock::Timestamp;
use softshell_core::error::{Chain, Context, CoreError};
use softshell_core::id::Id;
use softshell_core::limits::Limits;
use softshell_core::rng::Pcg32;
use softshell_core::testing::check_sized;
use softshell_core::varint;

use super::*;
use crate::test_values;
use crate::value::{Object, value};

use SdocErrorKind as K;

/// `value`'s bytes with the version byte in front.
fn doc(value: &[u8]) -> Vec<u8> {
    let mut bytes = vec![VERSION];
    bytes.extend_from_slice(value);
    bytes
}

fn defaults() -> Limits {
    Limits::default()
}

fn decoded(bytes: &[u8]) -> Value {
    decode(bytes, defaults()).unwrap_or_else(|e| panic!("{bytes:02X?}: {e}"))
}

fn assert_identical(found: &Value, expected: &Value, context: &str) {
    assert!(
        found.identical(expected),
        "{context}: found {found:?}, expected {expected:?}"
    );
}

/// Asserts that `result` is the error `kind` at `offset`.
#[track_caller]
fn assert_error<T: fmt::Debug>(result: Result<T, SdocError>, offset: u64, kind: &SdocErrorKind) {
    let err = result.unwrap_err();
    assert_eq!((err.offset(), err.kind()), (offset, kind), "{err}");
}

/// Asserts that `result` is [`SdocErrorKind::Malformed`] at the offset of
/// `error`, which happened while `doing`.
#[track_caller]
fn assert_malformed<T: fmt::Debug>(
    result: Result<T, SdocError>,
    doing: &'static str,
    error: CoreError,
) {
    let offset = error.offset().unwrap();
    assert_error(result, offset, &K::Malformed(Context::new(doing, error)));
}

fn varint_bytes(n: u64) -> Vec<u8> {
    let mut w = ByteWriter::new();
    varint::write_u64(&mut w, n);
    w.into_vec()
}

/// What each limit must be at least for `v` to decode.
#[derive(Clone, Copy, Debug, Default)]
struct Needs {
    depth: usize,
    entries: usize,
    string_bytes: usize,
}

fn needs(v: &Value) -> Needs {
    let string = |len: usize| Needs {
        string_bytes: len,
        ..Needs::default()
    };
    let widest = |a: Needs, b: Needs| Needs {
        depth: a.depth.max(b.depth),
        entries: a.entries.max(b.entries),
        string_bytes: a.string_bytes.max(b.string_bytes),
    };
    let container = |len: usize, inner: Needs| Needs {
        depth: inner.depth + 1,
        entries: inner.entries.max(len),
        string_bytes: inner.string_bytes,
    };
    match v {
        Value::Null
        | Value::Bool(_)
        | Value::Int(_)
        | Value::Float(_)
        | Value::Timestamp(_)
        | Value::Id(_) => Needs::default(),
        Value::String(s) => string(s.len()),
        Value::Bytes(b) => string(b.len()),
        Value::Array(items) => {
            let inner = items.iter().map(needs).fold(Needs::default(), widest);
            container(items.len(), inner)
        }
        Value::Object(object) => {
            let inner = object
                .iter()
                .map(|(key, value)| widest(string(key.len()), needs(value)))
                .fold(Needs::default(), widest);
            container(object.len(), inner)
        }
    }
}

#[test]
fn encodes_each_type_as_the_spec_lays_out() {
    let id = Id::from_u128(0x0001_0203_0405_0607_0809_0A0B_0C0D_0E0F);
    let cases: Vec<(Value, Vec<u8>)> = vec![
        (Value::Null, vec![0x00]),
        (Value::Bool(false), vec![0x01]),
        (Value::Bool(true), vec![0x02]),
        (Value::Int(0), vec![0x03, 0x00]),
        (Value::Int(-1), vec![0x03, 0x01]),
        (Value::Int(1), vec![0x03, 0x02]),
        (Value::Int(-64), vec![0x03, 0x7F]),
        (Value::Int(64), vec![0x03, 0x80, 0x01]),
        (
            Value::Int(i64::MAX),
            vec![
                0x03, 0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01,
            ],
        ),
        (
            Value::Int(i64::MIN),
            vec![
                0x03, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01,
            ],
        ),
        (Value::Float(1.5), vec![0x04, 0, 0, 0, 0, 0, 0, 0xF8, 0x3F]),
        (Value::Float(-0.0), vec![0x04, 0, 0, 0, 0, 0, 0, 0, 0x80]),
        (Value::String(String::new()), vec![0x05, 0x00]),
        (Value::from("é"), vec![0x05, 0x02, 0xC3, 0xA9]),
        (Value::Bytes(vec![0x00, 0xFF]), vec![0x06, 0x02, 0x00, 0xFF]),
        (
            Value::Timestamp(Timestamp::from_nanos(-1)),
            vec![0x07, 0x01],
        ),
        (
            Value::Timestamp(Timestamp::from_nanos(1000)),
            vec![0x07, 0xD0, 0x0F],
        ),
        (
            Value::Id(id),
            vec![
                0x08, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C,
                0x0D, 0x0E, 0x0F,
            ],
        ),
        (Value::Array(vec![]), vec![0x09, 0x01, 0x00]),
        (value!([null, true]), vec![0x09, 0x03, 0x02, 0x00, 0x02]),
        (value!([[]]), vec![0x09, 0x04, 0x01, 0x09, 0x01, 0x00]),
        (Value::Object(Object::new()), vec![0x0A, 0x01, 0x00]),
        (
            value!({ "a": 1 }),
            vec![0x0A, 0x05, 0x01, 0x01, b'a', 0x03, 0x02],
        ),
        (
            value!({ "k": { "x": null } }),
            vec![
                0x0A, 0x09, 0x01, 0x01, b'k', 0x0A, 0x04, 0x01, 0x01, b'x', 0x00,
            ],
        ),
    ];
    for (value, bytes) in cases {
        let bytes = doc(&bytes);
        assert_eq!(encode(&value), bytes, "{value:?}");
        assert_identical(&decoded(&bytes), &value, "decode");
        let mut value_bytes = bytes.clone();
        value_bytes.remove(0);
        assert_identical(
            &decode_value(&value_bytes, defaults()).unwrap(),
            &value,
            "decode_value",
        );
    }
}

#[test]
fn lengths_and_counts_of_128_or_more_take_two_bytes() {
    // A 200-byte string: its length is C8 01, and the array's body is a
    // count byte plus 203 bytes of string, 204 or CC 01.
    let long = "a".repeat(200);
    let mut expected = doc(&[0x09, 0xCC, 0x01, 0x01, 0x05, 0xC8, 0x01]);
    expected.extend_from_slice(long.as_bytes());
    let value = Value::Array(vec![Value::String(long)]);
    assert_eq!(encode(&value), expected);
    assert_identical(&decoded(&expected), &value, "long string");

    // 128 nulls: a count of 80 01, and a body of 130 bytes, 82 01.
    let mut expected = doc(&[0x09, 0x82, 0x01, 0x80, 0x01]);
    expected.extend_from_slice(&[0x00; 128]);
    let value = Value::Array(vec![Value::Null; 128]);
    assert_eq!(encode(&value), expected);
    assert_identical(&decoded(&expected), &value, "128 nulls");
}

#[test]
fn only_the_canonical_nan_decodes() {
    let canonical = doc(&[0x04, 0, 0, 0, 0, 0, 0, 0xF8, 0x7F]);
    let nans = [
        CANONICAL_NAN,
        0xFFF8_0000_0000_0000,
        0x7FF8_0000_0000_0001,
        0x7FF4_0000_0000_0000,
        0x7FF0_0000_0000_0001,
        0xFFFF_FFFF_FFFF_FFFF,
    ];
    for bits in nans {
        let float = f64::from_bits(bits);
        assert!(float.is_nan());
        assert_eq!(encode(&Value::Float(float)), canonical, "{bits:016x}");
        let mut stored = vec![FLOAT];
        stored.extend_from_slice(&bits.to_le_bytes());
        if bits == CANONICAL_NAN {
            let back = decoded(&doc(&stored));
            assert!(back.as_f64().is_some_and(f64::is_nan), "{back:?}");
            continue;
        }
        let kind = K::NonCanonicalNan { bits };
        assert_error(decode(&doc(&stored), defaults()), 1, &kind);
        assert_error(decode_value(&stored, defaults()), 0, &kind);
        let mut nested = doc(&[ARRAY, 0x0A, 0x01]);
        nested.extend_from_slice(&stored);
        assert_error(decode(&nested, defaults()), 4, &kind);
    }
    // Every other float decodes to its own bits.
    for float in [
        f64::INFINITY,
        f64::NEG_INFINITY,
        -0.0,
        0.0,
        5e-324,
        f64::MAX,
        f64::MIN,
    ] {
        let mut stored = vec![FLOAT];
        stored.extend_from_slice(&float.to_bits().to_le_bytes());
        let back = decoded(&doc(&stored));
        assert_eq!(back.as_f64().map(f64::to_bits), Some(float.to_bits()));
    }
}

#[test]
fn rejects_every_unknown_tag() {
    for tag in 0x0B..=0xFF_u8 {
        let kind = K::UnknownTag { tag };
        assert_error(decode(&doc(&[tag]), defaults()), 1, &kind);
        assert_error(
            decode(&doc(&[ARRAY, 0x02, 0x01, tag]), defaults()),
            4,
            &kind,
        );
        assert_error(decode_value(&[tag], defaults()), 0, &kind);
        // `field` reads the tag of every value it steps over or returns.
        let object = doc(&[OBJECT, 0x04, 0x01, 0x01, b'a', tag]);
        assert_error(field(&object, "a", defaults()), 6, &kind);
        assert_error(field(&object, "b", defaults()), 6, &kind);
        assert_error(field(&doc(&[tag]), "a", defaults()), 1, &kind);
    }
}

#[test]
fn rejects_versions_other_than_1() {
    assert_malformed(
        decode(&[], defaults()),
        "reading the version byte",
        CoreError::UnexpectedEnd {
            offset: 0,
            needed: 1,
            available: 0,
        },
    );
    assert_malformed(
        field(&[], "a", defaults()),
        "reading the version byte",
        CoreError::UnexpectedEnd {
            offset: 0,
            needed: 1,
            available: 0,
        },
    );
    for found in [0x00, 0x02, 0x7F, 0xFF] {
        let kind = K::UnsupportedVersion { found };
        assert_error(decode(&[found, NULL], defaults()), 0, &kind);
        assert_error(decode(&[found], defaults()), 0, &kind);
        assert_error(
            field(&[found, OBJECT, 0x01, 0x00], "a", defaults()),
            0,
            &kind,
        );
    }
    assert_malformed(
        decode(&[VERSION], defaults()),
        "reading a tag",
        CoreError::UnexpectedEnd {
            offset: 1,
            needed: 1,
            available: 0,
        },
    );
}

#[test]
fn rejects_bytes_after_the_value() {
    assert_malformed(
        decode(&doc(&[NULL, NULL]), defaults()),
        "checking that the document ends after its value",
        CoreError::TrailingBytes {
            offset: 2,
            count: 1,
        },
    );
    assert_malformed(
        decode_value(&[NULL, NULL, NULL], defaults()),
        "checking that the input ends after its value",
        CoreError::TrailingBytes {
            offset: 1,
            count: 2,
        },
    );
    // A document, version byte and all, is not a bare value: 01 is false.
    assert_malformed(
        decode_value(&doc(&[NULL]), defaults()),
        "checking that the input ends after its value",
        CoreError::TrailingBytes {
            offset: 1,
            count: 1,
        },
    );
}

#[test]
fn a_container_must_end_where_its_byte_length_says() {
    // Longer than its entries.
    assert_malformed(
        decode(&doc(&[ARRAY, 0x03, 0x01, NULL, NULL]), defaults()),
        "checking that an array ends after its last element",
        CoreError::TrailingBytes {
            offset: 5,
            count: 1,
        },
    );
    assert_malformed(
        decode(
            &doc(&[OBJECT, 0x05, 0x01, 0x01, b'a', NULL, NULL]),
            defaults(),
        ),
        "checking that an object ends after its last field",
        CoreError::TrailingBytes {
            offset: 7,
            count: 1,
        },
    );
    // Shorter than its entries: the count can't fit.
    assert_malformed(
        decode(&doc(&[ARRAY, 0x01, 0x01, NULL]), defaults()),
        "reading a count",
        CoreError::UnexpectedEnd {
            offset: 4,
            needed: 1,
            available: 0,
        },
    );
    // An element can't read past its container, even when the input goes
    // on.
    assert_malformed(
        decode(&doc(&[ARRAY, 0x02, 0x01, STRING, 0x01, b'x']), defaults()),
        "reading a string length",
        CoreError::UnexpectedEnd {
            offset: 5,
            needed: 1,
            available: 0,
        },
    );
    // Past the end of the input.
    assert_malformed(
        decode(&doc(&[ARRAY, 0x05, 0x00]), defaults()),
        "reading a container's byte length",
        CoreError::UnexpectedEnd {
            offset: 3,
            needed: 5,
            available: 1,
        },
    );
    // An object's field takes at least two bytes: a key length and a tag.
    assert_malformed(
        decode(&doc(&[OBJECT, 0x02, 0x01, 0x00]), defaults()),
        "reading a count",
        CoreError::UnexpectedEnd {
            offset: 4,
            needed: 2,
            available: 1,
        },
    );
}

#[test]
fn every_truncation_is_an_unexpected_end() {
    let value = value!({
        "n": null, "b": true, "i": -300, "f": 2.5, "s": "sea", "y": [1, [2]],
        "o": { "deep": { "er": "x" } }
    });
    let mut value = value;
    if let Some(object) = value.as_object_mut() {
        object.insert("bytes", Value::Bytes(vec![1, 2, 3]));
        object.insert("ts", Value::Timestamp(Timestamp::from_nanos(-5)));
        object.insert("id", Value::Id(Id::from_u128(7)));
    }
    let bytes = encode(&value);
    for len in 0..bytes.len() {
        let err = decode(&bytes[..len], defaults()).unwrap_err();
        let K::Malformed(context) = err.kind() else {
            panic!("{len}: {err}");
        };
        assert!(
            matches!(context.error(), CoreError::UnexpectedEnd { .. }),
            "{len}: {}",
            Chain::new(&err)
        );
        assert!(err.offset() <= len as u64, "{len}: {err}");
        assert!(field(&bytes[..len], "zz", defaults()).is_err(), "{len}");
    }
    // Each type's own reader, cut short at every byte.
    for key in value.as_object().unwrap().keys() {
        let field = field(&bytes, key, defaults()).unwrap().unwrap();
        for len in 0..field.len() {
            let err = decode_value(&field[..len], defaults()).unwrap_err();
            let K::Malformed(context) = err.kind() else {
                panic!("{key} cut at {len}: {err}");
            };
            assert!(
                matches!(context.error(), CoreError::UnexpectedEnd { .. }),
                "{key} cut at {len}: {}",
                Chain::new(&err)
            );
        }
    }
}

#[test]
fn rejects_varints_that_are_not_canonical() {
    let non_minimal = |offset| CoreError::VarintNonMinimal { offset };
    let cases: [(&[u8], &str, u64); 5] = [
        (&[INT, 0x80, 0x00], "reading an Int", 2),
        (&[TIMESTAMP, 0x81, 0x00], "reading a Timestamp", 2),
        (&[STRING, 0x80, 0x00], "reading a string length", 2),
        (
            &[ARRAY, 0x81, 0x00, 0x00],
            "reading a container's byte length",
            2,
        ),
        (&[ARRAY, 0x02, 0x80, 0x00], "reading a count", 3),
    ];
    for (bytes, doing, offset) in cases {
        assert_malformed(decode(&doc(bytes), defaults()), doing, non_minimal(offset));
    }
    let mut too_wide = vec![INT];
    too_wide.extend_from_slice(&[0xFF; 9]);
    too_wide.push(0x02);
    assert_malformed(
        decode(&doc(&too_wide), defaults()),
        "reading an Int",
        CoreError::VarintOverflow {
            offset: 2,
            bits: 64,
        },
    );
}

#[test]
fn rejects_strings_and_keys_that_are_not_utf8() {
    let invalid = |bytes: &[u8]| K::InvalidUtf8(std::str::from_utf8(bytes).unwrap_err());
    assert_error(
        decode(&doc(&[STRING, 0x03, b'a', 0xFF, b'b']), defaults()),
        4,
        &invalid(b"a\xFFb"),
    );
    // Cut off in the middle of a character.
    assert_error(
        decode(&doc(&[STRING, 0x01, 0xC3]), defaults()),
        3,
        &invalid(b"\xC3"),
    );
    // A UTF-16 surrogate, written as if it were a character.
    assert_error(
        decode(&doc(&[STRING, 0x03, 0xED, 0xA0, 0x80]), defaults()),
        3,
        &invalid(b"\xED\xA0\x80"),
    );
    assert_error(
        decode(&doc(&[OBJECT, 0x04, 0x01, 0x01, 0xC3, NULL]), defaults()),
        5,
        &invalid(b"\xC3"),
    );
    // Bytes are not text.
    assert_identical(
        &decoded(&doc(&[BYTES, 0x01, 0xFF])),
        &Value::Bytes(vec![0xFF]),
        "bytes",
    );
}

#[test]
fn rejects_a_repeated_key() {
    let bytes = doc(&[
        OBJECT, 0x0D, 0x03, 0x01, b'a', INT, 0x02, 0x01, b'b', INT, 0x04, 0x01, b'a', INT, 0x06,
    ]);
    let kind = K::DuplicateKey {
        key: "a".to_owned(),
    };
    assert_error(decode(&bytes, defaults()), 12, &kind);
    // `field` returns the first.
    assert_eq!(field(&bytes, "a", defaults()), Ok(Some(&[INT, 0x02][..])));

    let nested = doc(&[
        ARRAY, 0x08, 0x01, OBJECT, 0x05, 0x02, 0x00, NULL, 0x00, NULL,
    ]);
    let kind = K::DuplicateKey { key: String::new() };
    assert_error(decode(&nested, defaults()), 9, &kind);
}

#[test]
fn the_document_size_is_checked_first() {
    let bytes = encode(&value!({ "a": "bc" }));
    let mut limits = defaults();
    limits.max_document_bytes = bytes.len();
    assert!(decode(&bytes, limits).is_ok());
    limits.max_document_bytes = bytes.len() - 1;
    let kind = K::TooLarge {
        max: bytes.len() - 1,
        found: bytes.len(),
    };
    assert_error(decode(&bytes, limits), 0, &kind);
    assert_error(field(&bytes, "a", limits), 0, &kind);
    let mut padded = bytes[1..].to_vec();
    padded.push(NULL);
    assert_error(decode_value(&padded, limits), 0, &kind);
    // Before the version.
    let mut wrong_version = bytes.clone();
    wrong_version[0] = 0x02;
    assert_error(decode(&wrong_version, limits), 0, &kind);
}

#[test]
fn nesting_up_to_max_depth_decodes_and_one_more_does_not() {
    let nested = |depth: usize| {
        let mut value = Value::Array(vec![]);
        for _ in 1..depth {
            value = Value::Array(vec![value]);
        }
        value
    };
    let mut limits = defaults();
    limits.max_depth = 4;
    assert!(decode(&encode(&nested(4)), limits).is_ok());
    // Each level is a tag, a length, and a count, so the fifth array's tag
    // is at 1 + 3 × 4.
    assert_error(
        decode(&encode(&nested(5)), limits),
        13,
        &K::TooDeep { max: 4 },
    );
    // The default allows 64.
    assert!(decode(&encode(&nested(64)), defaults()).is_ok());
    // The innermost array, `09 01 00`, ends the document. Its tag is the
    // first that is too deep.
    let too_deep = encode(&nested(65));
    assert_error(
        decode(&too_deep, defaults()),
        too_deep.len() as u64 - 3,
        &K::TooDeep { max: 64 },
    );
    // `field` doesn't descend, so depth is the decoder's business.
    assert_eq!(field(&too_deep, "a", defaults()), Ok(None));

    limits.max_depth = 0;
    assert!(decode(&encode(&Value::Int(3)), limits).is_ok());
    for value in [Value::Array(vec![]), Value::Object(Object::new())] {
        assert_error(decode(&encode(&value), limits), 1, &K::TooDeep { max: 0 });
    }
    let mut inner = Object::new();
    inner.insert("a", Value::Object(Object::new()));
    limits.max_depth = 1;
    assert_error(
        decode(&encode(&Value::Object(inner)), limits),
        6,
        &K::TooDeep { max: 1 },
    );
}

#[test]
fn strings_bytes_and_keys_up_to_max_string_bytes_decode() {
    let mut limits = defaults();
    limits.max_string_bytes = 3;
    let at_limit = [
        Value::from("abc"),
        Value::Bytes(vec![1, 2, 3]),
        value!({ "abc": null }),
    ];
    for value in &at_limit {
        assert!(decode(&encode(value), limits).is_ok(), "{value:?}");
    }
    let over = |found| K::StringTooLong { max: 3, found };
    assert_error(decode(&encode(&Value::from("abcd")), limits), 2, &over(4));
    assert_error(
        decode(&encode(&Value::Bytes(vec![0; 4])), limits),
        2,
        &over(4),
    );
    let with_key = encode(&value!({ "abcd": null }));
    assert_error(decode(&with_key, limits), 4, &over(4));
    assert_error(field(&with_key, "x", limits), 4, &over(4));
    // A string `field` steps over counts too.
    let with_value = encode(&value!({ "a": "abcd", "b": 1 }));
    assert_error(field(&with_value, "b", limits), 7, &over(4));

    // The limit is checked before the input: a length of 2^64 - 1 in a
    // short document is over the limit, not past the end.
    let mut huge = doc(&[STRING]);
    huge.extend_from_slice(&varint_bytes(u64::MAX));
    let max = defaults().max_string_bytes;
    assert_error(
        decode(&huge, defaults()),
        2,
        &K::StringTooLong {
            max,
            found: u64::MAX,
        },
    );
    // Within the limit, a length past the end of the input is malformed.
    assert_malformed(
        decode(&doc(&[STRING, 0x0A, b'a']), defaults()),
        "reading a string length",
        CoreError::UnexpectedEnd {
            offset: 3,
            needed: 10,
            available: 1,
        },
    );
}

#[test]
fn containers_up_to_max_entries_decode() {
    let mut limits = defaults();
    limits.max_entries = 2;
    assert!(decode(&encode(&value!([null, null])), limits).is_ok());
    assert!(decode(&encode(&value!({ "a": 1, "b": 2 })), limits).is_ok());
    let over = K::TooManyEntries { max: 2, found: 3 };
    assert_error(
        decode(&encode(&value!([null, null, null])), limits),
        3,
        &over,
    );
    let three_fields = encode(&value!({ "a": 1, "b": 2, "c": 3 }));
    assert_error(decode(&three_fields, limits), 3, &over);
    assert_error(field(&three_fields, "a", limits), 3, &over);

    // The limit is checked before the input.
    let mut many = doc(&[ARRAY, 0x04]);
    many.extend_from_slice(&varint_bytes(2_000_000));
    many.push(NULL);
    assert_eq!(many.len(), 7);
    assert_error(
        decode(&many, defaults()),
        3,
        &K::TooManyEntries {
            max: 1_000_000,
            found: 2_000_000,
        },
    );
    // Within the limit, a count the body can't hold is malformed.
    assert_malformed(
        decode(&doc(&[ARRAY, 0x02, 0x64, NULL]), defaults()),
        "reading a count",
        CoreError::UnexpectedEnd {
            offset: 4,
            needed: 100,
            available: 1,
        },
    );
}

#[test]
fn field_returns_one_top_level_field_without_decoding_the_others() {
    let bytes = encode(&value!({ "a": 1, "b": [1, 2], "c": "x" }));
    let expected: [(&str, &[u8]); 3] = [
        ("a", &[INT, 0x02]),
        ("b", &[ARRAY, 0x05, 0x02, INT, 0x02, INT, 0x04]),
        ("c", &[STRING, 0x01, b'x']),
    ];
    for (name, value) in expected {
        assert_eq!(field(&bytes, name, defaults()), Ok(Some(value)), "{name}");
    }
    assert_identical(
        &decode_value(expected[1].1, defaults()).unwrap(),
        &value!([1, 2]),
        "b",
    );
    for missing in ["d", "", "aa", "A"] {
        assert_eq!(field(&bytes, missing, defaults()), Ok(None), "{missing}");
    }
    // A document whose value isn't an object has no fields.
    for value in [
        Value::Null,
        Value::Int(5),
        Value::from("a"),
        value!(["a"]),
        Value::Bytes(vec![b'a']),
    ] {
        assert_eq!(
            field(&encode(&value), "a", defaults()),
            Ok(None),
            "{value:?}"
        );
    }
    // It steps over values by their framing, so it returns `b` past a
    // field whose contents `decode` rejects, and returns `a` though its
    // array holds an unknown tag.
    let bad_inside = doc(&[
        OBJECT, 0x0B, 0x02, 0x01, b'a', ARRAY, 0x02, 0x01, 0x0B, 0x01, b'b', INT, 0x02,
    ]);
    assert_error(
        decode(&bad_inside, defaults()),
        9,
        &K::UnknownTag { tag: 0x0B },
    );
    assert_eq!(
        field(&bad_inside, "b", defaults()),
        Ok(Some(&[INT, 0x02][..]))
    );
    let a = field(&bad_inside, "a", defaults()).unwrap().unwrap();
    assert_eq!(a, [ARRAY, 0x02, 0x01, 0x0B]);
    assert_error(decode_value(a, defaults()), 3, &K::UnknownTag { tag: 0x0B });
    let mut odd_nan = doc(&[OBJECT, 0x0F, 0x02, 0x01, b'f', FLOAT]);
    odd_nan.extend_from_slice(&0x7FF8_0000_0000_0001_u64.to_le_bytes());
    odd_nan.extend_from_slice(&[0x01, b'g', TRUE]);
    assert_eq!(field(&odd_nan, "g", defaults()), Ok(Some(&[TRUE][..])));
}

#[test]
fn field_checks_the_framing_it_reads() {
    let bytes = encode(&value!({ "a": 1, "b": 2 }));
    // Bytes after the object are found before any field is read.
    let mut trailing = bytes.clone();
    trailing.push(NULL);
    assert_malformed(
        field(&trailing, "a", defaults()),
        "checking that the document ends after its value",
        CoreError::TrailingBytes {
            offset: bytes.len() as u64,
            count: 1,
        },
    );
    let scalar_then_more = doc(&[INT, 0x02, NULL]);
    assert_malformed(
        field(&scalar_then_more, "a", defaults()),
        "checking that the document ends after its value",
        CoreError::TrailingBytes {
            offset: 3,
            count: 1,
        },
    );
    // An object longer than its fields is found only when every field was
    // stepped over.
    let long = doc(&[OBJECT, 0x05, 0x01, 0x01, b'a', NULL, NULL]);
    assert_eq!(field(&long, "a", defaults()), Ok(Some(&[NULL][..])));
    assert_malformed(
        field(&long, "z", defaults()),
        "checking that an object ends after its last field",
        CoreError::TrailingBytes {
            offset: 7,
            count: 1,
        },
    );
    // A value that runs past the end of its object.
    assert_malformed(
        field(
            &doc(&[OBJECT, 0x04, 0x01, 0x01, b'a', INT]),
            "z",
            defaults(),
        ),
        "reading an Int",
        CoreError::UnexpectedEnd {
            offset: 7,
            needed: 1,
            available: 0,
        },
    );
    // Each kind of value is stepped over by its own framing.
    let every = value!({
        "n": null, "f": false, "t": true, "i": -300, "x": 0.5, "s": "sea", "y": [1, [2]],
        "o": { "k": "v" }
    });
    let mut every = every;
    if let Some(object) = every.as_object_mut() {
        object.insert("bytes", Value::Bytes(vec![1, 2, 3]));
        object.insert("ts", Value::Timestamp(Timestamp::from_nanos(-5)));
        object.insert("id", Value::Id(Id::from_u128(7)));
        object.insert("last", Value::Int(9));
    }
    let bytes = encode(&every);
    assert_eq!(
        field(&bytes, "last", defaults()),
        Ok(Some(&[INT, 0x12][..]))
    );
    assert_eq!(field(&bytes, "missing", defaults()), Ok(None));
}

#[test]
fn errors_name_the_offset_and_never_the_input() {
    let cases: [(Result<Value, SdocError>, &str); 9] = [
        (
            decode(&[0x02], defaults()),
            "SDOC at offset 0: format version 2 is not supported; this build reads version 1",
        ),
        (
            decode(&doc(&[0xFF]), defaults()),
            "SDOC at offset 1: tag 0xFF names no type",
        ),
        (
            decode(&doc(&[FLOAT, 1, 0, 0, 0, 0, 0, 0xF8, 0x7F]), defaults()),
            "SDOC at offset 1: a float is a NaN other than the canonical 0x7ff8000000000000",
        ),
        (
            decode(&doc(&[NULL, NULL]), defaults()),
            "SDOC at offset 2: the bytes are malformed",
        ),
        (
            decode(
                &doc(&[
                    OBJECT, 0x11, 0x02, 0x06, b's', b'e', b'c', b'r', b'e', b't', NULL, 0x06, b's',
                    b'e', b'c', b'r', b'e', b't', NULL,
                ]),
                defaults(),
            ),
            "SDOC at offset 12: a key repeats an earlier key of the same object",
        ),
        (
            decode(&doc(&[STRING, 0x02, b's', 0xFF]), defaults()),
            "SDOC at offset 4: a string or key is not UTF-8",
        ),
        (
            decode(&doc(&[ARRAY, 0x01, 0x00]), {
                let mut limits = defaults();
                limits.max_depth = 0;
                limits
            }),
            "SDOC at offset 1: arrays and objects are nested more than 0 deep",
        ),
        (
            decode(&doc(&[STRING, 0x04, b's', b'e', b'c', b'r']), {
                let mut limits = defaults();
                limits.max_string_bytes = 3;
                limits
            }),
            "SDOC at offset 2: a string of 4 bytes is over the limit of 3",
        ),
        (
            decode(&doc(&[ARRAY, 0x04, 0x03, NULL, NULL, NULL]), {
                let mut limits = defaults();
                limits.max_entries = 2;
                limits
            }),
            "SDOC at offset 3: an array or object of 3 entries is over the limit of 2",
        ),
    ];
    for (result, expected) in cases {
        let err = result.unwrap_err();
        assert_eq!(err.to_string(), expected);
        assert!(!err.to_string().contains("secret"), "{err}");
    }
    let mut limits = defaults();
    limits.max_document_bytes = 1;
    assert_eq!(
        decode(&doc(&[NULL]), limits).unwrap_err().to_string(),
        "SDOC at offset 0: the document is 2 bytes, over the limit of 1"
    );
}

#[test]
fn errors_chain_to_their_cause() {
    let err = decode(&doc(&[NULL, NULL]), defaults()).unwrap_err();
    assert_eq!(
        Chain::new(&err).to_string(),
        "SDOC at offset 2: the bytes are malformed: while checking that the document ends \
         after its value: 1 unexpected trailing byte at offset 2"
    );
    let err = decode(&doc(&[STRING, 0x02, b's', 0xFF]), defaults()).unwrap_err();
    let utf8 = String::from_utf8(vec![b's', 0xFF])
        .unwrap_err()
        .utf8_error();
    assert_eq!(
        err.source().map(ToString::to_string),
        Some(utf8.to_string())
    );
    for err in [
        decode(&[0x02], defaults()).unwrap_err(),
        decode(&doc(&[0xFF]), defaults()).unwrap_err(),
    ] {
        assert!(err.source().is_none(), "{err}");
    }
}

#[test]
fn sdoc_round_trips() {
    check_sized(
        "SDOC round-trips at the tightest limits, and one less fails",
        3000,
        test_values::wide,
        |v| {
            let bytes = encode(v);
            let n = needs(v);
            let mut exact = defaults();
            exact.max_depth = n.depth;
            exact.max_entries = n.entries;
            exact.max_string_bytes = n.string_bytes;
            exact.max_document_bytes = bytes.len();
            let back = decode(&bytes, exact).map_err(|e| format!("{e} under {exact:?}"))?;
            if !back.identical(v) {
                return Err(format!("decoded as {back:?}"));
            }
            if encode(&back) != bytes {
                return Err("the decoded value encodes differently".to_owned());
            }
            check_fields(&bytes, v, exact)?;
            // Each limit in turn one below what the bytes need, with the
            // error that must name it.
            let mut tighter = Vec::new();
            if let Some(max) = n.depth.checked_sub(1) {
                let mut limits = exact;
                limits.max_depth = max;
                tighter.push((limits, K::TooDeep { max }));
            }
            if let Some(max) = n.entries.checked_sub(1) {
                let mut limits = exact;
                limits.max_entries = max;
                let found = n.entries as u64;
                tighter.push((limits, K::TooManyEntries { max, found }));
            }
            if let Some(max) = n.string_bytes.checked_sub(1) {
                let mut limits = exact;
                limits.max_string_bytes = max;
                let found = n.string_bytes as u64;
                tighter.push((limits, K::StringTooLong { max, found }));
            }
            let mut limits = exact;
            limits.max_document_bytes = bytes.len() - 1;
            let found = bytes.len();
            tighter.push((
                limits,
                K::TooLarge {
                    max: found - 1,
                    found,
                },
            ));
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

/// Checks that `field` finds each of `value`'s top-level fields in
/// `bytes` as `decode` read it, and no other.
fn check_fields(bytes: &[u8], value: &Value, limits: Limits) -> Result<(), String> {
    let Some(object) = value.as_object() else {
        return match field(bytes, "", limits) {
            Ok(None) => Ok(()),
            other => Err(format!("a field of a non-object: {other:?}")),
        };
    };
    for (key, expected) in object {
        let found = field(bytes, key, limits)
            .map_err(|e| format!("field {key:?}: {e}"))?
            .ok_or_else(|| format!("no field {key:?}"))?;
        let found = decode_value(found, limits).map_err(|e| format!("field {key:?}: {e}"))?;
        if !found.identical(expected) {
            return Err(format!("field {key:?} is {found:?}"));
        }
    }
    let mut missing = String::from("\u{0}");
    while object.contains_key(&missing) {
        missing.push('\u{0}');
    }
    match field(bytes, &missing, limits) {
        Ok(None) => Ok(()),
        other => Err(format!("a missing field gives {other:?}")),
    }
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
fn sdoc_reencodes_identically() {
    let decoded = Cell::new(0_u32);
    let cases = 3000;
    check_sized(
        "whatever decodes encodes to the same bytes",
        cases,
        |rng, size| {
            let mut bytes = encode(&test_values::wide(rng, size));
            mutate(rng, &mut bytes);
            bytes
        },
        |bytes| {
            let Ok(value) = decode(bytes, defaults()) else {
                // What `decode` rejects, `field` must not panic on.
                let _ = field(bytes, "", defaults());
                return Ok(());
            };
            decoded.set(decoded.get() + 1);
            if encode(&value) != *bytes {
                return Err(format!("decodes as {value:?}, which encodes differently"));
            }
            check_fields(bytes, &value, defaults())
        },
    );
    // Enough mutated inputs decode for the property to mean something: 367
    // of the 3,000 do at the default seed.
    assert!(
        decoded.get() > cases / 20,
        "{} of {cases} decoded",
        decoded.get()
    );
}
