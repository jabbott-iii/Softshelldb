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

//! The SLZ encoder: one greedy pass over the input, with a hash table of
//! the last position each 4-byte prefix hashed to. Each slot holds one
//! position and is overwritten by the next, with no chains, so a lookup
//! costs one comparison and the encoder takes time linear in the input.

use softshell_core::bytes::ByteWriter;
use softshell_core::varint;

use super::{MIN_MATCH, MORE};

/// The bits of a prefix's hash, and so of a table index.
const HASH_BITS: u32 = 12;

/// The table's entries: 4,096.
const TABLE_LEN: usize = 1 << HASH_BITS;

/// Knuth's multiplicative hash constant, the closest prime to 2^32 divided
/// by the golden ratio. Multiplying by it spreads the prefix's bits into
/// the product's top bits, which the hash keeps.
const HASH_MULTIPLIER: u32 = 2_654_435_761;

pub(super) fn compress(input: &[u8]) -> Vec<u8> {
    let mut w = ByteWriter::new();
    varint::write_len(&mut w, input.len());
    // Position 0 in every slot at first: a lookup that finds it is checked
    // like any other, so no slot needs an "empty" marker.
    let mut table = [0_usize; TABLE_LEN];
    let mut anchor = 0;
    let mut pos = 0;
    while let Some(prefix) = prefix_at(input, pos) {
        let candidate = std::mem::replace(&mut table[hash(prefix)], pos);
        // An offset is a `u16`, so a candidate more than 65,535 bytes back
        // can't be a match, and one at `pos` itself, from a slot that
        // still holds 0, isn't one.
        if let Ok(distance) = u16::try_from(pos.saturating_sub(candidate))
            && distance != 0
            && prefix_at(input, candidate) == Some(prefix)
        {
            let len = MIN_MATCH.saturating_add(common_prefix(input, candidate, pos));
            let literals = input.get(anchor..pos).unwrap_or_default();
            sequence(&mut w, literals, Some(Match { distance, len }));
            pos = pos.saturating_add(len);
            anchor = pos;
        } else {
            pos = pos.saturating_add(1);
        }
    }
    sequence(&mut w, input.get(anchor..).unwrap_or_default(), None);
    w.into_vec()
}

/// A back reference: copy `len` bytes from `distance` bytes back.
struct Match {
    distance: u16,
    len: usize,
}

/// The four bytes at `pos`, if there are four.
fn prefix_at(input: &[u8], pos: usize) -> Option<[u8; 4]> {
    input
        .get(pos..pos.checked_add(MIN_MATCH)?)
        .and_then(|bytes| bytes.try_into().ok())
}

/// The table index of a 4-byte prefix: the top [`HASH_BITS`] bits of the
/// prefix, read as a little-endian `u32`, times [`HASH_MULTIPLIER`].
fn hash(prefix: [u8; 4]) -> usize {
    let product = u32::from_le_bytes(prefix).wrapping_mul(HASH_MULTIPLIER);
    let [high, next, ..] = product.to_be_bytes();
    // The top 16 bits, shifted down to the top 12, so the index is below
    // `TABLE_LEN`.
    usize::from(u16::from_be_bytes([high, next]) >> (u16::BITS - HASH_BITS))
}

/// How many bytes past their first four the matches at `candidate` and
/// `pos` share. The bytes from `candidate` may run into those from `pos`:
/// the decoder copies them one after another, so an overlapping match
/// reproduces the input too.
fn common_prefix(input: &[u8], candidate: usize, pos: usize) -> usize {
    let earlier = input.get(candidate.saturating_add(MIN_MATCH)..);
    let later = input.get(pos.saturating_add(MIN_MATCH)..);
    match (earlier, later) {
        (Some(earlier), Some(later)) => earlier
            .iter()
            .zip(later)
            .take_while(|(a, b)| a == b)
            .count(),
        _ => 0,
    }
}

/// Writes one sequence: `literals`, then the match, or nothing after the
/// literals for the last sequence.
fn sequence(w: &mut ByteWriter, literals: &[u8], back: Option<Match>) {
    let literal_len = literals.len();
    let match_extra = back
        .as_ref()
        .map_or(0, |back| back.len.saturating_sub(MIN_MATCH));
    w.write_u8((field(literal_len) << 4) | field(match_extra));
    if literal_len >= usize::from(MORE) {
        varint::write_len(w, literal_len.saturating_sub(MORE.into()));
    }
    w.write_bytes(literals);
    if let Some(back) = back {
        w.write_u16_le(back.distance);
        if match_extra >= usize::from(MORE) {
            varint::write_len(w, match_extra.saturating_sub(MORE.into()));
        }
    }
}

/// The 4-bit token field for a length: the length itself below 15, and 15,
/// meaning a varint of the rest follows, from 15 up.
fn field(len: usize) -> u8 {
    u8::try_from(len).map_or(MORE, |len| len.min(MORE))
}
