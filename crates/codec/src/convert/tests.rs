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

#![expect(
    clippy::indexing_slicing,
    reason = "test code indexes with known-good values"
)]

use std::cell::Cell;

use softshell_core::rng::Pcg32;
use softshell_core::testing::{check, check_sized};

use super::*;
use crate::test_values;
use crate::value::value;

use ConvertErrorKind as K;

const TWO_POW_53: i64 = 1 << 53;

record! {
    /// A record inside [`Sample`], once, in a list, and maybe.
    #[derive(Clone, Debug, PartialEq)]
    struct Inner {
        name: String,
        score: Option<f64>,
    }
}

record! {
    /// A field of every type this module converts.
    #[derive(Clone, Debug, PartialEq)]
    struct Sample {
        flag: bool,
        tiny: i8,
        small: i16,
        medium: i32,
        count: i64,
        byte: u8,
        word: u16,
        wide: u32,
        ratio: f64,
        name: String,
        when: Timestamp,
        id: Id,
        tags: Vec<String>,
        maybe: Option<i64>,
        any: Value,
        extra: Object,
        inner: Inner,
        inners: Vec<Inner>,
        nested: Option<Inner>,
    }
}

record! {
    /// No `Option` fields, so every field must be present.
    #[derive(Debug)]
    struct Strict {
        flag: bool,
        tiny: i8,
        ratio: f64,
        name: String,
        tags: Vec<u8>,
    }
}

const STRICT_FIELDS: [&str; 5] = ["flag", "tiny", "ratio", "name", "tags"];

record! {
    #[derive(Debug, PartialEq)]
    struct Empty {}
}

record! {
    #[derive(Debug, PartialEq)]
    pub(crate) struct Keywords {
        pub(crate) r#type: String,
        r#match: i64,
        pub r#plain: bool,
    }
}

fn object(entries: &[(&str, Value)]) -> Value {
    let entries: Vec<(String, Value)> = entries
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.clone()))
        .collect();
    Value::Object(Object::try_from(entries).unwrap())
}

fn field(name: &str) -> PathSegment {
    PathSegment::Field(name.to_owned())
}

/// One value of each of the ten variants.
fn one_of_each() -> [Value; 10] {
    [
        Value::Null,
        Value::Bool(true),
        Value::Int(1),
        Value::Float(1.5),
        Value::String("s".into()),
        Value::Bytes(vec![1]),
        Value::Timestamp(Timestamp::from_nanos(1)),
        Value::Id(Id::from_u128(1)),
        Value::Array(vec![]),
        Value::Object(Object::new()),
    ]
}

/// `T`'s error for each variant in [`one_of_each`] that it doesn't read,
/// and its value for each that it does.
fn read_each<T: FromValue>() -> Vec<(&'static str, Result<T, ConvertError>)> {
    one_of_each()
        .iter()
        .map(|v| (v.type_name(), T::from_value(v)))
        .collect()
}

/// Checks that `T` reads only the variants in `accepts` from
/// [`one_of_each`], and reports `expected` for every other.
fn reads_only<T: FromValue + std::fmt::Debug>(expected: &'static str, accepts: &[&str]) {
    for (found, result) in read_each::<T>() {
        if accepts.contains(&found) {
            assert!(result.is_ok(), "{found}: {result:?}");
        } else {
            assert_eq!(
                result.unwrap_err(),
                ConvertError::new(K::WrongType { expected, found }),
                "{found}"
            );
        }
    }
}

fn sample() -> Sample {
    Sample {
        flag: true,
        tiny: -8,
        small: -16,
        medium: -32,
        count: i64::MIN,
        byte: 8,
        word: 16,
        wide: 32,
        ratio: -0.0,
        name: "Tide tables".into(),
        when: Timestamp::from_nanos(-1),
        id: Id::from_u128(7),
        tags: vec!["ocean".into(), String::new()],
        maybe: Some(3),
        any: Value::Bytes(vec![0, 255]),
        extra: Object::try_from(vec![("k".to_owned(), Value::Null)]).unwrap(),
        inner: Inner {
            name: "a".into(),
            score: None,
        },
        inners: vec![
            Inner {
                name: "b".into(),
                score: Some(f64::INFINITY),
            },
            Inner {
                name: "c".into(),
                score: Some(0.5),
            },
        ],
        nested: None,
    }
}

#[test]
fn scalars_convert_to_their_variant() {
    let id = Id::from_u128(9);
    let when = Timestamp::from_nanos(9);
    let cases = [
        (true.to_value(), Value::Bool(true)),
        (i8::MIN.to_value(), Value::Int(-128)),
        (i16::MIN.to_value(), Value::Int(-32_768)),
        (i32::MIN.to_value(), Value::Int(-2_147_483_648)),
        (i64::MIN.to_value(), Value::Int(i64::MIN)),
        (u8::MAX.to_value(), Value::Int(255)),
        (u16::MAX.to_value(), Value::Int(65_535)),
        (u32::MAX.to_value(), Value::Int(4_294_967_295)),
        ((-0.0f64).to_value(), Value::Float(-0.0)),
        (f64::NAN.to_value(), Value::Float(f64::NAN)),
        ("text".to_value(), Value::String("text".into())),
        (String::from("own").to_value(), Value::String("own".into())),
        (when.to_value(), Value::Timestamp(when)),
        (id.to_value(), Value::Id(id)),
        (Value::Bytes(vec![1]).to_value(), Value::Bytes(vec![1])),
        (Object::new().to_value(), Value::Object(Object::new())),
        (None::<i32>.to_value(), Value::Null),
        (Some(2i32).to_value(), Value::Int(2)),
        (vec![1u8, 2].to_value(), value!([1, 2])),
        ([true, false][..].to_value(), value!([true, false])),
        (Vec::<String>::new().to_value(), value!([])),
    ];
    for (i, (got, expected)) in cases.iter().enumerate() {
        assert!(got.identical(expected), "case {i}: {got:?}");
    }
}

#[test]
fn scalars_read_back_what_they_write() {
    assert_eq!(bool::from_value(&false.to_value()), Ok(false));
    for i in [i8::MIN, -1, 0, i8::MAX] {
        assert_eq!(i8::from_value(&i.to_value()), Ok(i));
    }
    for i in [i16::MIN, i16::MAX] {
        assert_eq!(i16::from_value(&i.to_value()), Ok(i));
    }
    for i in [i32::MIN, i32::MAX] {
        assert_eq!(i32::from_value(&i.to_value()), Ok(i));
    }
    for i in [i64::MIN, i64::MAX] {
        assert_eq!(i64::from_value(&i.to_value()), Ok(i));
    }
    for i in [u8::MIN, u8::MAX] {
        assert_eq!(u8::from_value(&i.to_value()), Ok(i));
    }
    for i in [u16::MIN, u16::MAX] {
        assert_eq!(u16::from_value(&i.to_value()), Ok(i));
    }
    for i in [u32::MIN, u32::MAX] {
        assert_eq!(u32::from_value(&i.to_value()), Ok(i));
    }
    for f in [
        -0.0,
        0.0,
        f64::MIN_POSITIVE,
        f64::MAX,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ] {
        assert_eq!(
            f64::from_value(&f.to_value()).map(f64::to_bits),
            Ok(f.to_bits())
        );
    }
    assert!(f64::from_value(&f64::NAN.to_value()).unwrap().is_nan());
    assert_eq!(String::from_value(&"é".to_value()), Ok("é".to_owned()));
    let when = Timestamp::from_nanos(i64::MAX);
    assert_eq!(Timestamp::from_value(&when.to_value()), Ok(when));
    let id = Id::from_u128(u128::MAX);
    assert_eq!(Id::from_value(&id.to_value()), Ok(id));
    let any = value!({ "a": [null, 1.5] });
    assert!(Value::from_value(&any).unwrap().identical(&any));
    let object = any.as_object().unwrap().clone();
    assert!(
        Object::from_value(&object.to_value())
            .unwrap()
            .to_value()
            .identical(&any)
    );
    assert_eq!(Vec::<u8>::from_value(&value!([0, 255])), Ok(vec![0, 255]));
    assert_eq!(Option::<u8>::from_value(&Value::Int(1)), Ok(Some(1)));
}

#[test]
fn each_type_reads_only_its_own_variant() {
    reads_only::<bool>("bool", &["bool"]);
    reads_only::<i8>("int", &["int"]);
    reads_only::<i16>("int", &["int"]);
    reads_only::<i32>("int", &["int"]);
    reads_only::<i64>("int", &["int"]);
    reads_only::<u8>("int", &["int"]);
    reads_only::<u16>("int", &["int"]);
    reads_only::<u32>("int", &["int"]);
    reads_only::<f64>("float", &["int", "float"]);
    reads_only::<String>("string", &["string"]);
    reads_only::<Timestamp>("timestamp", &["timestamp"]);
    reads_only::<Id>("id", &["id"]);
    reads_only::<Vec<i64>>("array", &["array"]);
    reads_only::<Object>("object", &["object"]);
    reads_only::<Empty>("object", &["object"]);
    // `Option` reads `Null`, and whatever its inner type reads.
    reads_only::<Option<String>>("string", &["null", "string"]);
    // `Value` reads them all.
    for (found, result) in read_each::<Value>() {
        assert!(result.is_ok(), "{found}");
    }
}

#[test]
fn integers_reject_numbers_outside_their_range() {
    fn out_of_range<T: FromValue + std::fmt::Debug>(target: &'static str, values: &[i64]) {
        for &i in values {
            assert_eq!(
                T::from_value(&Value::Int(i)).unwrap_err(),
                ConvertError::new(K::NotRepresentable { target }),
                "{target} {i}"
            );
        }
    }
    out_of_range::<i8>("i8", &[-129, 128, i64::MIN, i64::MAX]);
    out_of_range::<i16>("i16", &[-32_769, 32_768]);
    out_of_range::<i32>("i32", &[-2_147_483_649, 2_147_483_648]);
    out_of_range::<u8>("u8", &[-1, 256]);
    out_of_range::<u16>("u16", &[-1, 65_536]);
    out_of_range::<u32>("u32", &[-1, 4_294_967_296, i64::MIN]);
}

#[test]
fn integers_never_read_a_float() {
    for f in [5.0, 0.0, -0.0] {
        assert_eq!(
            i64::from_value(&Value::Float(f)).unwrap_err(),
            ConvertError::new(K::WrongType {
                expected: "int",
                found: "float"
            })
        );
    }
}

#[test]
fn f64_reads_the_ints_it_holds_exactly() {
    let exact = [
        0,
        -1,
        2,
        TWO_POW_53,
        -TWO_POW_53,
        TWO_POW_53 + 2,
        -TWO_POW_53 - 2,
        i64::MIN,
        1 << 62,
    ];
    for i in exact {
        let f = f64::from_value(&Value::Int(i)).unwrap();
        assert_eq!(Value::Float(f), Value::Int(i), "{i}");
    }
    assert_eq!(
        f64::from_value(&Value::Int(-(1 << 62))),
        Ok(-4_611_686_018_427_387_904.0)
    );
    let inexact = [
        TWO_POW_53 + 1,
        -TWO_POW_53 - 1,
        i64::MAX,
        i64::MAX - 1,
        i64::MIN + 1,
        (1 << 62) + 1,
    ];
    for i in inexact {
        assert_eq!(
            f64::from_value(&Value::Int(i)).unwrap_err(),
            ConvertError::new(K::NotRepresentable { target: "f64" }),
            "{i}"
        );
    }
}

#[test]
fn option_reads_null_and_a_missing_field_as_none() {
    assert_eq!(Option::<i64>::from_value(&Value::Null), Ok(None));
    assert_eq!(Option::<i64>::from_missing(), Some(None));
    assert_eq!(Option::<Option<i64>>::from_missing(), Some(None));
    assert_eq!(i64::from_missing(), None);
    assert_eq!(String::from_missing(), None);
    assert!(Value::from_missing().is_none());
    assert_eq!(Vec::<i64>::from_missing(), None);
    assert_eq!(Empty::from_missing(), None);
    assert_eq!(
        Option::<i64>::from_value(&Value::Float(0.5)).unwrap_err(),
        ConvertError::new(K::WrongType {
            expected: "int",
            found: "float"
        })
    );
}

#[test]
fn an_array_error_names_the_first_bad_element() {
    let err = Vec::<u8>::from_value(&value!([1, 2, 300, "x"])).unwrap_err();
    assert_eq!(*err.kind(), K::NotRepresentable { target: "u8" });
    assert_eq!(err.path(), [PathSegment::Index(2)]);
    let err = Vec::<Vec<String>>::from_value(&value!([[], ["a", "b", null]])).unwrap_err();
    assert_eq!(
        *err.kind(),
        K::WrongType {
            expected: "string",
            found: "null"
        }
    );
    assert_eq!(err.path(), [PathSegment::Index(1), PathSegment::Index(2)]);
}

#[test]
fn a_record_writes_its_fields_in_declared_order() {
    let v = sample().to_value();
    let keys: Vec<&str> = v.as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        [
            "flag", "tiny", "small", "medium", "count", "byte", "word", "wide", "ratio", "name",
            "when", "id", "tags", "maybe", "any", "extra", "inner", "inners", "nested",
        ]
    );
    let expected = value!({
        "flag": true,
        "tiny": -8,
        "small": -16,
        "medium": -32,
        "count": (i64::MIN),
        "byte": 8,
        "word": 16,
        "wide": 32,
        "ratio": -0.0,
        "name": "Tide tables",
        "when": (Timestamp::from_nanos(-1)),
        "id": (Id::from_u128(7)),
        "tags": ["ocean", ""],
        "maybe": 3,
        "any": (Value::Bytes(vec![0, 255])),
        "extra": { "k": null },
        "inner": { "name": "a", "score": null },
        "inners": [
            { "name": "b", "score": (f64::INFINITY) },
            { "name": "c", "score": 0.5 },
        ],
        "nested": null,
    });
    assert!(v.identical(&expected), "{v:?}");
}

#[test]
fn a_record_reads_back_what_it_writes() {
    let s = sample();
    assert_eq!(Sample::from_value(&s.to_value()), Ok(s));
    assert_eq!(Empty::from_value(&Empty {}.to_value()), Ok(Empty {}));
}

#[test]
fn a_record_reads_its_entries_in_any_order() {
    let v = object(&[("score", Value::Float(1.0)), ("name", Value::from("n"))]);
    let inner = Inner::from_value(&v).unwrap();
    assert_eq!(
        inner,
        Inner {
            name: "n".into(),
            score: Some(1.0)
        }
    );
    let keys: Vec<String> = inner
        .to_value()
        .as_object()
        .unwrap()
        .keys()
        .map(str::to_owned)
        .collect();
    assert_eq!(keys, ["name", "score"]);
}

#[test]
fn a_record_reads_only_an_object() {
    for v in one_of_each() {
        if v.as_object().is_some() {
            continue;
        }
        let err = Inner::from_value(&v).unwrap_err();
        assert_eq!(
            err,
            ConvertError::new(K::WrongType {
                expected: "object",
                found: v.type_name()
            })
        );
        assert!(err.path().is_empty());
    }
}

#[test]
fn a_missing_field_is_named() {
    let err = Inner::from_value(&value!({ "score": 1.0 })).unwrap_err();
    assert_eq!(*err.kind(), K::MissingField);
    assert_eq!(err.path(), [field("name")]);
    // An `Option` field reads as `None` when it is missing.
    assert_eq!(
        Inner::from_value(&value!({ "name": "n" })),
        Ok(Inner {
            name: "n".into(),
            score: None
        })
    );
}

#[test]
fn a_mistyped_field_is_named() {
    let err = Inner::from_value(&value!({ "name": 1, "score": 1.0 })).unwrap_err();
    assert_eq!(
        *err.kind(),
        K::WrongType {
            expected: "string",
            found: "int"
        }
    );
    assert_eq!(err.path(), [field("name")]);
    let err = Inner::from_value(&value!({ "name": "n", "score": "high" })).unwrap_err();
    assert_eq!(
        *err.kind(),
        K::WrongType {
            expected: "float",
            found: "string"
        }
    );
    assert_eq!(err.path(), [field("score")]);
}

#[test]
fn an_unknown_field_is_named_with_its_entry() {
    let err =
        Inner::from_value(&value!({ "name": "n", "score": null, "colour": "red" })).unwrap_err();
    assert_eq!(*err.kind(), K::UnknownField { entry: 2 });
    assert_eq!(err.path(), [field("colour")]);
    // The first unknown entry, in the object's order.
    let err = Inner::from_value(&value!({ "x": 1, "name": "n", "y": 2 })).unwrap_err();
    assert_eq!(*err.kind(), K::UnknownField { entry: 0 });
    assert_eq!(err.path(), [field("x")]);
    // A key that differs from a field only in case is unknown.
    let err = Empty::from_value(&value!({ "Name": 1 })).unwrap_err();
    assert_eq!(*err.kind(), K::UnknownField { entry: 0 });
    assert_eq!(err.path(), [field("Name")]);
}

#[test]
fn fields_are_checked_in_declared_order_before_unknown_entries() {
    // `name` is missing and `score` is mistyped: `name` comes first.
    let err = Inner::from_value(&value!({ "extra": 1, "score": "x" })).unwrap_err();
    assert_eq!(
        (err.kind(), err.path()),
        (&K::MissingField, &[field("name")][..])
    );
    // With `name` present, `score` is next.
    let err = Inner::from_value(&value!({ "extra": 1, "score": "x", "name": "n" })).unwrap_err();
    assert_eq!(err.path(), [field("score")]);
    // With both fields good, the unknown entry is the error.
    let err = Inner::from_value(&value!({ "extra": 1, "score": 2, "name": "n" })).unwrap_err();
    assert_eq!(err.path(), [field("extra")]);
}

#[test]
fn a_nested_error_names_the_whole_path() {
    let mut v = sample().to_value();
    let inners = v
        .as_object_mut()
        .unwrap()
        .get_mut("inners")
        .unwrap()
        .as_array_mut()
        .unwrap();
    inners[1]
        .as_object_mut()
        .unwrap()
        .insert("score", Value::Int(TWO_POW_53 + 1));
    let err = Sample::from_value(&v).unwrap_err();
    assert_eq!(*err.kind(), K::NotRepresentable { target: "f64" });
    assert_eq!(
        err.path(),
        [field("inners"), PathSegment::Index(1), field("score")]
    );
    assert_eq!(
        err.to_string(),
        "`inners.1.score`: f64 can't hold the number exactly"
    );

    let mut v = sample().to_value();
    v.as_object_mut()
        .unwrap()
        .insert("nested", value!({ "name": "n", "rank": 1 }));
    let err = Sample::from_value(&v).unwrap_err();
    assert_eq!(*err.kind(), K::UnknownField { entry: 1 });
    assert_eq!(err.path(), [field("nested"), field("rank")]);
    assert_eq!(err.to_string(), "`nested`: unknown field at entry 1");
}

#[test]
fn a_raw_identifier_is_written_without_its_prefix() {
    let k = Keywords {
        r#type: "t".into(),
        r#match: 1,
        r#plain: true,
    };
    let v = k.to_value();
    assert!(
        v.identical(&value!({ "type": "t", "match": 1, "plain": true })),
        "{v:?}"
    );
    assert_eq!(Keywords::from_value(&v), Ok(k));
    let err =
        Keywords::from_value(&value!({ "r#type": "t", "match": 1, "plain": true })).unwrap_err();
    assert_eq!(
        (err.kind(), err.path()),
        (&K::MissingField, &[field("type")][..])
    );
}

#[test]
fn an_empty_record_reads_only_an_empty_object() {
    assert!(Empty {}.to_value().identical(&value!({})));
    assert_eq!(Empty::from_value(&value!({})), Ok(Empty {}));
    let err = Empty::from_value(&value!({ "a": null })).unwrap_err();
    assert_eq!(
        (err.kind(), err.path()),
        (&K::UnknownField { entry: 0 }, &[field("a")][..])
    );
}

#[test]
fn display_names_the_path_but_never_a_key_from_the_value() {
    let cases = [
        (
            ConvertError::new(K::MissingField).in_field("title"),
            "`title`: missing field",
        ),
        (
            ConvertError::new(K::wrong_type("object", &Value::Int(1))),
            "top-level value: expected object, found int",
        ),
        (
            ConvertError::new(K::wrong_type("string", &Value::Null))
                .at_index(3)
                .in_field("tags"),
            "`tags.3`: expected string, found null",
        ),
        (
            ConvertError::new(K::NotRepresentable { target: "u8" }).at_index(0),
            "`0`: u8 can't hold the number exactly",
        ),
        (
            ConvertError::new(K::NotRepresentable { target: "u8" }),
            "top-level value: u8 can't hold the number exactly",
        ),
        (
            ConvertError::new(K::UnknownField { entry: 4 }).in_field("secret key"),
            "top-level value: unknown field at entry 4",
        ),
        (
            ConvertError::new(K::UnknownField { entry: 0 })
                .in_field("secret key")
                .in_field("meta"),
            "`meta`: unknown field at entry 0",
        ),
    ];
    for (err, expected) in cases {
        assert_eq!(err.to_string(), expected);
    }
}

#[test]
fn errors_have_no_source() {
    let err = ConvertError::new(K::MissingField).in_field("a");
    assert!(err.source().is_none());
}

#[test]
fn the_path_builds_from_the_inside_out() {
    let err = ConvertError::new(K::MissingField)
        .in_field("c")
        .at_index(1)
        .in_field("b")
        .at_index(0);
    assert_eq!(
        err.path(),
        [
            PathSegment::Index(0),
            field("b"),
            PathSegment::Index(1),
            field("c")
        ]
    );
    assert_eq!(err.to_string(), "`0.b.1.c`: missing field");
}

fn random_inner(rng: &mut Pcg32) -> Inner {
    Inner {
        name: test_values::string(rng, 8, false),
        score: (rng.next_u32() & 1 == 0).then(|| test_values::float(rng, false)),
    }
}

fn random_sample(rng: &mut Pcg32, size: u32) -> Sample {
    let int = |rng: &mut Pcg32| test_values::int(rng, false);
    let inners = (0..rng.range(0..4)).map(|_| random_inner(rng)).collect();
    let tags = (0..rng.range(0..4))
        .map(|_| test_values::string(rng, size, false))
        .collect();
    let extra = match test_values::wide(rng, size) {
        Value::Object(object) => object,
        _ => Object::new(),
    };
    Sample {
        flag: rng.next_u32() & 1 == 1,
        tiny: int(rng).to_le_bytes()[0].cast_signed(),
        small: i16::from_le_bytes([
            rng.next_u32().to_le_bytes()[0],
            rng.next_u32().to_le_bytes()[1],
        ]),
        medium: rng.next_u32().cast_signed(),
        count: int(rng),
        byte: rng.next_u32().to_le_bytes()[0],
        word: u16::from_le_bytes([
            rng.next_u32().to_le_bytes()[0],
            rng.next_u32().to_le_bytes()[1],
        ]),
        wide: rng.next_u32(),
        ratio: test_values::float(rng, false),
        name: test_values::string(rng, size, false),
        when: test_values::timestamp(rng, false),
        id: test_values::id(rng, false),
        tags,
        maybe: (rng.next_u32() & 1 == 0).then(|| int(rng)),
        any: test_values::wide(rng, size),
        extra,
        inner: random_inner(rng),
        inners,
        nested: (rng.next_u32() & 1 == 0).then(|| random_inner(rng)),
    }
}

#[test]
fn records_round_trip() {
    check_sized("records_round_trip", 500, random_sample, |s| {
        let v = s.to_value();
        let back = Sample::from_value(&v).map_err(|e| format!("{e}"))?;
        // Debug shows every field exactly, `-0.0` and NaN included.
        if format!("{back:?}") != format!("{s:?}") {
            return Err(format!("read back {back:?}"));
        }
        if !back.to_value().identical(&v) {
            return Err("writing it again gave another value".into());
        }
        Ok(())
    });
}

/// The value at `path` in `v`.
fn at<'a>(v: &'a Value, path: &[PathSegment]) -> Option<&'a Value> {
    path.iter().try_fold(v, |v, segment| match segment {
        PathSegment::Field(name) => v.as_object()?.get(name),
        PathSegment::Index(i) => v.as_array()?.get(*i),
    })
}

/// A value that is often a [`Strict`] record, often nearly one, and
/// sometimes anything at all.
fn random_strict(rng: &mut Pcg32, size: u32) -> Value {
    if rng.range(0..10) == 0 {
        return test_values::wide(rng, size);
    }
    let mut keys = STRICT_FIELDS.to_vec();
    rng.shuffle(&mut keys);
    let mut object = Object::new();
    for key in keys {
        if rng.range(0..8) == 0 {
            continue;
        }
        let value = match rng.range(0..4) {
            0 => test_values::narrow(rng, size),
            1 => test_values::wide(rng, size),
            _ => match key {
                "flag" => Value::Bool(rng.next_u32() & 1 == 1),
                "tiny" => Value::Int(test_values::int(rng, true)),
                "ratio" => match rng.range(0..2) {
                    0 => Value::Int(test_values::int(rng, false)),
                    _ => Value::Float(test_values::float(rng, false)),
                },
                "name" => Value::String(test_values::string(rng, size, false)),
                _ => Value::Array(
                    (0..rng.range(0..5))
                        .map(|_| Value::Int(i64::try_from(rng.range(0..300)).unwrap()))
                        .collect(),
                ),
            },
        };
        object.insert(key, value);
        if rng.range(0..8) == 0 {
            let unknown = format!("x{}", test_values::string(rng, 4, true));
            object.insert(unknown, test_values::narrow(rng, size));
        }
    }
    Value::Object(object)
}

#[test]
fn reading_any_value_explains_itself() {
    // How often each outcome came up: success, then the four error kinds
    // in the order of `outcome`, then an error in an array element.
    let seen = Cell::new([0u32; 6]);
    let count = |i: usize| {
        let mut counts = seen.get();
        counts[i] += 1;
        seen.set(counts);
    };
    check_sized(
        "reading_any_value_explains_itself",
        2000,
        random_strict,
        |v| match Strict::from_value(v) {
            Ok(record) => {
                count(0);
                // Every entry is a field, and holds what the record holds.
                let written = record.to_value();
                let (Some(written), Some(object)) = (written.as_object(), v.as_object()) else {
                    return Err("not an object".into());
                };
                if object.len() != written.len() {
                    return Err(format!("read {record:?}, which has other fields"));
                }
                for (key, value) in written {
                    if object.get(key) != Some(value) {
                        return Err(format!("`{key}` read as {value:?}"));
                    }
                }
                Ok(())
            }
            Err(err) => {
                count(outcome(&err));
                if err.path().len() > 1 {
                    count(5);
                }
                explains(v, &err)
            }
        },
    );
    let seen = seen.get();
    assert!(
        seen.iter().all(|&n| n > 0),
        "an outcome never came up: {seen:?}"
    );
}

/// Where [`reading_any_value_explains_itself`] counts `err`.
const fn outcome(err: &ConvertError) -> usize {
    match err.kind() {
        K::MissingField => 1,
        K::UnknownField { .. } => 2,
        K::WrongType { .. } => 3,
        K::NotRepresentable { .. } => 4,
    }
}

/// Checks that `err` describes a real problem with `v`, where it says.
fn explains(v: &Value, err: &ConvertError) -> Result<(), String> {
    let wrong = |why: &str| Err(format!("{err:?} for {v:?}: {why}"));
    let Some((first, rest)) = err.path().split_first() else {
        return match (err.kind(), v) {
            (
                K::WrongType {
                    expected: "object",
                    found,
                },
                v,
            ) if v.as_object().is_none() && *found == v.type_name() => Ok(()),
            _ => wrong("a top-level error for an object"),
        };
    };
    let object = v.as_object().ok_or("a field error for a non-object")?;
    let PathSegment::Field(name) = first else {
        return wrong("the path starts with an index");
    };
    match err.kind() {
        K::MissingField if rest.is_empty() && !object.contains_key(name) => Ok(()),
        K::UnknownField { entry } if rest.is_empty() => match object.iter().nth(*entry) {
            Some((key, _)) if key == name && !STRICT_FIELDS.contains(&key) => Ok(()),
            _ => wrong("that entry is no unknown field"),
        },
        K::WrongType { found, .. } => match at(v, err.path()) {
            Some(bad) if bad.type_name() == *found => Ok(()),
            _ => wrong("the path doesn't lead to a value of that type"),
        },
        K::NotRepresentable { .. } => match at(v, err.path()) {
            Some(Value::Int(_)) => Ok(()),
            _ => wrong("the path doesn't lead to an integer"),
        },
        _ => wrong("an unexpected kind"),
    }
}

#[test]
fn the_record_macro_takes_trailing_commas_and_attributes() {
    record! {
        #[derive(Debug, Default, PartialEq)]
        #[must_use]
        struct Trailing {
            /// A documented field.
            #[doc(alias = "first")]
            a: i64,
            b: Option<bool>,
        }
    }
    let t = Trailing { a: 1, b: None };
    assert_eq!(
        Trailing::from_value(&t.to_value()),
        Ok(Trailing { a: 1, b: None })
    );
    assert_eq!(Trailing::default(), Trailing { a: 0, b: None });
}

#[test]
fn values_round_trip_through_value() {
    check(
        "values_round_trip_through_value",
        200,
        |rng| test_values::wide(rng, 60),
        |v| {
            let back = Value::from_value(&v.to_value()).map_err(|e| e.to_string())?;
            if back.identical(v) {
                Ok(())
            } else {
                Err(format!("read back {back:?}"))
            }
        },
    );
}
