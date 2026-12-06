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

//! `IDENTITY`: the file that holds a database's 128-bit ID (format version
//! 1).
//!
//! Every WAL segment's and manifest's header repeats the ID, so a file
//! copied in from another database is caught at open. The file is 28
//! bytes:
//!
//! ```text
//! magic "SIDN" (4 bytes), format version u32 LE (1),
//! database ID (16 bytes, big-endian),
//! masked CRC-32C of the 24 bytes before it, u32 LE
//! ```
//!
//! It is written once, when the database is created, and never changes.

use std::path::Path;

use softshell_core::bytes::ByteReader;
use softshell_core::crc32c::{crc32c, mask};
use softshell_core::id::Id;
use softshell_platform::vfs::Vfs;

use super::{corruption, read_small, write_durably};
use crate::error::{CorruptionDetail, Format, StorageError};

/// The file's name in the database directory.
pub const IDENTITY_FILE: &str = "IDENTITY";

/// The magic bytes that start the file.
pub const IDENTITY_MAGIC: [u8; 4] = *b"SIDN";

/// The format version this build writes, and the only one it reads.
pub const IDENTITY_VERSION: u32 = 1;

/// The file's size in version 1.
pub const IDENTITY_BYTES: usize = 28;

/// The most bytes a reader reads, so a later version's longer file still
/// reports its version, and a huge file costs nothing.
const MAX_READ_BYTES: usize = 64;

/// The bytes the checksum covers: the magic, the version, and the ID.
fn body(database: Id) -> [u8; 24] {
    let mut body = [0; 24];
    let fields = IDENTITY_MAGIC
        .into_iter()
        .chain(IDENTITY_VERSION.to_le_bytes())
        .chain(database.to_bytes());
    for (slot, byte) in body.iter_mut().zip(fields) {
        *slot = byte;
    }
    body
}

/// The `IDENTITY` file of the database `database`.
///
/// ```
/// use softshell_core::id::Id;
/// use softshell_storage::manifest::{decode_identity, encode_identity};
///
/// let id = Id::from_u128(0x5EA);
/// let bytes = encode_identity(id);
/// assert_eq!(&bytes[..4], b"SIDN");
/// assert_eq!(decode_identity(&bytes), Ok(id));
/// ```
#[must_use]
pub fn encode_identity(database: Id) -> [u8; IDENTITY_BYTES] {
    let body = body(database);
    let checksum = mask(crc32c(&body));
    let mut file = [0; IDENTITY_BYTES];
    for (slot, byte) in file
        .iter_mut()
        .zip(body.into_iter().chain(checksum.to_le_bytes()))
    {
        *slot = byte;
    }
    file
}

/// The database ID that the `IDENTITY` file `bytes` holds. The magic and
/// the version are checked first, so a file of a later version, which may
/// be longer, reports its version.
///
/// # Errors
///
/// - [`CorruptionDetail::BadMagic`] when the file doesn't start with
///   [`IDENTITY_MAGIC`].
/// - [`CorruptionDetail::UnsupportedVersion`] when the version isn't
///   [`IDENTITY_VERSION`].
/// - [`CorruptionDetail::MalformedFile`] when the file is shorter or
///   longer than [`IDENTITY_BYTES`].
/// - [`CorruptionDetail::BadChecksum`] when the checksum doesn't match.
pub fn decode_identity(bytes: &[u8]) -> Result<Id, CorruptionDetail> {
    let mut r = ByteReader::new(bytes);
    let magic: [u8; 4] = r.read_array().map_err(CorruptionDetail::MalformedFile)?;
    if magic != IDENTITY_MAGIC {
        return Err(CorruptionDetail::BadMagic {
            format: Format::Identity,
        });
    }
    let version = r.read_u32_le().map_err(CorruptionDetail::MalformedFile)?;
    if version != IDENTITY_VERSION {
        return Err(CorruptionDetail::UnsupportedVersion {
            format: Format::Identity,
            found: version,
        });
    }
    let database = Id::from_bytes(r.read_array().map_err(CorruptionDetail::MalformedFile)?);
    let stored = r.read_u32_le().map_err(CorruptionDetail::MalformedFile)?;
    r.finish().map_err(CorruptionDetail::MalformedFile)?;
    if stored != mask(crc32c(&body(database))) {
        return Err(CorruptionDetail::BadChecksum);
    }
    Ok(database)
}

/// Writes `IDENTITY` in `dir` for the database `database`, so it is whole
/// or absent after any crash: to `tmp/IDENTITY`, synced, then renamed into
/// place with [`Vfs::rename_durable`].
///
/// # Errors
///
/// [`StorageError::Io`] when `tmp/` can't be made, `tmp/IDENTITY` already
/// exists or can't be written or synced, or the rename fails.
pub fn write_identity(vfs: &dyn Vfs, dir: &Path, database: Id) -> Result<(), StorageError> {
    write_durably(vfs, dir, IDENTITY_FILE, &encode_identity(database))
}

/// The database ID that `IDENTITY` in `dir` holds. It reads at most 64
/// bytes, whatever the file's size.
///
/// # Errors
///
/// - [`StorageError::Corruption`] at offset 0, with
///   [`CorruptionDetail::MissingFile`] when `IDENTITY` is missing, or the
///   error of [`decode_identity`].
/// - [`StorageError::Io`] when it can't be read.
pub fn read_identity(vfs: &dyn Vfs, dir: &Path) -> Result<Id, StorageError> {
    let path = dir.join(IDENTITY_FILE);
    let bytes = read_small(vfs, &path, MAX_READ_BYTES)?;
    decode_identity(&bytes).map_err(|detail| corruption(&path, 0, detail))
}
