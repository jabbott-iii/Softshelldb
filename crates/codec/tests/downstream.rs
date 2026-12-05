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

//! The value model, `value!`, `record!`, and JSON as other crates will use
//! them: the macros expand at a call site outside this crate, where clippy
//! runs with warnings as errors, and the architecture document's examples
//! build.

use std::collections::BTreeSet;
use std::error::Error;

use softshell_codec::convert::{
    ConvertError, ConvertErrorKind, FromValue, PathSegment, ToValue, record,
};
use softshell_codec::json::{self, JsonErrorKind};
use softshell_codec::value::{self, Object, Value, value};
use softshell_codec::{jsonc, sdoc};
use softshell_core::clock::Timestamp;
use softshell_core::error::Chain;
use softshell_core::id::Id;
use softshell_core::limits::Limits;

struct Note {
    title: String,
    tags: Vec<String>,
}

#[test]
fn documents_build_with_every_key_form() {
    let note = Note {
        title: "Tide tables".into(),
        tags: vec!["ocean".into(), "notes".into()],
    };
    let key = "count";
    let id = Id::from_u128(1);
    // Parenthesized keys, references, method calls and casts, as a
    // caller writes them: none may warn.
    let doc = value!({
        "_id": (Value::Id(id)),
        "title": &note.title,
        "tags": (note.tags.iter().map(|t| Value::from(t.as_str())).collect::<Vec<_>>()),
        "tag_count": note.tags.len() as i64,
        (format!("{key}_plus_one")): 1 + 1,
        key: 1,
        (key.to_uppercase()): null,
        "when": (Timestamp::from_nanos(0)),
        "nested": { "deep": [[], {}, -1, "x"] },
    });
    let object = doc.as_object().unwrap();
    assert_eq!(
        object.keys().collect::<Vec<_>>(),
        [
            "_id",
            "title",
            "tags",
            "tag_count",
            "count_plus_one",
            "count",
            "COUNT",
            "when",
            "nested"
        ]
    );
    assert!(object.get("tag_count").unwrap().identical(&Value::Int(2)));

    // Through extended JSON and back.
    let text = json::to_string_pretty(&doc);
    let back = json::parse(&text, Limits::default()).unwrap();
    assert!(back.identical(&doc), "{text}");
    assert_eq!(back.to_string(), json::to_string_compact(&doc));
}

#[test]
fn the_architecture_examples_build() {
    // The `value!` calls in docs/01-architecture.md and README.md, as
    // written there.
    let a = value!({ "title": "Tide tables", "tags": ["ocean"] });
    let b = value!({ "title": "Tide pools", "tags": ["ocean"] });
    assert_eq!(
        json::to_string_compact(&a),
        r#"{"title":"Tide tables","tags":["ocean"]}"#
    );
    assert_ne!(a, b);
    let note = value!({
        "title": "Tide tables",
        "tags": ["ocean"],
        "body": "Low tide is the best time to explore tide pools.",
    });
    assert_eq!(note.as_object().unwrap().len(), 3);
    assert!(value!({}).as_object().unwrap().is_empty());
    let count = value!({ "count": 1 });
    assert!(
        count
            .as_object()
            .unwrap()
            .get("count")
            .unwrap()
            .identical(&Value::Int(1))
    );
    let query = value!({ "tags": { "$in": ["ocean"] } });
    assert_eq!(
        json::to_string_compact(&query),
        r#"{"tags":{"$in":["ocean"]}}"#
    );
}

#[test]
fn values_work_as_ordered_set_members() {
    let set: BTreeSet<Value> = [
        Value::Int(5),
        Value::Float(5.0),
        Value::Float(f64::NAN),
        Value::Float(-f64::NAN),
        Value::from("a"),
        Value::Null,
    ]
    .into_iter()
    .collect();
    // 5 and 5.0 are one member, and so are the NaNs.
    assert_eq!(set.len(), 4);
    assert!(set.first().unwrap().is_null());
}

#[test]
fn objects_and_errors_from_outside() {
    let mut object = Object::new();
    object.insert("a", 1);
    let err = Object::try_from(vec![
        ("k".to_owned(), Value::Null),
        ("k".to_owned(), Value::Null),
    ])
    .unwrap_err();
    assert_eq!((err.key(), err.index()), ("k", 1));
    let _: &dyn Error = &err;

    let text = "{\n  // a config\n  \"dir\": \"x\",\n  \"dir\": \"y\",\n}";
    let err = jsonc::parse(text, Limits::default()).unwrap_err();
    assert!(matches!(err.kind(), JsonErrorKind::DuplicateKey { key } if key == "dir"));
    assert_eq!((err.line(), err.column(), err.format()), (4, 3, "JSONC"));
    assert_eq!(
        Chain::new(&err).to_string(),
        "JSONC at line 4, column 3: a key repeats an earlier key of the same object"
    );
    let err = json::parse(r#"{"$ts": "1600-01-01T00:00:00Z"}"#, Limits::default()).unwrap_err();
    assert!(err.source().is_some());
    let _ = value::Value::Null;
}

record! {
    /// The record in the codec spec's "Typed conversions", as written there.
    pub struct Entry { title: String, tags: Vec<String>, created: Timestamp }
}

/// A type of the caller's own, with conversions written by hand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stars(u8);

impl ToValue for Stars {
    fn to_value(&self) -> Value {
        self.0.to_value()
    }
}

impl FromValue for Stars {
    fn from_value(value: &Value) -> Result<Self, ConvertError> {
        let stars = u8::from_value(value)?;
        if stars > 5 {
            return Err(ConvertError::new(ConvertErrorKind::NotRepresentable {
                target: "Stars",
            }));
        }
        Ok(Self(stars))
    }
}

record! {
    /// A link from a review, nested in it.
    #[derive(Clone, Debug, PartialEq)]
    pub struct Link {
        /// Where it points.
        pub url: String,
        /// What kind of link it is, a raw identifier.
        pub r#type: Option<String>,
    }
}

record! {
    /// A record with public fields, a nested record, and a field of the
    /// caller's own type.
    #[derive(Clone, Debug, PartialEq)]
    pub struct Review {
        /// The review's ID.
        pub _id: Id,
        /// How many stars, from 0 to 5.
        pub stars: Stars,
        /// What it links to.
        pub links: Vec<Link>,
        /// When it was written, if known.
        pub written: Option<Timestamp>,
    }
}

fn review() -> Review {
    Review {
        _id: Id::from_u128(42),
        stars: Stars(4),
        links: vec![Link {
            url: "https://example.com/tides".into(),
            r#type: Some("source".into()),
        }],
        written: None,
    }
}

#[test]
fn records_convert_to_a_value_and_back_unchanged() {
    let entry = Entry {
        title: "Tide tables".into(),
        tags: vec!["ocean".into()],
        created: Timestamp::from_nanos(1_730_000_000_000_000_000),
    };
    let v = entry.to_value();
    assert!(v.identical(&value!({
        "title": "Tide tables",
        "tags": ["ocean"],
        "created": (Timestamp::from_nanos(1_730_000_000_000_000_000)),
    })));
    let back = Entry::from_value(&v).unwrap();
    assert_eq!(
        (back.title, back.tags, back.created),
        (entry.title, entry.tags, entry.created)
    );

    let review = review();
    let v = review.to_value();
    assert!(v.identical(&value!({
        "_id": (Id::from_u128(42)),
        "stars": 4,
        "links": [{ "url": "https://example.com/tides", "type": "source" }],
        "written": null,
    })));
    assert_eq!(Review::from_value(&v), Ok(review.clone()));

    // Through SDOC and extended JSON, as a stored document travels.
    let stored = sdoc::decode(&sdoc::encode(&v), Limits::default()).unwrap();
    assert_eq!(Review::from_value(&stored), Ok(review.clone()));
    let text = json::to_string_compact(&v);
    let parsed = json::parse(&text, Limits::default()).unwrap();
    assert_eq!(Review::from_value(&parsed), Ok(review));
}

#[test]
fn a_missing_or_mistyped_field_is_named() {
    // `Entry` has no `Debug`, as the spec writes it, so no `unwrap_err`.
    let Err(err) = Entry::from_value(&value!({ "title": "t", "tags": [] })) else {
        panic!("read an entry with no `created`");
    };
    assert_eq!(*err.kind(), ConvertErrorKind::MissingField);
    assert_eq!(err.path(), [PathSegment::Field("created".into())]);
    assert_eq!(err.to_string(), "`created`: missing field");

    let Err(err) = Entry::from_value(&value!({
        "title": "t",
        "tags": ["a", 2],
        "created": (Timestamp::from_nanos(0)),
    })) else {
        panic!("read an entry with an integer tag");
    };
    assert_eq!(
        *err.kind(),
        ConvertErrorKind::WrongType {
            expected: "string",
            found: "int"
        }
    );
    assert_eq!(
        err.path(),
        [PathSegment::Field("tags".into()), PathSegment::Index(1)]
    );
    assert_eq!(
        Chain::new(&err).to_string(),
        "`tags.1`: expected string, found int"
    );

    // A caller's own error gets the field's name in front of it too.
    let mut v = review().to_value();
    v.as_object_mut().unwrap().insert("stars", 6);
    let err = Review::from_value(&v).unwrap_err();
    assert_eq!(
        *err.kind(),
        ConvertErrorKind::NotRepresentable { target: "Stars" }
    );
    assert_eq!(
        err.to_string(),
        "`stars`: Stars can't hold the number exactly"
    );

    // An unknown field is named by its path, but not shown by `Display`.
    let mut v = review().to_value();
    v.as_object_mut().unwrap().insert("password", "hunter2");
    let err = Review::from_value(&v).unwrap_err();
    assert_eq!(*err.kind(), ConvertErrorKind::UnknownField { entry: 4 });
    assert_eq!(err.path(), [PathSegment::Field("password".into())]);
    assert_eq!(err.to_string(), "top-level value: unknown field at entry 4");
    let _: &dyn Error = &err;
}
