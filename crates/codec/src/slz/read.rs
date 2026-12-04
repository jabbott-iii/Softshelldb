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

//! The SLZ decoder. Every read goes through a [`ByteReader`], so no input
//! can index out of bounds. The declared length is checked against its
//! limit before anything is reserved, and every length and offset against
//! the output before anything is copied, so the output never grows past
//! the declared length. Each sequence but the last produces at least four
//! bytes, so a stream ends after at most a quarter of its declared length
//! in sequences, plus one.

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

use softshell_core::bytes::ByteReader;
use softshell_core::error::{Context, CoreError};
use softshell_core::limits::Limits;
use softshell_core::varint;

use super::{MIN_MATCH, MORE, SlzError, SlzErrorKind};

/// The most output bytes reserved before any sequence decodes: 64 KiB.
/// A declared length is checked against the limit, but any length up to
/// it takes only a few bytes to declare, so reserving all of it would let
/// a corrupt stream reserve the whole limit. Past this, the output grows
/// as sequences produce it.
const MAX_RESERVED: usize = 64 * 1024;

pub(super) fn decompress(input: &[u8], limits: Limits) -> Result<Vec<u8>, SlzError> {
    let mut r = ByteReader::new(input);
    let max = limits.max_decompressed_bytes;
    let len = varint::read_at_most(&mut r, max).map_err(|e| match e {
        CoreError::LimitExceeded { offset, found, .. } => {
            SlzError::new(offset, SlzErrorKind::TooLarge { max, found })
        }
        e => malformed(e, "reading the decompressed length"),
    })?;
    let mut out = Vec::with_capacity(len.min(MAX_RESERVED));
    loop {
        let at = r.offset();
        let token = r.read_u8().map_err(|e| malformed(e, "reading a token"))?;
        let literals = length(&mut r, token >> 4, 0, "reading a literal length")?;
        let remaining = len.saturating_sub(out.len());
        let literals = within(literals, remaining).ok_or_else(|| {
            SlzError::new(
                at,
                SlzErrorKind::LiteralsPastEnd {
                    found: literals,
                    remaining,
                },
            )
        })?;
        let bytes = r
            .read_bytes(literals)
            .map_err(|e| malformed(e, "reading literals"))?;
        out.extend_from_slice(bytes);
        if out.len() == len {
            if token & 0x0F != 0 {
                return Err(SlzError::new(at, SlzErrorKind::MatchInLastSequence));
            }
            r.finish().map_err(|e| {
                malformed(e, "checking that the stream ends after its last sequence")
            })?;
            return Ok(out);
        }
        let offset_at = r.offset();
        let offset = r
            .read_u16_le()
            .map_err(|e| malformed(e, "reading a match offset"))?;
        let produced = out.len();
        if offset == 0 || usize::from(offset) > produced {
            return Err(SlzError::new(
                offset_at,
                SlzErrorKind::OffsetOutOfRange { offset, produced },
            ));
        }
        let found = length(&mut r, token & 0x0F, MIN_MATCH, "reading a match length")?;
        let remaining = len.saturating_sub(produced);
        let match_len = within(found, remaining)
            .ok_or_else(|| SlzError::new(at, SlzErrorKind::MatchPastEnd { found, remaining }))?;
        copy_match(&mut out, usize::from(offset), match_len);
    }
}

/// A literal or match length: `base` plus a token's 4-bit `field`, and
/// plus the varint after it when the field is 15. Saturates at
/// `u64::MAX`, which is past any output.
fn length(
    r: &mut ByteReader<'_>,
    field: u8,
    base: usize,
    doing: &'static str,
) -> Result<u64, SlzError> {
    let short = u64::try_from(base)
        .unwrap_or(u64::MAX)
        .saturating_add(field.into());
    if field < MORE {
        return Ok(short);
    }
    let more = varint::read_u64(r).map_err(|e| malformed(e, doing))?;
    Ok(short.saturating_add(more))
}

/// `found` as a `usize`, if it is at most `remaining`.
fn within(found: u64, remaining: usize) -> Option<usize> {
    usize::try_from(found).ok().filter(|&len| len <= remaining)
}

/// Appends `len` bytes copied from `distance` bytes before the end of
/// `out`, which holds at least `distance` bytes. When the match overlaps
/// the bytes it produces, it copies in rounds, each as long as the bytes
/// from its start that already exist, so the copied span doubles each
/// round.
fn copy_match(out: &mut Vec<u8>, distance: usize, len: usize) {
    let start = out.len().saturating_sub(distance);
    let mut left = len;
    while left > 0 {
        let chunk = left.min(out.len().saturating_sub(start));
        out.extend_from_within(start..start.saturating_add(chunk));
        left = left.saturating_sub(chunk);
    }
}

/// [`SlzErrorKind::Malformed`] at the offset `error` names.
fn malformed(error: CoreError, doing: &'static str) -> SlzError {
    let offset = error.offset().unwrap_or(0);
    SlzError::new(offset, SlzErrorKind::Malformed(Context::new(doing, error)))
}
