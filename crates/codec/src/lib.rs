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

#![forbid(unsafe_code)]

//! `softshell-codec` holds the byte and text formats that softshellDB reads and writes. Today
//! that is the [`Value`](value::Value) model, JSON, JSONC, SDOC (the binary encoding of stored
//! documents), keycode (keys whose byte order is their value order), SLZ (the block compression
//! of SST files), record framing (the checksummed fragments of the write-ahead log and the
//! manifest), and conversions between Rust types and `Value`. It does no I/O: every function
//! works on strings and byte slices.
//!
//! It depends only on `softshell-core` and the standard library, and contains no `unsafe` code.
//! Applications aren't meant to use it directly: the `softshelldb` crate will build on it and
//! re-export what callers need. Its design is in [`docs/subsystems/codec.md`].
//!
//! [`docs/subsystems/codec.md`]: https://github.com/jabbott-iii/softshellDB/blob/main/docs/subsystems/codec.md
//!
//! # The parts
//!
//! - Values: [`value::Value`], the one value type that documents, graph properties, and query
//!   documents carry, with a total order across types; [`value::Object`], its insertion-ordered
//!   map with no repeated key; and the [`value::value!`] macro, which builds a `Value` with
//!   JSON-like syntax.
//! - JSON: [`json::parse`] reads RFC 8259 JSON, with extended JSON for IDs, timestamps, bytes,
//!   and non-finite floats, and [`json::to_string_compact`] and [`json::to_string_pretty`] write
//!   it, one text per value. [`json::JsonError`] says what was wrong and where.
//! - JSONC: [`jsonc::parse`] reads the same text with comments and trailing commas.
//! - SDOC: [`sdoc::encode`] writes a `Value` as a versioned binary document, with one encoding
//!   per value, and [`sdoc::decode`] reads it back. [`sdoc::field`] finds one top-level field
//!   without decoding the others, and [`sdoc::decode_value`] decodes it. [`sdoc::SdocError`]
//!   says what was wrong and at which byte.
//! - Keycode: [`keycode::encode`] writes a tuple of [`keycode::KeyPart`]s, each a value that sorts
//!   in [`keycode::Order::Asc`] or [`keycode::Order::Desc`], so that comparing the bytes compares
//!   the tuples. [`keycode::decode`] reads each value and its order back.
//!   [`keycode::KeycodeError`] says what was wrong and at which byte.
//! - SLZ: [`slz::compress`] writes bytes as a compressed stream, and [`slz::decompress`] reads
//!   one back, checking its declared length against the limit before it allocates.
//!   [`slz::SlzError`] says what was wrong and at which byte.
//! - Record framing: [`framing::Writer`] frames records into the bytes of a log file, in
//!   checksummed fragments within 32 KiB blocks, and [`framing::Reader`] reads them back in
//!   order. [`framing::FramingError`] says where it stopped, and whether the damage there is a
//!   torn tail, which a crash leaves at the end of the newest file, or corruption.
//! - Base64: [`base64::encode`] and [`base64::decode`], the strict padded form that extended
//!   JSON uses for bytes.
//! - Typed conversions: [`convert::ToValue`] and [`convert::FromValue`] convert Rust types to and
//!   from `Value`, and [`convert::record!`] implements both for a plain struct, as an object with
//!   one entry per field. [`convert::ConvertError`] says what didn't convert, and the path of
//!   fields and array indexes that leads to it.
//!
//! # Example
//!
//! Reading a document with an ID in it, writing it back, and storing it as SDOC:
//!
//! ```
//! use softshell_codec::{json, sdoc};
//! use softshell_codec::value::{Value, value};
//! use softshell_core::id::Id;
//! use softshell_core::limits::Limits;
//!
//! let text = r#"{"_id": {"$id": "01ARZ3NDEKTSV4RRFFQ69G5FAV"}, "tags": ["ocean"], "depth": 2.5}"#;
//! let doc = json::parse(text, Limits::default())?;
//!
//! let id: Id = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse()?;
//! let expected = value!({ "_id": id, "tags": ["ocean"], "depth": 2.5 });
//! assert!(doc.identical(&expected));
//! assert_eq!(
//!     json::to_string_compact(&doc),
//!     r#"{"_id":{"$id":"01ARZ3NDEKTSV4RRFFQ69G5FAV"},"tags":["ocean"],"depth":2.5}"#,
//! );
//!
//! // SDOC is the form a document is stored in: one encoding per value.
//! let stored = sdoc::encode(&doc);
//! assert!(sdoc::decode(&stored, Limits::default())?.identical(&doc));
//!
//! // Hostile text is an error with a position, never a panic.
//! let err = json::parse("[1, 2", Limits::default()).unwrap_err();
//! assert_eq!((err.line(), err.column()), (1, 6));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Using it safely
//!
//! - [`json::parse`], [`jsonc::parse`], the SDOC readers, [`keycode::decode`], and
//!   [`slz::decompress`] check every size against the [`Limits`](softshell_core::limits::Limits)
//!   they are given before allocating, and never panic on any input. [`framing::Reader`] takes
//!   no `Limits`: it allocates no more than the payloads it has read, up to
//!   [`framing::MAX_RECORD_BYTES`] for one record, and never panics either. A value takes more
//!   memory than its text, its SDOC bytes, or its key, and a few bytes of SLZ can decompress to
//!   `max_decompressed_bytes`. The parsers, the SDOC and keycode encoders and decoders, and every
//!   operation that walks a value recurse once per level of nesting, so keep `max_depth` at its
//!   default of 64 unless the thread's stack is known to be large enough.
//! - [`keycode::decode`] returns an integral number that fits an `i64` as `Int` and any other as
//!   `Float`, whichever variant was encoded, because equal numbers share one key.
//! - `==`, `Ord`, and `Hash` on [`value::Value`] follow the value order, not the variant:
//!   `Int(5) == Float(5.0)`, and every NaN equals every other. Compare with
//!   [`value::Value::identical`] to tell variants and signed zeros apart.
//! - [`convert::FromValue`] reads only the variant a type writes, so an `i64` doesn't read
//!   `Float(5.0)`. An `f64` also reads an `Int` it holds exactly, and an `Option` reads `null` and
//!   a missing record field as `None`. A record rejects any entry that isn't one of its fields.
//! - [`json::JsonError`]'s `Display` shows at most one escaped character of the text and never
//!   a key, [`sdoc::SdocError`]'s and [`keycode::KeycodeError`]'s show no byte of the input but a
//!   tag, [`slz::SlzError`]'s shows no byte of the input, and [`framing::FramingError`]'s shows no
//!   byte of a payload, only an offset and a header's length or type, so all five are safe to
//!   log. [`convert::ConvertError`]'s shows its path, whose fields are a record's own field names,
//!   and shows an unknown field by its position, not its key, so it is safe to log too.

pub mod base64;
pub mod convert;
pub mod framing;
pub mod json;
pub mod jsonc;
pub mod keycode;
pub mod sdoc;
pub mod slz;
pub mod value;

mod macros;
#[cfg(test)]
mod test_values;

// The README's examples are compiled as doc tests too.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
