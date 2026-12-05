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

//! The framing reader. Every read is a checked `get`, so no file can index
//! out of bounds, and a header's length is checked against its block and
//! the file before its payload is read. Each step moves forward by a whole
//! fragment or a block's padding, so a read ends after at most one step
//! for every byte of the file. A record of several fragments grows only
//! by the payloads it has read, and stops at [`MAX_RECORD_BYTES`].

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

use std::borrow::Cow;

use super::{
    BLOCK_BYTES, Damage, FIRST, FULL, FilePosition, FramingError, FramingErrorKind, HEADER_BYTES,
    LAST, MAX_RECORD_BYTES, MIDDLE, Reader, checksum,
};

/// A fragment whose header fits its block and whose checksum matches.
struct Fragment<'a> {
    kind: u8,
    payload: &'a [u8],
    /// The file offset just past the payload.
    end: usize,
    /// Whether the fragment ends where its block does.
    fills: bool,
}

/// The next record of `reader`'s file, `None` at a clean end, or the first
/// damage found. Moves the reader's offset past a record it returns.
pub(super) fn next_record<'a>(
    reader: &mut Reader<'a>,
) -> Result<Option<Cow<'a, [u8]>>, FramingError> {
    let file = reader.file;
    let mut at = reader.offset;
    // The payloads of the unfinished record's fragments so far.
    let mut unfinished: Option<Vec<u8>> = None;
    loop {
        if at == file.len() {
            return match unfinished {
                None => Ok(None),
                Some(_) => Err(error(reader, at, Damage::CutOff)),
            };
        }
        let room = room_at(at);
        if room < HEADER_BYTES {
            // A FIRST or MIDDLE fragment fills its block, so padding only
            // ever follows a whole record.
            let end = at.saturating_add(room);
            let padding = file.get(at..end.min(file.len())).unwrap_or_default();
            if padding.iter().any(|&byte| byte != 0) {
                return Err(error(reader, at, Damage::NonZeroPadding));
            }
            if end > file.len() {
                return Err(error(reader, at, Damage::CutOff));
            }
            at = end;
            // The writer writes padding with the fragment after it, so a
            // file that ends here was cut where that fragment was due.
            if at == file.len() {
                return Err(error(reader, at, Damage::CutOff));
            }
            continue;
        }
        let Fragment {
            kind,
            payload,
            end,
            fills,
        } = fragment(file, at, room).map_err(|damage| error(reader, at, damage))?;
        let fail = |damage| Err(error(reader, at, damage));
        unfinished = match (kind, unfinished) {
            (FULL, None) => {
                reader.offset = end;
                return Ok(Some(Cow::Borrowed(payload)));
            }
            (FIRST, None) => {
                if !fills {
                    return fail(Damage::ShortFragment);
                }
                Some(payload.to_vec())
            }
            (MIDDLE, Some(mut record)) => {
                if !fills {
                    return fail(Damage::ShortFragment);
                }
                extend(&mut record, payload).map_err(|damage| error(reader, at, damage))?;
                Some(record)
            }
            (LAST, Some(mut record)) => {
                if payload.is_empty() {
                    return fail(Damage::EmptyLast);
                }
                extend(&mut record, payload).map_err(|damage| error(reader, at, damage))?;
                reader.offset = end;
                return Ok(Some(Cow::Owned(record)));
            }
            (FULL | FIRST, Some(_)) | (MIDDLE | LAST, None) => {
                return fail(Damage::OutOfOrder { found: kind });
            }
            (found, _) => return fail(Damage::UnknownType { found }),
        };
        at = end;
    }
}

/// The bytes left in the block that holds offset `at`, from `at` on.
const fn room_at(at: usize) -> usize {
    BLOCK_BYTES.saturating_sub(at % BLOCK_BYTES)
}

/// The fragment at `at`, which has `room` bytes left in its block, at
/// least a header's worth: its header must fit the block, and the file
/// must hold its payload, whose checksum must match.
fn fragment(file: &[u8], at: usize, room: usize) -> Result<Fragment<'_>, Damage> {
    let header_end = at.saturating_add(HEADER_BYTES);
    let Some(&[c0, c1, c2, c3, l0, l1, kind]) = file.get(at..header_end) else {
        return Err(Damage::CutOff);
    };
    let stored = u32::from_le_bytes([c0, c1, c2, c3]);
    let length = u16::from_le_bytes([l0, l1]);
    let size = HEADER_BYTES.saturating_add(usize::from(length));
    if size > room {
        return Err(Damage::PastBlock { length });
    }
    let end = at.saturating_add(size);
    let payload = file.get(header_end..end).ok_or(Damage::CutOff)?;
    if checksum(kind, payload) != stored {
        return Err(Damage::BadChecksum);
    }
    Ok(Fragment {
        kind,
        payload,
        end,
        fills: size == room,
    })
}

/// Appends a fragment's payload to the record it continues, unless that
/// would make the record longer than [`MAX_RECORD_BYTES`].
fn extend(record: &mut Vec<u8>, payload: &[u8]) -> Result<(), Damage> {
    let found = record.len().saturating_add(payload.len());
    if found > MAX_RECORD_BYTES {
        return Err(Damage::TooLarge { found });
    }
    record.extend_from_slice(payload);
    Ok(())
}

/// `damage` found at offset `at` of `reader`'s file, as a torn tail if a
/// cut-short write leaves damage of its kind and it is in the last block
/// of the last file, and as corruption otherwise.
fn error(reader: &Reader<'_>, at: usize, damage: Damage) -> FramingError {
    let last = reader.file.len().saturating_sub(1);
    let last_block = last.saturating_sub(last % BLOCK_BYTES);
    let torn = reader.position == FilePosition::Last && tears(&damage) && at >= last_block;
    FramingError {
        kind: if torn {
            FramingErrorKind::TornTail(damage)
        } else {
            FramingErrorKind::Corruption(damage)
        },
        offset: u64::try_from(at).unwrap_or(u64::MAX),
    }
}

/// Whether a write cut short by a crash can leave `damage`. A cut-short
/// write leaves a file that ends early, or, on a disk that tears a sector,
/// bytes that don't match their checksum; it can't leave a fragment whose
/// checksum matches but that the writer wouldn't write.
const fn tears(damage: &Damage) -> bool {
    match damage {
        Damage::CutOff
        | Damage::BadChecksum
        | Damage::PastBlock { .. }
        | Damage::NonZeroPadding => true,
        Damage::UnknownType { .. }
        | Damage::OutOfOrder { .. }
        | Damage::ShortFragment
        | Damage::EmptyLast
        | Damage::TooLarge { .. } => false,
    }
}
