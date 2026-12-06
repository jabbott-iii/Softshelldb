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

//! `CURRENT`: the file that names the live manifest (format version 1).
//!
//! It holds three lines of ASCII text, each ended by `\n`:
//!
//! ```text
//! softshell CURRENT 1
//! MANIFEST-000002
//! crc32c=1a2b3c4d
//! ```
//!
//! The first line names the format and its version, the second the live
//! manifest's file name, and the third the CRC-32C (unmasked) of the first
//! two lines, `\n`s included, in eight lowercase hexadecimal digits. The
//! file is at most [`MAX_CURRENT_BYTES`] long. A reader checks the first
//! line before anything else, so a file of a later version reports its
//! version whatever else changed.

use std::error::Error;
use std::fmt;
use std::path::Path;

use softshell_core::crc32c::crc32c;
use softshell_platform::vfs::Vfs;

use super::{corruption, manifest_name, parse_manifest_name, read_small, write_durably};
use crate::error::{CorruptionDetail, StorageError};

/// The file's name in the database directory.
pub const CURRENT_FILE: &str = "CURRENT";

/// The format version this build writes, and the only one it reads.
pub const CURRENT_VERSION: u32 = 1;

/// The longest `CURRENT` file a reader accepts. Version 1 files are at
/// most 66 bytes.
pub const MAX_CURRENT_BYTES: usize = 128;

/// What the first line says before the version.
const FIRST_LINE: &str = "softshell CURRENT ";

/// What the third line says before the checksum.
const CHECKSUM_LINE: &str = "crc32c=";

/// What is wrong with a `CURRENT` file. New variants may be added in any
/// release.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CurrentError {
    /// The first line isn't `softshell CURRENT`, a space, and a version
    /// number in decimal with no leading zero, ended by `\n`.
    FirstLine,
    /// The version isn't [`CURRENT_VERSION`]: a later build wrote the file.
    UnsupportedVersion {
        /// The version the first line gives.
        found: u32,
    },
    /// The file is longer than [`MAX_CURRENT_BYTES`], or isn't exactly
    /// three lines, each ended by `\n`.
    Layout,
    /// The third line isn't `crc32c=` and eight lowercase hexadecimal
    /// digits.
    ChecksumLine,
    /// The stored checksum doesn't match the first two lines.
    ChecksumMismatch {
        /// The checksum the third line gives.
        stored: u32,
        /// The checksum of the first two lines.
        computed: u32,
    },
    /// The second line isn't a manifest's file name, as
    /// [`manifest_name`] writes it.
    ManifestName,
}

impl fmt::Display for CurrentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FirstLine => {
                f.write_str("the first line isn't `softshell CURRENT` and a version number")
            }
            Self::UnsupportedVersion { found } => write!(
                f,
                "the file is CURRENT format version {found}; this build reads version {CURRENT_VERSION}"
            ),
            Self::Layout => write!(
                f,
                "the file isn't three lines of at most {MAX_CURRENT_BYTES} bytes in all"
            ),
            Self::ChecksumLine => {
                f.write_str("the third line isn't `crc32c=` and eight lowercase hexadecimal digits")
            }
            Self::ChecksumMismatch { stored, computed } => write!(
                f,
                "the stored checksum {stored:08x} doesn't match {computed:08x}, the checksum of the first two lines"
            ),
            Self::ManifestName => f.write_str("the second line isn't a manifest's file name"),
        }
    }
}

impl Error for CurrentError {}

/// The `CURRENT` file that names manifest `number`.
///
/// ```
/// use softshell_storage::manifest::{decode_current, encode_current};
///
/// let bytes = encode_current(2);
/// assert!(bytes.starts_with(b"softshell CURRENT 1\nMANIFEST-000002\ncrc32c="));
/// assert_eq!(decode_current(&bytes), Ok(2));
/// ```
#[must_use]
pub fn encode_current(number: u64) -> Vec<u8> {
    let body = format!("{FIRST_LINE}{CURRENT_VERSION}\n{}\n", manifest_name(number));
    let checksum = crc32c(body.as_bytes());
    format!("{body}{CHECKSUM_LINE}{checksum:08x}\n").into_bytes()
}

/// The number of the manifest that the `CURRENT` file `bytes` names.
///
/// # Errors
///
/// The first [`CurrentError`] found, checked in this order: the first
/// line, its version, the file's size, its three lines, the third line's
/// form, the checksum, and the manifest's name.
pub fn decode_current(bytes: &[u8]) -> Result<u64, CurrentError> {
    let (first, rest) = split_line(bytes).ok_or(CurrentError::FirstLine)?;
    let version = first
        .strip_prefix(FIRST_LINE.as_bytes())
        .and_then(parse_version)
        .ok_or(CurrentError::FirstLine)?;
    if version != CURRENT_VERSION {
        return Err(CurrentError::UnsupportedVersion { found: version });
    }
    if bytes.len() > MAX_CURRENT_BYTES {
        return Err(CurrentError::Layout);
    }
    let (name, rest) = split_line(rest).ok_or(CurrentError::Layout)?;
    let (checksum_line, rest) = split_line(rest).ok_or(CurrentError::Layout)?;
    if !rest.is_empty() {
        return Err(CurrentError::Layout);
    }
    let stored = checksum_line
        .strip_prefix(CHECKSUM_LINE.as_bytes())
        .and_then(parse_checksum)
        .ok_or(CurrentError::ChecksumLine)?;
    // The first two lines and their `\n`s: everything before the third.
    let body_len = bytes
        .len()
        .saturating_sub(checksum_line.len().saturating_add(1));
    let computed = crc32c(bytes.get(..body_len).unwrap_or_default());
    if stored != computed {
        return Err(CurrentError::ChecksumMismatch { stored, computed });
    }
    std::str::from_utf8(name)
        .ok()
        .and_then(parse_manifest_name)
        .ok_or(CurrentError::ManifestName)
}

/// The line at the start of `bytes`, without its `\n`, and the bytes after
/// the `\n`; or `None` when `bytes` holds no `\n`.
fn split_line(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let end = bytes.iter().position(|&b| b == b'\n')?;
    let line = bytes.get(..end)?;
    let rest = bytes.get(end.checked_add(1)?..)?;
    Some((line, rest))
}

/// A version in decimal with no leading zero, or `None`.
fn parse_version(digits: &[u8]) -> Option<u32> {
    let text = std::str::from_utf8(digits).ok()?;
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let version: u32 = text.parse().ok()?;
    (version.to_string() == text).then_some(version)
}

/// Eight lowercase hexadecimal digits, or `None`.
fn parse_checksum(digits: &[u8]) -> Option<u32> {
    if digits.len() != 8
        || !digits
            .iter()
            .all(|&b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    u32::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
}

/// Points `CURRENT` in `dir` at manifest `number`, so that after any crash
/// it names either this manifest or the one it named before: writes
/// `tmp/CURRENT`, syncs it, and renames it over `CURRENT` with
/// [`Vfs::rename_durable`].
///
/// # Errors
///
/// [`StorageError::Io`] when `tmp/` can't be made, `tmp/CURRENT` already
/// exists or can't be written or synced, or the rename fails. `CURRENT`
/// may then name either manifest: stop writing (ADR-0011).
pub fn write_current(vfs: &dyn Vfs, dir: &Path, number: u64) -> Result<(), StorageError> {
    write_durably(vfs, dir, CURRENT_FILE, &encode_current(number))
}

/// The number of the manifest that `CURRENT` in `dir` names. It reads at
/// most [`MAX_CURRENT_BYTES`] + 1 bytes, whatever the file's size.
///
/// # Errors
///
/// - [`StorageError::Corruption`] with [`CorruptionDetail::MissingFile`]
///   when `CURRENT` is missing, and with [`CorruptionDetail::Current`],
///   at offset 0, when [`decode_current`] rejects it.
/// - [`StorageError::Io`] when it can't be read.
pub fn read_current(vfs: &dyn Vfs, dir: &Path) -> Result<u64, StorageError> {
    let path = dir.join(CURRENT_FILE);
    let bytes = read_small(vfs, &path, MAX_CURRENT_BYTES.saturating_add(1))?;
    decode_current(&bytes).map_err(|err| corruption(&path, 0, CorruptionDetail::Current(err)))
}
