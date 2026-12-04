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

//! `softshell-core` is the foundation that every other softshellDB crate builds on. It reads
//! untrusted bytes without panicking, encodes and decodes variable-length integers (varints),
//! holds the limits that every decoder obeys, and computes checksums, hashes, and seeded random
//! numbers that are identical on every target.
//!
//! It depends only on the standard library and contains no `unsafe` code. Applications aren't
//! meant to use it directly: the `softshelldb` crate will build on it and re-export what callers
//! need. Its design is in [`docs/subsystems/core.md`]. Roadmap task M0.4 will add IDs, time,
//! logging, metrics, a command-line parser, and a property-test harness.
//!
//! [`docs/subsystems/core.md`]: https://github.com/jabbott-iii/softshellDB/blob/main/docs/subsystems/core.md
//!
//! # The parts
//!
//! - Reading and writing bytes: [`bytes::ByteReader`], a cursor whose every read is checked,
//!   and [`bytes::ByteWriter`], its counterpart for encoders.
//! - Varints: the [`varint`] module reads and writes canonical LEB128 and zigzag integers, and
//!   checks a declared size against a limit and the remaining input.
//! - Limits: [`limits::Limits`], the sizes, depths, and counts that every decoder and query
//!   checks.
//! - Checksums: [`crc32c::crc32c`] and [`crc32c::extend`] compute CRC-32C, and
//!   [`crc32c::mask`] and [`crc32c::unmask`] convert a checksum to and from the form stored on
//!   disk.
//! - Hashes: [`hash::fnv1a64`], whose output never changes, and [`hash::FastHashMap`] and
//!   [`hash::FastHashSet`], deterministic in-memory maps for keys the engine chooses.
//! - Random numbers: [`rng::Pcg32`], a seeded generator that gives the same sequence on every
//!   target, for tests and sampling. It never produces secrets.
//! - Errors: [`error::CoreError`] for failed reads, [`error::ErrorContext`] and
//!   [`error::Context`] to say what was being done, and [`error::Chain`] to print an error with
//!   its causes.
//!
//! # Example
//!
//! Decoding a length-prefixed string under the default limits:
//!
//! ```
//! use softshell_core::bytes::{ByteReader, ByteWriter};
//! use softshell_core::error::CoreError;
//! use softshell_core::limits::Limits;
//! use softshell_core::varint;
//!
//! let mut w = ByteWriter::new();
//! varint::write_len(&mut w, 5);
//! w.write_bytes(b"hello");
//! let bytes = w.into_vec();
//!
//! let limits = Limits::default();
//! let mut r = ByteReader::new(&bytes);
//! let len = varint::read_len(&mut r, limits.max_string_bytes)?;
//! assert_eq!(r.read_bytes(len)?, b"hello");
//! r.finish()?;
//!
//! // Truncated input is an error that names the offset, never a panic.
//! let mut r = ByteReader::new(&[0x05, b'h', b'i']);
//! assert_eq!(
//!     varint::read_len(&mut r, limits.max_string_bytes),
//!     Err(CoreError::UnexpectedEnd { offset: 1, needed: 5, available: 2 }),
//! );
//! # Ok::<(), CoreError>(())
//! ```
//!
//! # Using it safely
//!
//! - No [`bytes::ByteReader`] method and no `read_*` function in [`varint`] panics or
//!   allocates, whatever the input, and a read that fails leaves the reader where it was.
//! - Every error names an absolute byte offset, counted from the start of the outermost input,
//!   even from a reader split off a larger one.
//! - Check every size read from the input before it sizes an allocation: read it with
//!   [`varint::read_len`], [`varint::read_count`], or [`varint::read_at_most`], or check a
//!   fixed-width count with [`bytes::ByteReader::check_count`].
//! - [`limits::Limits`] may gain fields in any release, so start from [`Limits::default`] and
//!   change the fields you need.
//! - [`hash::FastHasher`] is predictable, so someone who chooses many keys can make them
//!   collide. Key a map by values a caller controls in bulk with the standard library's
//!   randomly seeded `HashMap`, or a `BTreeMap`.
//!
//! [`Limits::default`]: limits::Limits::default

pub mod bytes;
pub mod crc32c;
pub mod error;
pub mod hash;
pub mod limits;
pub mod rng;
pub mod varint;
