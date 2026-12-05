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

//! Conversions between Rust types and [`Value`]: the [`ToValue`] and
//! [`FromValue`] traits, the [`record!`] macro, which implements both for a
//! plain struct, and [`ConvertError`], which says what didn't convert and
//! where.
//!
//! The conversions need no procedural macros and no serde (ADR-0013, the
//! value model), so a struct declared with [`record!`] becomes an object
//! with one entry per field, in the order the fields are declared:
//!
//! ```
//! use softshell_codec::convert::{FromValue, ToValue, record};
//! use softshell_codec::value::value;
//! use softshell_core::clock::Timestamp;
//!
//! record! {
//!     #[derive(Debug, PartialEq)]
//!     pub struct Note {
//!         pub title: String,
//!         pub tags: Vec<String>,
//!         pub created: Timestamp,
//!     }
//! }
//!
//! let note = Note {
//!     title: "Tide tables".into(),
//!     tags: vec!["ocean".into()],
//!     created: Timestamp::from_nanos(0),
//! };
//! let stored = note.to_value();
//! assert!(stored.identical(&value!({
//!     "title": "Tide tables",
//!     "tags": ["ocean"],
//!     "created": (Timestamp::from_nanos(0)),
//! })));
//! assert_eq!(Note::from_value(&stored)?, note);
//!
//! // A field of the wrong type is an error that names the field.
//! let err = Note::from_value(&value!({ "title": 7, "tags": [], "created": null })).unwrap_err();
//! assert_eq!(err.to_string(), "`title`: expected string, found int");
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! [`FromValue`] is strict: it accepts only the variant a type converts
//! to, so an `i64` field doesn't read `Float(5.0)`. The one exception is
//! `f64`, which also reads an `Int` that it holds exactly, because
//! `value!` and JSON write `2` as an `Int`.

// Conversions read values from hostile input: no panics, no overflow.
#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

use std::cmp::Ordering;
use std::error::Error;
use std::fmt;

use softshell_core::clock::Timestamp;
use softshell_core::id::Id;

use crate::value::{Object, Value, cmp_int_float};

#[doc(inline)]
pub use crate::__record as record;

/// A type that converts to a [`Value`].
///
/// The conversion can't fail. This crate implements it for `bool`; `i8`,
/// `i16`, `i32`, `i64`, `u8`, `u16`, and `u32`, as `Int`; `f64`, as
/// `Float`; `str` and `String`; [`Timestamp`]; [`Id`]; [`Value`] and
/// [`Object`], as themselves; slices and `Vec`s of a `ToValue` type, as
/// `Array`; and `Option` of one, with `None` as `Null`. [`record!`]
/// implements it for a struct.
///
/// `u64` and `usize` don't implement it, because some of their values
/// don't fit an `Int`. A `Vec<u8>` converts to an array of integers; for
/// bytes, use a [`Value`] holding [`Value::Bytes`].
pub trait ToValue {
    /// This value as a [`Value`].
    fn to_value(&self) -> Value;
}

/// A type that converts from a [`Value`], or explains why it can't.
///
/// This crate implements it for every type that implements [`ToValue`],
/// except `str` and slices, and each reads back exactly what its
/// [`ToValue`] writes. [`record!`] implements it for a struct.
pub trait FromValue: Sized {
    /// Converts `value`.
    ///
    /// # Errors
    ///
    /// [`ConvertErrorKind::WrongType`] for a value of another type, and
    /// [`ConvertErrorKind::NotRepresentable`] for a number the type can't
    /// hold exactly. Within an array or a record, the error's
    /// [`path`](ConvertError::path) leads to the element or field that
    /// failed, and a record also reports
    /// [`MissingField`](ConvertErrorKind::MissingField) and
    /// [`UnknownField`](ConvertErrorKind::UnknownField).
    fn from_value(value: &Value) -> Result<Self, ConvertError>;

    /// What a [`record!`] field of this type holds when its object has no
    /// entry for it. The default, `None`, makes a missing field an error;
    /// `Option<T>` returns `Some(None)`, so a missing field reads as
    /// `None`, as `null` does.
    #[must_use]
    fn from_missing() -> Option<Self> {
        None
    }
}

/// A [`Value`] didn't convert to a Rust type.
///
/// It holds what was wrong, as a [`ConvertErrorKind`], and the
/// [`path`](Self::path) from the converted value to the place where it
/// went wrong. Its `Display` names that path, but never a key that came
/// from the value: it shows an unknown field by its entry's position in
/// its object, not by its key. The other fields on a path are the
/// record's own field names, so the message is safe to log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConvertError {
    kind: ConvertErrorKind,
    path: Vec<PathSegment>,
}

impl ConvertError {
    /// An error of `kind` at the value being converted. Add the path to
    /// it with [`in_field`](Self::in_field) and
    /// [`at_index`](Self::at_index), innermost first.
    ///
    /// ```
    /// use softshell_codec::convert::{ConvertError, ConvertErrorKind, PathSegment};
    ///
    /// let err = ConvertError::new(ConvertErrorKind::MissingField)
    ///     .in_field("title")
    ///     .at_index(2)
    ///     .in_field("notes");
    /// assert_eq!(
    ///     err.path(),
    ///     [
    ///         PathSegment::Field("notes".into()),
    ///         PathSegment::Index(2),
    ///         PathSegment::Field("title".into()),
    ///     ],
    /// );
    /// assert_eq!(err.to_string(), "`notes.2.title`: missing field");
    /// ```
    #[must_use]
    pub const fn new(kind: ConvertErrorKind) -> Self {
        Self {
            kind,
            path: Vec::new(),
        }
    }

    /// This error, inside the field `name`: `name` goes in front of the
    /// path. `Display` shows `name`, so pass only names from code, not keys
    /// from the value.
    #[must_use]
    pub fn in_field(mut self, name: impl Into<String>) -> Self {
        self.path.insert(0, PathSegment::Field(name.into()));
        self
    }

    /// This error, inside the array element at `index`: `index` goes in
    /// front of the path.
    #[must_use]
    pub fn at_index(mut self, index: usize) -> Self {
        self.path.insert(0, PathSegment::Index(index));
        self
    }

    /// What was wrong.
    #[must_use]
    pub const fn kind(&self) -> &ConvertErrorKind {
        &self.kind
    }

    /// The fields and array indexes from the converted value to the value
    /// that was wrong, outermost first. It is empty when the converted
    /// value itself was wrong. For a missing or an unknown field, its last
    /// segment is that field.
    #[must_use]
    pub fn path(&self) -> &[PathSegment] {
        &self.path
    }
}

impl fmt::Display for ConvertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // An unknown field's key came from the value, so show its parent.
        let shown = match self.kind {
            ConvertErrorKind::UnknownField { .. } => {
                self.path.split_last().map_or(&[][..], |(_, parent)| parent)
            }
            ConvertErrorKind::MissingField
            | ConvertErrorKind::WrongType { .. }
            | ConvertErrorKind::NotRepresentable { .. } => &self.path,
        };
        match shown.split_first() {
            None => f.write_str("top-level value")?,
            Some((first, rest)) => {
                write!(f, "`{first}")?;
                for segment in rest {
                    write!(f, ".{segment}")?;
                }
                f.write_str("`")?;
            }
        }
        write!(f, ": {}", self.kind)
    }
}

/// A leaf error: it has no source.
impl Error for ConvertError {}

/// What was wrong with a value that didn't convert.
///
/// New variants may be added in any release.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConvertErrorKind {
    /// A record's field has no entry in its object, and its type has no
    /// value for a missing field ([`FromValue::from_missing`]).
    MissingField,
    /// An object has an entry that isn't one of the record's fields.
    UnknownField {
        /// The entry's position in its object, from 0.
        entry: usize,
    },
    /// The value is of a type the Rust type doesn't convert from.
    WrongType {
        /// The type the Rust type converts from, as
        /// [`Value::type_name`] names it.
        expected: &'static str,
        /// The value's type, as [`Value::type_name`] names it.
        found: &'static str,
    },
    /// The value is a number that the Rust type can't hold exactly, such
    /// as `300` for a `u8`, or `2^53 + 1` for an `f64`.
    NotRepresentable {
        /// The Rust type, such as `"u8"`.
        target: &'static str,
    },
}

impl ConvertErrorKind {
    /// A [`WrongType`](Self::WrongType) error for `found`, where `expected`
    /// names the type the Rust type converts from.
    #[must_use]
    pub const fn wrong_type(expected: &'static str, found: &Value) -> Self {
        Self::WrongType {
            expected,
            found: found.type_name(),
        }
    }
}

impl fmt::Display for ConvertErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingField => f.write_str("missing field"),
            Self::UnknownField { entry } => write!(f, "unknown field at entry {entry}"),
            Self::WrongType { expected, found } => write!(f, "expected {expected}, found {found}"),
            Self::NotRepresentable { target } => {
                write!(f, "{target} can't hold the number exactly")
            }
        }
    }
}

/// One step of a [`ConvertError`]'s path.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PathSegment {
    /// An object's field, by its key.
    Field(String),
    /// An array's element, by its index from 0.
    Index(usize),
}

impl fmt::Display for PathSegment {
    /// The key, or the index in decimal.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Field(name) => f.write_str(name),
            Self::Index(index) => write!(f, "{index}"),
        }
    }
}

/// The `WrongType` error for a type that converts from `expected` alone.
fn wrong_type<T>(expected: &'static str, found: &Value) -> Result<T, ConvertError> {
    Err(ConvertError::new(ConvertErrorKind::wrong_type(
        expected, found,
    )))
}

impl ToValue for Value {
    fn to_value(&self) -> Value {
        self.clone()
    }
}

impl FromValue for Value {
    /// A copy of `value`, whatever its type.
    fn from_value(value: &Value) -> Result<Self, ConvertError> {
        Ok(value.clone())
    }
}

impl ToValue for Object {
    fn to_value(&self) -> Value {
        Value::Object(self.clone())
    }
}

impl FromValue for Object {
    fn from_value(value: &Value) -> Result<Self, ConvertError> {
        match value {
            Value::Object(object) => Ok(object.clone()),
            other => wrong_type("object", other),
        }
    }
}

impl ToValue for bool {
    fn to_value(&self) -> Value {
        Value::Bool(*self)
    }
}

impl FromValue for bool {
    fn from_value(value: &Value) -> Result<Self, ConvertError> {
        match value {
            Value::Bool(b) => Ok(*b),
            other => wrong_type("bool", other),
        }
    }
}

/// `ToValue` as `Int`, and `FromValue` from an `Int` in the type's range.
macro_rules! integer {
    ($($int:ty),+) => {
        $(
            impl ToValue for $int {
                fn to_value(&self) -> Value {
                    Value::Int(i64::from(*self))
                }
            }

            impl FromValue for $int {
                fn from_value(value: &Value) -> Result<Self, ConvertError> {
                    match value {
                        Value::Int(i) => <$int>::try_from(*i).map_err(|_| {
                            ConvertError::new(ConvertErrorKind::NotRepresentable {
                                target: stringify!($int),
                            })
                        }),
                        other => wrong_type("int", other),
                    }
                }
            }
        )+
    };
}

integer!(i8, i16, i32, i64, u8, u16, u32);

impl ToValue for f64 {
    fn to_value(&self) -> Value {
        Value::Float(*self)
    }
}

impl FromValue for f64 {
    /// A `Float` as it is, NaN and infinities included, or an `Int` that an
    /// `f64` holds exactly, such as `2` or `2^53`, but not `2^53 + 1`.
    fn from_value(value: &Value) -> Result<Self, ConvertError> {
        match *value {
            Value::Float(f) => Ok(f),
            Value::Int(i) => {
                // The nearest `f64`, which is `i` itself when one holds it.
                // `as` rounds; the exact comparison below catches that.
                let nearest = i as f64;
                match cmp_int_float(i, nearest) {
                    Ordering::Equal => Ok(nearest),
                    Ordering::Less | Ordering::Greater => {
                        Err(ConvertError::new(ConvertErrorKind::NotRepresentable {
                            target: "f64",
                        }))
                    }
                }
            }
            ref other => wrong_type("float", other),
        }
    }
}

impl ToValue for str {
    fn to_value(&self) -> Value {
        Value::String(self.to_owned())
    }
}

impl ToValue for String {
    fn to_value(&self) -> Value {
        Value::String(self.clone())
    }
}

impl FromValue for String {
    fn from_value(value: &Value) -> Result<Self, ConvertError> {
        match value {
            Value::String(s) => Ok(s.clone()),
            other => wrong_type("string", other),
        }
    }
}

impl ToValue for Timestamp {
    fn to_value(&self) -> Value {
        Value::Timestamp(*self)
    }
}

impl FromValue for Timestamp {
    fn from_value(value: &Value) -> Result<Self, ConvertError> {
        match value {
            Value::Timestamp(t) => Ok(*t),
            other => wrong_type("timestamp", other),
        }
    }
}

impl ToValue for Id {
    fn to_value(&self) -> Value {
        Value::Id(*self)
    }
}

impl FromValue for Id {
    fn from_value(value: &Value) -> Result<Self, ConvertError> {
        match value {
            Value::Id(id) => Ok(*id),
            other => wrong_type("id", other),
        }
    }
}

impl<T: ToValue> ToValue for [T] {
    fn to_value(&self) -> Value {
        Value::Array(self.iter().map(ToValue::to_value).collect())
    }
}

impl<T: ToValue> ToValue for Vec<T> {
    fn to_value(&self) -> Value {
        self.as_slice().to_value()
    }
}

impl<T: FromValue> FromValue for Vec<T> {
    /// Each element of an `Array`, in order. The first element that fails
    /// is the error, with its index in front of its path.
    fn from_value(value: &Value) -> Result<Self, ConvertError> {
        match value {
            Value::Array(elements) => elements
                .iter()
                .enumerate()
                .map(|(index, element)| T::from_value(element).map_err(|e| e.at_index(index)))
                .collect(),
            other => wrong_type("array", other),
        }
    }
}

impl<T: ToValue> ToValue for Option<T> {
    /// `None` is `Null`.
    fn to_value(&self) -> Value {
        self.as_ref().map_or(Value::Null, ToValue::to_value)
    }
}

impl<T: FromValue> FromValue for Option<T> {
    /// `Null` is `None`; any other value is `Some` of what `T` reads.
    fn from_value(value: &Value) -> Result<Self, ConvertError> {
        match value {
            Value::Null => Ok(None),
            other => T::from_value(other).map(Some),
        }
    }

    /// A missing field is `None`.
    fn from_missing() -> Option<Self> {
        Some(None)
    }
}

/// The key of a [`record!`] field: its name, without the `r#` of a raw
/// identifier.
#[doc(hidden)]
#[must_use]
pub fn __record_key(name: &'static str) -> &'static str {
    name.strip_prefix("r#").unwrap_or(name)
}

/// `fields`, named as `stringify!` writes them, as a record's object.
#[doc(hidden)]
#[must_use]
pub fn __record_to_value<const N: usize>(fields: [(&'static str, Value); N]) -> Value {
    let mut object = Object::with_capacity(N);
    for (name, value) in fields {
        // Rust rejects a struct with two fields of one name, `r#` or not,
        // so no insert replaces another.
        object.insert(__record_key(name), value);
    }
    Value::Object(object)
}

/// The object a record reads its fields from.
///
/// # Errors
///
/// `WrongType` when `value` isn't an object.
#[doc(hidden)]
pub fn __record_object(value: &Value) -> Result<&Object, ConvertError> {
    match value {
        Value::Object(object) => Ok(object),
        other => wrong_type("object", other),
    }
}

/// The record field `name`, as `stringify!` writes it, read from `object`.
///
/// # Errors
///
/// `MissingField` for a missing field of a type with no
/// [`FromValue::from_missing`], and any error of `T`'s, with the field in
/// front of its path.
#[doc(hidden)]
pub fn __record_field<T: FromValue>(
    object: &Object,
    name: &'static str,
) -> Result<T, ConvertError> {
    let key = __record_key(name);
    match object.get(key) {
        Some(value) => T::from_value(value).map_err(|e| e.in_field(key)),
        None => T::from_missing()
            .ok_or_else(|| ConvertError::new(ConvertErrorKind::MissingField).in_field(key)),
    }
}

/// Checks that every entry of `object` is one of the record's `fields`,
/// named as `stringify!` writes them.
///
/// # Errors
///
/// `UnknownField` for the first entry that isn't.
#[doc(hidden)]
pub fn __record_known(object: &Object, fields: &[&'static str]) -> Result<(), ConvertError> {
    match object
        .iter()
        .enumerate()
        .find(|(_, (key, _))| !fields.iter().any(|name| __record_key(name) == *key))
    {
        None => Ok(()),
        Some((entry, (key, _))) => {
            Err(ConvertError::new(ConvertErrorKind::UnknownField { entry }).in_field(key))
        }
    }
}

/// Declares a plain struct and implements [`ToValue`] and [`FromValue`]
/// for it.
///
/// The struct is written as Rust declares it, with attributes, doc
/// comments, and visibility on the struct and its fields. Each field's type
/// must implement both traits, which a struct declared with `record!`
/// does too, so records nest.
///
/// - [`ToValue`] writes an [`Object`] with one entry per field, in the
///   order the fields are declared. Each key is the field's name, without
///   the `r#` of a raw identifier such as `r#type`. A field of `None`
///   writes `null`.
/// - [`FromValue`] reads the fields in their declared order, then checks
///   that the object has no other entry. The first problem is the error:
///   a value that isn't an object is
///   [`WrongType`](ConvertErrorKind::WrongType); a missing field is
///   [`MissingField`](ConvertErrorKind::MissingField), unless its type is
///   an `Option`, which reads it as `None`; a field that doesn't convert
///   is that field's error, with the field's name in front of its path;
///   and an entry that names no field is
///   [`UnknownField`](ConvertErrorKind::UnknownField).
///
/// ```
/// use softshell_codec::convert::{ConvertErrorKind, FromValue, PathSegment, ToValue, record};
/// use softshell_codec::value::value;
///
/// record! {
///     /// A place a note links to.
///     #[derive(Clone, Debug, PartialEq)]
///     pub struct Link {
///         pub url: String,
///         pub r#type: Option<String>,
///     }
/// }
///
/// record! {
///     #[derive(Debug, PartialEq)]
///     pub struct Note {
///         pub title: String,
///         pub stars: u8,
///         pub links: Vec<Link>,
///     }
/// }
///
/// let note = Note::from_value(&value!({
///     "title": "Tide tables",
///     "stars": 4,
///     "links": [{ "url": "https://example.com/tides" }],
/// }))?;
/// assert_eq!(note.links[0].r#type, None);
/// assert!(note.to_value().identical(&value!({
///     "title": "Tide tables",
///     "stars": 4,
///     "links": [{ "url": "https://example.com/tides", "type": null }],
/// })));
///
/// let err = Note::from_value(&value!({
///     "title": "Tide tables",
///     "stars": 4,
///     "links": [{ "url": 1 }],
/// })).unwrap_err();
/// assert_eq!(*err.kind(), ConvertErrorKind::WrongType { expected: "string", found: "int" });
/// assert_eq!(err.to_string(), "`links.0.url`: expected string, found int");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// Limits:
///
/// - Only a struct with named fields: no tuple or unit structs, enums,
///   generics, or `where` clauses, and one struct per `record!`.
/// - A key is always its field's name; there is no way to rename one.
/// - Reading a record looks each field up by scanning its object, so it
///   takes time proportional to the number of fields times the number of
///   entries, as [`Object::get`] does.
#[doc(hidden)]
#[macro_export]
macro_rules! __record {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident {
            $(
                $(#[$field_meta:meta])*
                $field_vis:vis $field:ident : $ty:ty
            ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        $vis struct $name {
            $(
                $(#[$field_meta])*
                $field_vis $field: $ty,
            )*
        }

        impl $crate::convert::ToValue for $name {
            fn to_value(&self) -> $crate::value::Value {
                $crate::convert::__record_to_value([
                    $((
                        ::core::stringify!($field),
                        $crate::convert::ToValue::to_value(&self.$field),
                    ),)*
                ])
            }
        }

        impl $crate::convert::FromValue for $name {
            fn from_value(
                value: &$crate::value::Value,
            ) -> ::core::result::Result<Self, $crate::convert::ConvertError> {
                let object = $crate::convert::__record_object(value)?;
                let record = Self {
                    $(
                        $field: $crate::convert::__record_field(
                            object,
                            ::core::stringify!($field),
                        )?,
                    )*
                };
                $crate::convert::__record_known(object, &[$(::core::stringify!($field)),*])?;
                ::core::result::Result::Ok(record)
            }
        }
    };
}

#[cfg(test)]
mod tests;
