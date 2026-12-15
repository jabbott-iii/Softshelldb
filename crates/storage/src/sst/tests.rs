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

//! Unit tests of the SST format's parts: the footer, block handles, the
//! properties, and the block format. `tests/sst.rs` tests whole files
//! through the writer and the reader.

#![expect(
    clippy::indexing_slicing,
    reason = "test code indexes with known-good values"
)]

use std::path::PathBuf;
use std::sync::Arc;

use softshell_core::bytes::{ByteReader, ByteWriter};
use softshell_core::crc32c;
use softshell_core::error::CoreError;
use softshell_core::limits::Limits;
use softshell_core::varint;
use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::Vfs;

use super::*;
use crate::error::{CorruptionDetail, StorageError};
use crate::key::{InternalKey, Sequence, ValueKind};
use crate::sst::reader::TableTally;

fn seq(n: u64) -> Sequence {
    Sequence::new(n).unwrap()
}

/// The encoded internal key of a put of `user_key` at `sequence`.
fn put(user_key: &[u8], sequence: u64) -> Vec<u8> {
    InternalKey::new(user_key, seq(sequence), ValueKind::Put)
        .as_bytes()
        .to_vec()
}

/// The encoded internal key of a tombstone of `user_key` at `sequence`.
fn tomb(user_key: &[u8], sequence: u64) -> Vec<u8> {
    InternalKey::new(user_key, seq(sequence), ValueKind::Delete)
        .as_bytes()
        .to_vec()
}

/// A block's contents written field by field: each entry's shared length,
/// unshared bytes, and value, then the restart offsets and their count.
fn raw(entries: &[(u64, &[u8], &[u8])], restarts: &[u32]) -> Vec<u8> {
    let mut w = ByteWriter::new();
    for &(shared, unshared, value) in entries {
        varint::write_u64(&mut w, shared);
        varint::write_len(&mut w, unshared.len());
        varint::write_len(&mut w, value.len());
        w.write_bytes(unshared);
        w.write_bytes(value);
    }
    for &restart in restarts {
        w.write_u32_le(restart);
    }
    w.write_u32_le(u32::try_from(restarts.len()).unwrap());
    w.into_vec()
}

/// Decodes a block with the default limits, and returns its length.
fn decode(contents: Vec<u8>, kind: BlockKind) -> Result<usize, SstError> {
    decode_with(contents, kind, &Limits::default())
}

/// Decodes a block with `limits`, and returns its length.
fn decode_with(contents: Vec<u8>, kind: BlockKind, limits: &Limits) -> Result<usize, SstError> {
    Block::decode(contents, kind, limits).map(|block| block.len())
}

/// The keys a cursor visits from its position to the end.
fn keys_forward(cursor: &mut BlockCursor) -> Vec<Vec<u8>> {
    let mut keys = Vec::new();
    while cursor.is_valid() {
        keys.push(cursor.key().to_vec());
        cursor.advance().unwrap();
    }
    keys
}

// The footer.

#[test]
fn the_footer_holds_padded_handles_the_version_a_checksum_and_the_magic() {
    let footer = Footer {
        metaindex: BlockHandle {
            offset: 300,
            size: 25,
        },
        index: BlockHandle {
            offset: 330,
            size: 1,
        },
    };
    let bytes = footer.encode();
    let mut expected = vec![0xAC, 0x02, 0x19];
    expected.resize(20, 0);
    expected.extend_from_slice(&[0xCA, 0x02, 0x01]);
    expected.resize(40, 0);
    expected.extend_from_slice(&[1, 0, 0, 0]);
    let checksum = crc32c::mask(crc32c::crc32c(&expected));
    expected.extend_from_slice(&checksum.to_le_bytes());
    expected.extend_from_slice(b"SSST");
    assert_eq!(bytes.as_slice(), expected.as_slice());
    assert_eq!(Footer::decode(&bytes), Ok(footer));
}

#[test]
fn the_footer_round_trips_handles_of_twenty_bytes() {
    let footer = Footer {
        metaindex: BlockHandle {
            offset: u64::MAX,
            size: u64::MAX,
        },
        index: BlockHandle { offset: 0, size: 0 },
    };
    assert_eq!(
        footer.metaindex.encode().len(),
        BlockHandle::MAX_ENCODED_BYTES
    );
    assert_eq!(Footer::decode(&footer.encode()), Ok(footer));
}

#[test]
fn the_footer_must_be_exactly_52_bytes() {
    let bytes = Footer::default().encode();
    assert_eq!(
        Footer::decode(&bytes[..51]),
        Err(CorruptionDetail::Sst(SstError::MalformedFooter(
            CoreError::UnexpectedEnd {
                offset: 0,
                needed: 52,
                available: 51,
            }
        )))
    );
    let mut long = bytes.to_vec();
    long.push(0);
    assert_eq!(
        Footer::decode(&long),
        Err(CorruptionDetail::Sst(SstError::MalformedFooter(
            CoreError::TrailingBytes {
                offset: 52,
                count: 1,
            }
        )))
    );
}

#[test]
fn the_footer_checks_the_magic_then_the_version_then_the_checksum() {
    let good = Footer::default().encode();

    let mut bad_everything = good;
    bad_everything[51] = b'X';
    bad_everything[40] = 2;
    bad_everything[44] ^= 1;
    assert_eq!(
        Footer::decode(&bad_everything),
        Err(CorruptionDetail::BadMagic {
            format: Format::Sst
        })
    );

    let mut later_version = good;
    later_version[40] = 2;
    assert_eq!(
        Footer::decode(&later_version),
        Err(CorruptionDetail::UnsupportedVersion {
            format: Format::Sst,
            found: 2,
        })
    );

    let mut bad_checksum = good;
    bad_checksum[44] ^= 1;
    assert_eq!(
        Footer::decode(&bad_checksum),
        Err(CorruptionDetail::Sst(SstError::FooterChecksum))
    );

    let mut bad_byte = good;
    bad_byte[7] = 1;
    assert_eq!(
        Footer::decode(&bad_byte),
        Err(CorruptionDetail::Sst(SstError::FooterChecksum))
    );
}

/// `fields`, the footer's first 40 bytes, with version 1, a checksum that
/// matches, and the magic.
fn footer_with(fields: &[u8; 40]) -> Vec<u8> {
    let mut bytes = fields.to_vec();
    bytes.extend_from_slice(&1_u32.to_le_bytes());
    let checksum = crc32c::mask(crc32c::crc32c(&bytes));
    bytes.extend_from_slice(&checksum.to_le_bytes());
    bytes.extend_from_slice(&MAGIC);
    bytes
}

#[test]
fn the_footer_refuses_a_handle_that_is_not_canonical() {
    let mut fields = [0; 40];
    // The offset 0 written in two bytes.
    fields[0] = 0x80;
    assert_eq!(
        Footer::decode(&footer_with(&fields)),
        Err(CorruptionDetail::Sst(SstError::MalformedFooter(
            CoreError::VarintNonMinimal { offset: 0 }
        )))
    );
}

#[test]
fn the_footer_refuses_padding_that_is_not_zeros() {
    let mut fields = [0; 40];
    fields[5] = 1;
    assert_eq!(
        Footer::decode(&footer_with(&fields)),
        Err(CorruptionDetail::Sst(SstError::MalformedFooter(
            CoreError::TrailingBytes {
                offset: 5,
                count: 15,
            }
        )))
    );
    let mut fields = [0; 40];
    fields[39] = 1;
    assert_eq!(
        Footer::decode(&footer_with(&fields)),
        Err(CorruptionDetail::Sst(SstError::MalformedFooter(
            CoreError::TrailingBytes {
                offset: 39,
                count: 1,
            }
        )))
    );
}

// Block handles.

#[test]
fn a_handle_is_two_varints_and_ends_after_its_trailer() {
    let handle = BlockHandle {
        offset: 300,
        size: 7,
    };
    assert_eq!(handle.encode(), [0xAC, 0x02, 0x07]);
    let encoded = handle.encode();
    let mut r = ByteReader::new(&encoded);
    assert_eq!(BlockHandle::decode(&mut r), Ok(handle));
    assert_eq!(r.remaining(), 0);
    assert_eq!(handle.end(), Some(312));
}

#[test]
fn a_handle_whose_end_passes_u64_max_has_none() {
    let last = BlockHandle {
        offset: 0xFFFF_FFFF_FFFF_FFF0,
        size: 10,
    };
    assert_eq!(last.end(), Some(u64::MAX));
    let past = BlockHandle {
        offset: 0xFFFF_FFFF_FFFF_FFF0,
        size: 11,
    };
    assert_eq!(past.end(), None);
    let huge = BlockHandle {
        offset: u64::MAX,
        size: u64::MAX,
    };
    assert_eq!(huge.end(), None);
}

#[test]
fn a_handle_cut_short_is_refused() {
    let mut r = ByteReader::new(&[0x05]);
    assert_eq!(
        BlockHandle::decode(&mut r),
        Err(CoreError::UnexpectedEnd {
            offset: 1,
            needed: 1,
            available: 0,
        })
    );
}

// The properties.

fn properties() -> TableProperties {
    TableProperties {
        entries: 3,
        smallest: InternalKey::new(b"a", seq(9), ValueKind::Put),
        largest: InternalKey::new(b"c", seq(4), ValueKind::Delete),
        smallest_sequence: seq(2),
        largest_sequence: seq(9),
        raw_data_bytes: 120,
        stored_data_bytes: 99,
    }
}

#[test]
fn properties_round_trip() {
    let encoded = properties().encode();
    let mut expected = vec![3, 2, 9, 120, 99, 9, b'a'];
    expected.extend_from_slice(&put(b"", 9));
    expected.extend_from_slice(&[9, b'c']);
    expected.extend_from_slice(&tomb(b"", 4));
    assert_eq!(encoded, expected);
    assert_eq!(
        TableProperties::decode(&encoded, &Limits::default()),
        Ok(properties())
    );
}

#[test]
fn properties_refuse_bytes_after_the_largest_key() {
    let mut encoded = properties().encode();
    encoded.push(0);
    assert_eq!(
        TableProperties::decode(&encoded, &Limits::default()),
        Err(SstError::Malformed {
            part: Part::Properties,
            error: CoreError::TrailingBytes {
                offset: 25,
                count: 1,
            },
        })
    );
}

#[test]
fn properties_refuse_values_that_disagree() {
    let limits = Limits::default();
    let check = |change: fn(&mut TableProperties)| {
        let mut properties = properties();
        change(&mut properties);
        TableProperties::decode(&properties.encode(), &limits)
    };
    assert_eq!(check(|p| p.entries = 0), Err(SstError::BadProperties));
    assert_eq!(
        check(|p| std::mem::swap(&mut p.smallest, &mut p.largest)),
        Err(SstError::BadProperties)
    );
    assert_eq!(
        check(|p| p.smallest_sequence = seq(5)),
        Err(SstError::BadProperties)
    );
    assert_eq!(
        check(|p| p.largest_sequence = seq(8)),
        Err(SstError::BadProperties)
    );
    assert_eq!(
        check(|p| p.largest_sequence = seq(1)),
        Err(SstError::BadProperties)
    );
    // A sequence number past `Sequence::MAX`, written by hand.
    let mut encoded = vec![3, 2];
    let mut w = ByteWriter::new();
    varint::write_u64(&mut w, 1 << 56);
    encoded.extend_from_slice(w.as_slice());
    encoded.extend_from_slice(&properties().encode()[3..]);
    assert_eq!(
        TableProperties::decode(&encoded, &limits),
        Err(SstError::BadProperties)
    );
}

#[test]
fn properties_refuse_keys_too_long_or_too_short() {
    let mut limits = Limits::default();
    limits.max_key_bytes = 0;
    assert_eq!(
        TableProperties::decode(&properties().encode(), &limits),
        Err(SstError::TooLarge {
            part: Part::Properties,
            what: Measure::Key,
            max: 0,
            found: 1,
            offset: 5,
        })
    );
    let mut encoded = vec![1, 1, 1, 0, 0, 7];
    encoded.extend_from_slice(&put(b"", 1)[1..]);
    assert_eq!(
        TableProperties::decode(&encoded, &Limits::default()),
        Err(SstError::NotInternalKey {
            part: Part::Properties,
            offset: 5,
        })
    );
}

// The block format.

#[test]
fn a_block_shares_the_longest_prefix_and_restarts_every_16_entries() {
    let mut builder = BlockBuilder::new();
    builder.add(b"apple", b"1");
    builder.add(b"apply", b"");
    assert_eq!(builder.len(), 2);
    assert_eq!(builder.size(), 9 + 4 + 8);
    let contents = builder.finish();
    assert_eq!(contents, raw(&[(0, b"apple", b"1"), (4, b"y", b"")], &[0]));
    assert!(builder.is_empty());
    assert_eq!(builder.size(), 4);

    let keys: Vec<Vec<u8>> = (0..33_u8).map(|n| vec![b'k', n]).collect();
    for key in &keys {
        builder.add(key, b"");
    }
    let contents = builder.finish();
    let mut entries = Vec::new();
    for (n, key) in keys.iter().enumerate() {
        let shared = if n % RESTART_INTERVAL == 0 { 0 } else { 1 };
        entries.push((shared, &key[usize::try_from(shared).unwrap()..], &b""[..]));
    }
    // Entries at a restart take 5 bytes, and the others 4: 5 + 15 × 4.
    assert_eq!(contents, raw(&entries, &[0, 65, 130]));
}

#[test]
fn size_with_predicts_the_size_after_an_add() {
    let mut builder = BlockBuilder::new();
    for n in 0..40_u8 {
        let key = [b'k', b'e', b'y', n];
        let value = vec![n; usize::from(n)];
        let predicted = builder.size_with(&key, &value);
        builder.add(&key, &value);
        assert_eq!(builder.size(), predicted, "entry {n}");
    }
    assert_eq!(builder.size(), builder.clone().finish().len());
}

/// A data block of 40 entries: user keys `k00` to `k19`, each with a put
/// at sequence number 100 minus its number and a tombstone at 1.
fn data_block() -> (Arc<Block>, Vec<Vec<u8>>) {
    let mut builder = BlockBuilder::new();
    let mut keys = Vec::new();
    for n in 0..20_u64 {
        let user_key = format!("k{n:02}");
        let newer = put(user_key.as_bytes(), 100_u64.checked_sub(n).unwrap());
        builder.add(&newer, user_key.as_bytes());
        let older = tomb(user_key.as_bytes(), 1);
        builder.add(&older, b"");
        keys.push(newer);
        keys.push(older);
    }
    let block = Block::decode(builder.finish(), BlockKind::Data, &Limits::default()).unwrap();
    assert_eq!(block.len(), 40);
    assert!(!block.is_empty());
    assert_eq!(block.kind(), BlockKind::Data);
    (Arc::new(block), keys)
}

#[test]
fn a_cursor_walks_a_block_both_ways() {
    let (block, keys) = data_block();
    let mut cursor = BlockCursor::new(block);
    assert!(!cursor.is_valid());
    assert_eq!(cursor.key(), b"");
    assert_eq!(cursor.value(), b"");

    cursor.seek_to_first().unwrap();
    assert_eq!(cursor.offset(), 0);
    assert_eq!(cursor.value(), b"k00");
    assert_eq!(keys_forward(&mut cursor), keys);
    cursor.advance().unwrap();
    assert!(!cursor.is_valid());

    cursor.seek_to_last().unwrap();
    let mut backward = Vec::new();
    while cursor.is_valid() {
        backward.push(cursor.key().to_vec());
        cursor.retreat().unwrap();
    }
    backward.reverse();
    assert_eq!(backward, keys);
    cursor.retreat().unwrap();
    assert!(!cursor.is_valid());
}

#[test]
fn a_cursor_seeks_to_the_first_key_at_or_after_the_target() {
    let (block, keys) = data_block();
    let mut cursor = BlockCursor::new(block);
    for (n, key) in keys.iter().enumerate() {
        cursor.seek(key).unwrap();
        assert_eq!(cursor.key(), key.as_slice(), "entry {n}");
        assert_eq!(keys_forward(&mut cursor), keys[n..], "entry {n}");
    }
    // The newest possible version of `k05` comes before both of its own.
    cursor
        .seek(InternalKey::new(b"k05", Sequence::MAX, ValueKind::Put).as_bytes())
        .unwrap();
    assert_eq!(cursor.key(), keys[10].as_slice());
    // Its oldest possible version comes after both.
    cursor
        .seek(InternalKey::new(b"k05", Sequence::ZERO, ValueKind::Delete).as_bytes())
        .unwrap();
    assert_eq!(cursor.key(), keys[12].as_slice());
    // Between two versions of one key.
    cursor.seek(&put(b"k05", 50)).unwrap();
    assert_eq!(cursor.key(), keys[11].as_slice());
    cursor.seek(b"").unwrap();
    assert_eq!(cursor.key(), keys[0].as_slice());
    cursor.seek(&put(b"k20", 1)).unwrap();
    assert!(!cursor.is_valid());
}

#[test]
fn the_metaindex_orders_its_keys_bytewise() {
    let mut builder = BlockBuilder::new();
    builder.add(b"filter", b"\x00\x08");
    builder.add(b"properties", b"\x0D\x20");
    let contents = builder.finish();
    let block =
        Arc::new(Block::decode(contents, BlockKind::Metaindex, &Limits::default()).unwrap());
    let mut cursor = BlockCursor::new(block);
    cursor.seek(b"g").unwrap();
    assert_eq!(cursor.key(), b"properties");
    assert_eq!(cursor.value(), b"\x0D\x20");
    assert_eq!(cursor.value_offset(), 11 + 3 + 10);
    cursor.seek(b"properties\x00").unwrap();
    assert!(!cursor.is_valid());
}

#[test]
fn a_block_shorter_than_its_restart_count_is_refused() {
    assert_eq!(
        decode(vec![0, 0, 0], BlockKind::Data),
        Err(SstError::Malformed {
            part: Part::Data,
            error: CoreError::UnexpectedEnd {
                offset: 0,
                needed: 4,
                available: 3,
            },
        })
    );
    assert_eq!(
        decode(vec![2, 0, 0, 0], BlockKind::Index),
        Err(SstError::Malformed {
            part: Part::Index,
            error: CoreError::UnexpectedEnd {
                offset: 0,
                needed: 8,
                available: 0,
            },
        })
    );
}

#[test]
fn a_block_needs_one_restart_for_every_16_entries() {
    let bad = SstError::BadRestarts {
        part: Part::Metaindex,
    };
    // No entries.
    assert_eq!(
        decode(raw(&[], &[]), BlockKind::Metaindex),
        Err(bad.clone())
    );
    assert_eq!(
        decode(raw(&[], &[0]), BlockKind::Metaindex),
        Err(bad.clone())
    );
    // An entry with no restart, then an entry with two.
    assert_eq!(
        decode(raw(&[(0, b"a", b"")], &[]), BlockKind::Metaindex),
        Err(bad.clone())
    );
    assert_eq!(
        decode(raw(&[(0, b"a", b"")], &[0, 0]), BlockKind::Metaindex),
        Err(bad.clone())
    );
    // A restart that points at the second entry.
    assert_eq!(
        decode(
            raw(&[(0, b"a", b""), (0, b"b", b"")], &[4]),
            BlockKind::Metaindex
        ),
        Err(bad.clone())
    );
    // 17 entries with one restart: the 17th needs its own.
    let keys: Vec<[u8; 1]> = (0..17_u8).map(|n| [n]).collect();
    let entries: Vec<(u64, &[u8], &[u8])> = keys.iter().map(|k| (0, &k[..], &b""[..])).collect();
    assert_eq!(decode(raw(&entries, &[0]), BlockKind::Metaindex), Err(bad));
    assert_eq!(
        decode(raw(&entries, &[0, 64]), BlockKind::Metaindex),
        Ok(17)
    );
}

#[test]
fn a_block_refuses_a_shared_length_that_breaks_the_rules() {
    let bad = |offset| SstError::BadPrefix {
        part: Part::Metaindex,
        offset,
    };
    // Longer than the key before.
    assert_eq!(
        decode(
            raw(&[(0, b"ab", b""), (3, b"c", b"")], &[0]),
            BlockKind::Metaindex
        ),
        Err(bad(5))
    );
    // Not zero at the first restart point.
    assert_eq!(
        decode(raw(&[(1, b"a", b"")], &[0]), BlockKind::Metaindex),
        Err(bad(0))
    );
    // Not the longest prefix: `abd` after `abc` shares two bytes.
    assert_eq!(
        decode(
            raw(&[(0, b"abc", b""), (1, b"bd", b"")], &[0]),
            BlockKind::Metaindex
        ),
        Err(bad(6))
    );
    // Not zero at the 17th entry's restart point.
    let keys: Vec<[u8; 2]> = (0..17_u8).map(|n| [b'k', n]).collect();
    let mut entries: Vec<(u64, &[u8], &[u8])> = Vec::new();
    for (n, key) in keys.iter().enumerate() {
        let shared = if n == 0 { 0 } else { 1 };
        entries.push((shared, &key[usize::try_from(shared).unwrap()..], &b""[..]));
    }
    assert_eq!(
        decode(raw(&entries, &[0, 65]), BlockKind::Metaindex),
        Err(bad(65))
    );
}

#[test]
fn a_block_refuses_keys_out_of_order_or_repeated() {
    let bad = |offset| SstError::OutOfOrder {
        part: Part::Metaindex,
        offset,
    };
    assert_eq!(
        decode(
            raw(&[(0, b"b", b""), (0, b"a", b"")], &[0]),
            BlockKind::Metaindex
        ),
        Err(bad(4))
    );
    assert_eq!(
        decode(
            raw(&[(0, b"a", b""), (1, b"", b"")], &[0]),
            BlockKind::Metaindex
        ),
        Err(bad(4))
    );
    // In a data block, by internal-key order: an older version first. The
    // two keys share `k` and the first six bytes of the trailer.
    let (older, newer) = (put(b"k", 1), put(b"k", 2));
    assert_eq!(older[..7], newer[..7]);
    assert_ne!(older[7], newer[7]);
    assert_eq!(
        decode(
            raw(&[(0, &older, b""), (7, &newer[7..], b"")], &[0]),
            BlockKind::Data
        ),
        Err(SstError::OutOfOrder {
            part: Part::Data,
            offset: 12,
        })
    );
}

#[test]
fn data_and_index_blocks_refuse_keys_that_are_not_internal_keys() {
    let short = &put(b"", 1)[1..];
    for kind in [BlockKind::Data, BlockKind::Index] {
        assert_eq!(
            decode(raw(&[(0, short, b"")], &[0]), kind),
            Err(SstError::NotInternalKey {
                part: kind.into(),
                offset: 0,
            })
        );
    }
    let mut unknown_kind = put(b"k", 1);
    // The trailer's last byte holds the complement of the kind: kind 2.
    *unknown_kind.last_mut().unwrap() = !2;
    assert_eq!(
        decode(raw(&[(0, &unknown_kind, b"")], &[0]), BlockKind::Data),
        Err(SstError::NotInternalKey {
            part: Part::Data,
            offset: 0,
        })
    );
    // The metaindex takes any bytes.
    assert!(decode(raw(&[(0, short, b"")], &[0]), BlockKind::Metaindex).is_ok());
}

#[test]
fn a_data_block_refuses_a_tombstone_with_a_value() {
    let key = tomb(b"k", 1);
    assert_eq!(
        decode(raw(&[(0, &key, b"v")], &[0]), BlockKind::Data),
        Err(SstError::TombstoneWithValue { offset: 0 })
    );
    // An index entry's value is a handle, whatever its key's kind.
    assert!(decode(raw(&[(0, &key, b"\x00\x01")], &[0]), BlockKind::Index).is_ok());
}

#[test]
fn a_block_checks_key_and_value_lengths_against_the_limits() {
    let mut limits = Limits::default();
    limits.max_key_bytes = 2;
    limits.max_document_bytes = 3;
    let fits = put(b"ab", 1);
    assert!(decode_with(raw(&[(0, &fits, b"xyz")], &[0]), BlockKind::Data, &limits).is_ok());
    let long_key = put(b"abc", 1);
    assert_eq!(
        decode_with(raw(&[(0, &long_key, b"")], &[0]), BlockKind::Data, &limits),
        Err(SstError::TooLarge {
            part: Part::Data,
            what: Measure::Key,
            max: 2,
            found: 3,
            offset: 0,
        })
    );
    assert_eq!(
        decode_with(raw(&[(0, &fits, b"wxyz")], &[0]), BlockKind::Data, &limits),
        Err(SstError::TooLarge {
            part: Part::Data,
            what: Measure::Value,
            max: 3,
            found: 4,
            offset: 0,
        })
    );
    // In the metaindex, the whole key counts.
    assert_eq!(
        decode_with(
            raw(&[(0, b"abc", b"")], &[0]),
            BlockKind::Metaindex,
            &limits
        ),
        Err(SstError::TooLarge {
            part: Part::Metaindex,
            what: Measure::Key,
            max: 2,
            found: 3,
            offset: 0,
        })
    );
    // The limits are checked before the bytes are looked for.
    let mut claims = raw(&[(0, b"", b"")], &[0]);
    claims[1] = 0x7F;
    assert_eq!(
        decode_with(claims, BlockKind::Metaindex, &limits),
        Err(SstError::TooLarge {
            part: Part::Metaindex,
            what: Measure::Key,
            max: 2,
            found: 127,
            offset: 0,
        })
    );
}

#[test]
fn a_block_refuses_an_entry_cut_short_or_a_length_not_canonical() {
    let mut cut = raw(&[(0, b"abc", b"")], &[0]);
    // Claim a fourth key byte, which runs into the restart offsets.
    cut[1] = 4;
    assert_eq!(
        decode(cut, BlockKind::Metaindex),
        Err(SstError::Malformed {
            part: Part::Metaindex,
            error: CoreError::UnexpectedEnd {
                offset: 3,
                needed: 4,
                available: 3,
            },
        })
    );
    let mut contents = vec![0x80, 0x00, 0x01, 0x00, b'a'];
    contents.extend_from_slice(&[0, 0, 0, 0, 1, 0, 0, 0]);
    assert_eq!(
        decode(contents, BlockKind::Metaindex),
        Err(SstError::Malformed {
            part: Part::Metaindex,
            error: CoreError::VarintNonMinimal { offset: 0 },
        })
    );
}

#[test]
fn debug_output_shows_no_key_or_value_bytes() {
    let (block, _) = data_block();
    let mut cursor = BlockCursor::new(block);
    cursor.seek_to_first().unwrap();
    let mut builder = BlockBuilder::new();
    builder.add(b"secret", b"secret");
    for text in [
        format!("{cursor:?}"),
        format!("{builder:?}"),
        format!("{:?}", properties()),
    ] {
        assert!(!text.contains("k00") && !text.contains("secret"), "{text}");
    }
    assert_eq!(
        format!("{builder:?}"),
        "BlockBuilder { len: 1, size: 23, .. }"
    );
}

// The writer's choices.

#[test]
fn a_block_is_stored_compressed_only_when_that_saves_an_eighth() {
    assert!(writer::saves_an_eighth(64, 56));
    assert!(!writer::saves_an_eighth(64, 57));
    assert!(writer::saves_an_eighth(7, 6));
    assert!(!writer::saves_an_eighth(7, 7));
    assert!(!writer::saves_an_eighth(1, 1));
    assert!(!writer::saves_an_eighth(usize::MAX, 1));
}

#[test]
fn table_names_have_at_least_six_digits() {
    assert_eq!(table_name(7), "000007.sst");
    assert_eq!(table_name(1_234_567), "1234567.sst");
}

#[test]
fn compression_types_round_trip_through_their_bytes() {
    for compression in [Compression::None, Compression::Slz] {
        assert_eq!(
            Compression::from_byte(compression.to_byte()),
            Some(compression)
        );
    }
    assert_eq!(Compression::None.to_byte(), 0);
    assert_eq!(Compression::Slz.to_byte(), 1);
    assert_eq!(Compression::from_byte(2), None);
    assert_eq!(TableOptions::default().block_bytes, 4096);
    assert_eq!(TableOptions::default().compression, Compression::Slz);
}

// Errors.

#[test]
fn sst_errors_say_what_is_wrong_without_key_bytes() {
    let handle = BlockHandle {
        offset: 40,
        size: 12,
    };
    let cases = [
        (
            SstError::BlockChecksum {
                part: Part::Index,
                handle,
            },
            "the checksum of the index block of 12 bytes at offset 40 doesn't match its bytes and compression type",
        ),
        (
            SstError::UnknownCompression {
                part: Part::Data,
                found: 7,
            },
            "the data block has compression type 7; this build reads 0, none, and 1, SLZ",
        ),
        (
            SstError::OutOfBounds {
                part: Part::Filter,
                handle,
                end: 50,
            },
            "the filter block at offset 40 of 12 bytes, with its trailer, reaches past offset 50",
        ),
        (
            SstError::Misplaced {
                part: Part::Properties,
                handle,
                expected: 33,
            },
            "the properties block at offset 40 isn't where the file's layout puts it, at offset 33",
        ),
        (
            SstError::TooLarge {
                part: Part::Data,
                what: Measure::Value,
                max: 3,
                found: 4,
                offset: 9,
            },
            "a value of 4 bytes at offset 9 of the data block is over the limit of 3 bytes",
        ),
        (
            SstError::BadPrefix {
                part: Part::Metaindex,
                offset: 6,
            },
            "the entry at offset 6 of the metaindex block gives the wrong shared prefix length",
        ),
        (
            SstError::TombstoneWithValue { offset: 3 },
            "the tombstone at offset 3 of the data block holds a value",
        ),
        (
            SstError::MalformedFooter(CoreError::VarintNonMinimal { offset: 0 }),
            "the footer is malformed, at an offset within it",
        ),
        (
            SstError::IndexMismatch,
            "a data block's keys don't fit between its index entry and the one before it",
        ),
        (
            SstError::FilterMissesKeys { keys: 3 },
            "the bloom filter rejects 3 user keys that the data blocks hold",
        ),
    ];
    for (error, text) in cases {
        assert_eq!(error.to_string(), text);
    }
    assert!(
        SstError::TooLarge {
            part: Part::Data,
            what: Measure::Key,
            max: 0,
            found: 1,
            offset: 0
        }
        .is_limit()
    );
    assert!(!SstError::BadProperties.is_limit());
    let malformed = SstError::Malformed {
        part: Part::Footer,
        error: CoreError::VarintNonMinimal { offset: 2 },
    };
    assert_eq!(
        std::error::Error::source(&malformed).map(ToString::to_string),
        Some(CoreError::VarintNonMinimal { offset: 2 }.to_string())
    );
    assert!(std::error::Error::source(&SstError::BadMetaindex).is_none());
}

// `Table::verify`, which `Storage::check` runs on each table.

/// The directory the verify tests write their table in.
fn table_dir() -> &'static std::path::Path {
    std::path::Path::new("db")
}

/// A table of `count` puts, `k001` and on, each with a value of 100 bytes,
/// in data blocks of 512 bytes, all stored uncompressed, so a test can
/// change its blocks in place. Returns its file system and path.
fn plain_table(count: u64) -> (MemVfs, PathBuf) {
    let vfs = MemVfs::new();
    vfs.create_dir_all(table_dir()).unwrap();
    let options = TableOptions {
        block_bytes: 512,
        compression: Compression::None,
    };
    let mut writer =
        TableWriter::create(&vfs, table_dir(), 1, options, &Limits::default()).unwrap();
    for n in 1..=count {
        writer
            .add(format!("k{n:03}").as_bytes(), seq(n), Some(&[b'v'; 100]))
            .unwrap();
    }
    let path = writer.finish().unwrap().path;
    (vfs, path)
}

/// The whole file at `path`.
fn file_bytes(vfs: &MemVfs, path: &std::path::Path) -> Vec<u8> {
    let file = vfs.open_read(path).unwrap();
    let mut bytes = vec![0; usize::try_from(file.len()).unwrap()];
    file.read_exact_at(0, &mut bytes).unwrap();
    bytes
}

/// Replaces the file at `path` with `bytes`.
fn replace_file(vfs: &MemVfs, path: &std::path::Path, bytes: &[u8]) {
    vfs.remove(path).unwrap();
    vfs.create_new(path).unwrap().append(bytes).unwrap();
}

/// Where a table's data blocks, filter, and properties are, from its
/// footer, index, and metaindex. Every block must be stored uncompressed.
fn layout(bytes: &[u8]) -> (Vec<BlockHandle>, BlockHandle, BlockHandle) {
    let footer = Footer::decode(&bytes[bytes.len().checked_sub(FOOTER_BYTES).unwrap()..]).unwrap();
    let entries = |handle: BlockHandle, kind| {
        let start = usize::try_from(handle.offset).unwrap();
        let end = start
            .checked_add(usize::try_from(handle.size).unwrap())
            .unwrap();
        assert_eq!(bytes[end], Compression::None.to_byte());
        let block = Block::decode(bytes[start..end].to_vec(), kind, &Limits::default()).unwrap();
        let mut cursor = BlockCursor::new(Arc::new(block));
        cursor.seek_to_first().unwrap();
        let mut entries = Vec::new();
        while cursor.is_valid() {
            entries.push((cursor.key().to_vec(), cursor.value().to_vec()));
            cursor.advance().unwrap();
        }
        entries
    };
    let handle = |value: &[u8]| BlockHandle::decode(&mut ByteReader::new(value)).unwrap();
    let data = entries(footer.index, BlockKind::Index)
        .iter()
        .map(|(_, value)| handle(value))
        .collect();
    let meta = entries(footer.metaindex, BlockKind::Metaindex);
    let named = |name: &[u8]| handle(&meta.iter().find(|(key, _)| key == name).unwrap().1);
    (data, named(b"filter"), named(b"properties"))
}

/// Writes `contents` over the stored bytes of the uncompressed block at
/// `handle`, which must be as long, and its trailer's checksum to match.
fn rewrite_block(bytes: &mut [u8], handle: BlockHandle, contents: &[u8]) {
    let start = usize::try_from(handle.offset).unwrap();
    let end = start.checked_add(contents.len()).unwrap();
    assert_eq!(u64::try_from(contents.len()).unwrap(), handle.size);
    bytes[start..end].copy_from_slice(contents);
    let type_byte = Compression::None.to_byte();
    let checksum = crc32c::mask(crc32c::extend(crc32c::crc32c(contents), &[type_byte]));
    let checksum_at = end.checked_add(1).unwrap()..end.checked_add(BLOCK_TRAILER_BYTES).unwrap();
    bytes[checksum_at].copy_from_slice(&checksum.to_le_bytes());
}

/// Verifies the table at `path`, and returns what it found and counted.
fn verify(vfs: &MemVfs, path: &std::path::Path) -> (Vec<StorageError>, TableTally) {
    let table = Table::open(vfs, path, &Limits::default()).unwrap();
    let mut problems = Vec::new();
    let tally = table.verify(&mut problems);
    (problems, tally)
}

/// The SST error of a corruption of `path` at `offset`, or a panic.
fn sst_error_at(problem: &StorageError, path: &std::path::Path, offset: u64) -> SstError {
    match problem {
        StorageError::Corruption {
            file,
            offset: at,
            detail: CorruptionDetail::Sst(error),
        } if file == path && *at == offset => error.clone(),
        other => panic!(
            "expected an SST corruption of {} at {offset}, got {other:?}",
            path.display()
        ),
    }
}

#[test]
fn verify_reads_every_block_of_a_sound_table() {
    let (vfs, path) = plain_table(20);
    let (data, _, _) = layout(&file_bytes(&vfs, &path));
    assert!(data.len() > 3, "{} data blocks", data.len());
    let (problems, tally) = verify(&vfs, &path);
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(
        tally,
        TableTally {
            data_blocks: u64::try_from(data.len()).unwrap(),
            entries: 20,
        }
    );
}

#[test]
fn verify_reports_each_damaged_block_and_reads_the_rest() {
    let (vfs, path) = plain_table(20);
    let mut bytes = file_bytes(&vfs, &path);
    let (data, _, _) = layout(&bytes);
    for handle in [data[0], data[2]] {
        bytes[usize::try_from(handle.offset)
            .unwrap()
            .checked_add(3)
            .unwrap()] ^= 0x01;
    }
    replace_file(&vfs, &path, &bytes);
    let (problems, tally) = verify(&vfs, &path);
    assert_eq!(problems.len(), 2, "{problems:?}");
    for (problem, handle) in problems.iter().zip([data[0], data[2]]) {
        assert_eq!(
            sst_error_at(problem, &path, handle.offset),
            SstError::BlockChecksum {
                part: Part::Data,
                handle
            }
        );
    }
    // The other blocks read; the properties aren't compared, because the
    // damaged blocks' entries are missing.
    assert_eq!(
        tally.data_blocks,
        u64::try_from(data.len().checked_sub(2).unwrap()).unwrap()
    );
}

#[test]
fn verify_reports_properties_that_the_blocks_do_not_match() {
    let (vfs, path) = plain_table(20);
    let mut bytes = file_bytes(&vfs, &path);
    let (_, _, at) = layout(&bytes);
    let start = usize::try_from(at.offset).unwrap();
    let stored = &bytes[start
        ..start
            .checked_add(usize::try_from(at.size).unwrap())
            .unwrap()];
    let mut properties = TableProperties::decode(stored, &Limits::default()).unwrap();
    // 21 takes one varint byte, as 20 does, so the block keeps its size.
    properties.entries = 21;
    rewrite_block(&mut bytes, at, &properties.encode());
    replace_file(&vfs, &path, &bytes);
    let (problems, tally) = verify(&vfs, &path);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(
        sst_error_at(&problems[0], &path, at.offset),
        SstError::BadProperties
    );
    assert_eq!(tally.entries, 20);
}

#[test]
fn verify_reports_a_filter_that_misses_keys() {
    let (vfs, path) = plain_table(20);
    let mut bytes = file_bytes(&vfs, &path);
    let (_, filter, _) = layout(&bytes);
    // A filter with no bit set rejects every key.
    rewrite_block(
        &mut bytes,
        filter,
        &vec![0; usize::try_from(filter.size).unwrap()],
    );
    replace_file(&vfs, &path, &bytes);
    let (problems, tally) = verify(&vfs, &path);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(
        sst_error_at(&problems[0], &path, filter.offset),
        SstError::FilterMissesKeys { keys: 20 }
    );
    assert_eq!(tally.entries, 20);
}
