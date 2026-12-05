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

//! The framing writer. It makes no choices: each fragment takes as much of
//! the record as its block has room for, so each sequence of records has
//! one framed form, and the reader accepts only that form.

use super::{
    BLOCK_BYTES, FIRST, FULL, HEADER_BYTES, LAST, MAX_RECORD_BYTES, MIDDLE, RecordTooLarge, Writer,
    checksum,
};

pub(super) fn append(
    writer: &mut Writer,
    record: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), RecordTooLarge> {
    if record.len() > MAX_RECORD_BYTES {
        return Err(RecordTooLarge {
            found: record.len(),
        });
    }
    let mut rest = record;
    let mut first = true;
    loop {
        let mut room = BLOCK_BYTES - writer.offset % BLOCK_BYTES;
        if room < HEADER_BYTES {
            out.resize(out.len() + room, 0);
            writer.offset = writer.offset.saturating_add(room);
            room = BLOCK_BYTES;
        }
        let (payload, after) = rest.split_at(rest.len().min(room - HEADER_BYTES));
        let kind = match (first, after.is_empty()) {
            (true, true) => FULL,
            (true, false) => FIRST,
            (false, false) => MIDDLE,
            (false, true) => LAST,
        };
        let length =
            u16::try_from(payload.len()).expect("a payload fits in a block, which is 32 KiB");
        out.extend_from_slice(&checksum(kind, payload).to_le_bytes());
        out.extend_from_slice(&length.to_le_bytes());
        out.push(kind);
        out.extend_from_slice(payload);
        writer.offset = writer.offset.saturating_add(HEADER_BYTES + payload.len());
        if after.is_empty() {
            return Ok(());
        }
        rest = after;
        first = false;
    }
}
