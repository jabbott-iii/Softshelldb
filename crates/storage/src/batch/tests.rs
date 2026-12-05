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

#![expect(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code indexes and computes with known-good values"
)]

use softshell_core::error::CoreError;
use softshell_core::limits::Limits;
use softshell_core::rng::Pcg32;
use softshell_core::testing::{check, check_sized};

use super::*;

fn seq(n: u64) -> Sequence {
    Sequence::new(n).unwrap()
}

/// Limits small enough that tests can reach them.
fn small_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_key_bytes = 16;
    limits.max_document_bytes = 300;
    limits
}

/// What `decode` returns.
type Decoded = Result<(Sequence, WriteBatch), BatchError>;

/// A generated batch: each operation's kind (`true` for a put), key, and
/// value, and the first sequence number.
type RandomBatch = (u64, Vec<(bool, Vec<u8>, Vec<u8>)>);

fn batch_of(ops: &[Op<'_>]) -> WriteBatch {
    let mut batch = WriteBatch::new(MAX_BATCH_BYTES, &Limits::default());
    for op in ops {
        batch.push(*op).unwrap();
    }
    batch
}

/// A record by hand: the header, then `ops` as raw bytes.
fn record(first: u64, count: u32, ops: &[u8]) -> Vec<u8> {
    let mut record = first.to_le_bytes().to_vec();
    record.extend_from_slice(&count.to_le_bytes());
    record.extend_from_slice(ops);
    record
}

#[test]
fn a_record_is_the_header_then_each_operation() {
    let batch = batch_of(&[
        Op::Put {
            key: b"ab",
            value: b"xyz",
        },
        Op::Delete { key: b"" },
        Op::Put {
            key: b"",
            value: b"",
        },
    ]);
    let encoded = batch.encode(seq(0x0102_0304)).unwrap();
    assert_eq!(
        encoded,
        [
            0x04, 0x03, 0x02, 0x01, 0, 0, 0, 0, // first sequence, u64 LE
            3, 0, 0, 0, // operation count, u32 LE
            1, 2, b'a', b'b', 3, b'x', b'y', b'z', // put "ab" = "xyz"
            0, 0, // delete ""
            1, 0, 0, // put "" = ""
        ]
    );
    assert_eq!(batch.encoded_len(), encoded.len());
    assert_eq!(batch.len(), 3);
}

#[test]
fn lengths_are_varints() {
    let key = [7; 16];
    let value = [9; 300];
    let mut limits = Limits::default();
    limits.max_key_bytes = 16;
    let mut batch = WriteBatch::new(MAX_BATCH_BYTES, &limits);
    batch.put(&key, &value).unwrap();
    let encoded = batch.encode(seq(1)).unwrap();
    // 300 is 0xAC 0x02 as a varint.
    let mut expected = record(1, 1, &[1, 16]);
    expected.extend_from_slice(&key);
    expected.extend_from_slice(&[0xAC, 0x02]);
    expected.extend_from_slice(&value);
    assert_eq!(encoded, expected);
}

#[test]
fn encoded_len_counts_every_varint_width() {
    for len in [0, 1, 127, 128, 16_383, 16_384, 2_097_151, 2_097_152] {
        let data = vec![0x5A; len];
        let mut limits = Limits::default();
        limits.max_key_bytes = len;
        let mut batch = WriteBatch::new(MAX_BATCH_BYTES, &limits);
        batch.put(&data, &data).unwrap();
        batch.delete(&data).unwrap();
        assert_eq!(
            batch.encoded_len(),
            batch.encode(seq(1)).unwrap().len(),
            "{len}"
        );
    }
}

#[test]
fn a_batch_fits_its_bound_exactly_at_every_varint_width() {
    for len in [0, 1, 127, 128, 16_383, 16_384, 2_097_151, 2_097_152] {
        let width = match len {
            0..=127 => 1,
            128..=16_383 => 2,
            16_384..=2_097_151 => 3,
            _ => 4,
        };
        let data = vec![0x5A; len];
        let mut limits = Limits::default();
        limits.max_key_bytes = len;
        // The header, then a put of `data` to itself: its kind, and two
        // lengths and two copies of `data`.
        let exact = 12 + 1 + 2 * (width + len);
        let mut batch = WriteBatch::new(exact, &limits);
        batch.put(&data, &data).unwrap();
        assert_eq!(batch.encoded_len(), exact, "{len}");
        let mut short = WriteBatch::new(exact - 1, &limits);
        let err = short.put(&data, &data).unwrap_err();
        assert!(
            matches!(
                err,
                StorageError::Limit {
                    what: Measure::Batch,
                    ..
                }
            ),
            "{len}: {err:?}"
        );
        assert!(short.is_empty(), "{len}");
    }
}

#[test]
fn operations_come_back_in_order() {
    let ops = [
        Op::Put {
            key: b"k",
            value: b"1",
        },
        Op::Delete { key: b"k" },
        Op::Put {
            key: b"k",
            value: b"2",
        },
        Op::Delete { key: b"other" },
    ];
    let batch = batch_of(&ops);
    let read: Vec<_> = batch.iter().collect();
    assert_eq!(read, ops);
    assert_eq!(batch.iter().len(), 4);
    let mut iter = batch.iter();
    iter.next();
    assert_eq!(iter.size_hint(), (3, Some(3)));
    assert_eq!((&batch).into_iter().count(), 4);
    assert_eq!(batch.last_sequence(seq(10)), Some(seq(13)));
}

#[test]
fn an_operation_knows_its_parts() {
    let put = Op::Put {
        key: b"k",
        value: b"v",
    };
    assert_eq!(
        (put.key(), put.value(), put.kind()),
        (&b"k"[..], Some(&b"v"[..]), ValueKind::Put)
    );
    let delete = Op::Delete { key: b"k" };
    assert_eq!(
        (delete.key(), delete.value(), delete.kind()),
        (&b"k"[..], None, ValueKind::Delete)
    );
}

#[test]
fn a_key_or_value_over_its_limit_is_refused() {
    let limits = small_limits();
    let mut batch = WriteBatch::new(MAX_BATCH_BYTES, &limits);
    batch.put(&[1; 16], &[2; 300]).unwrap();
    batch.delete(&[1; 16]).unwrap();
    let before = batch.clone();

    let err = batch.put(&[1; 17], b"").unwrap_err();
    assert!(
        matches!(
            err,
            StorageError::Limit {
                what: Measure::Key,
                max: 16,
                found: 17,
                location: None
            }
        ),
        "{err:?}"
    );
    let err = batch.delete(&[1; 17]).unwrap_err();
    assert!(
        matches!(
            err,
            StorageError::Limit {
                what: Measure::Key,
                max: 16,
                found: 17,
                ..
            }
        ),
        "{err:?}"
    );
    let err = batch.put(b"k", &[2; 301]).unwrap_err();
    assert!(
        matches!(
            err,
            StorageError::Limit {
                what: Measure::Value,
                max: 300,
                found: 301,
                location: None
            }
        ),
        "{err:?}"
    );
    assert_eq!(batch, before);
    assert_eq!(
        batch.encode(seq(1)).unwrap(),
        before.encode(seq(1)).unwrap()
    );
}

#[test]
fn a_batch_never_grows_past_its_bound() {
    // The header (12), then a put of a 1-byte key and a 5-byte value (9).
    let limits = Limits::default();
    let mut batch = WriteBatch::new(21, &limits);
    batch.put(b"k", b"vvvvv").unwrap();
    assert_eq!(batch.encoded_len(), 21);
    let err = batch.delete(b"").unwrap_err();
    assert!(
        matches!(
            err,
            StorageError::Limit {
                what: Measure::Batch,
                max: 21,
                found: 23,
                location: None
            }
        ),
        "{err:?}"
    );
    assert_eq!(batch.len(), 1);
    assert_eq!(batch.encoded_len(), 21);

    // One byte short of the first put.
    let mut batch = WriteBatch::new(20, &limits);
    let err = batch.put(b"k", b"vvvvv").unwrap_err();
    assert!(
        matches!(
            err,
            StorageError::Limit {
                what: Measure::Batch,
                max: 20,
                found: 21,
                ..
            }
        ),
        "{err:?}"
    );
    assert!(batch.is_empty());
}

#[test]
fn the_bound_is_at_most_the_largest_record() {
    let batch = WriteBatch::new(usize::MAX, &Limits::default());
    assert_eq!(
        format!("{batch:?}"),
        "WriteBatch { len: 0, encoded_len: 12, max_bytes: 67108864, .. }"
    );
    assert_eq!(MAX_BATCH_BYTES, 64 * 1024 * 1024);
}

#[test]
fn debug_shows_no_key_or_value() {
    let batch = batch_of(&[Op::Put {
        key: b"secret",
        value: b"hidden",
    }]);
    let text = format!("{batch:?}");
    assert_eq!(
        text,
        "WriteBatch { len: 1, encoded_len: 27, max_bytes: 67108864, .. }"
    );
}

#[test]
fn equal_batches_hold_the_same_operations_whatever_their_bounds() {
    let mut a = WriteBatch::new(100, &small_limits());
    let mut b = WriteBatch::new(MAX_BATCH_BYTES, &Limits::default());
    assert_eq!(a, b);
    a.put(b"k", b"v").unwrap();
    assert_ne!(a, b);
    b.put(b"k", b"v").unwrap();
    assert_eq!(a, b);
    b.delete(b"k").unwrap();
    assert_ne!(a, b);
    let mut c = WriteBatch::new(100, &small_limits());
    c.put(b"k", b"w").unwrap();
    assert_ne!(a, c);
}

#[test]
fn an_empty_batch_has_no_record() {
    let batch = WriteBatch::new(100, &Limits::default());
    assert!(matches!(
        batch.encode(seq(1)),
        Err(StorageError::InvalidInput(InvalidInput::EmptyBatch))
    ));
    assert_eq!(batch.last_sequence(seq(1)), None);
    assert_eq!(batch.iter().next(), None);
    assert_eq!(
        WriteBatch::decode(&record(1, 0, &[]), &Limits::default()),
        Err(BatchError::Empty)
    );
}

#[test]
fn sequence_numbers_start_at_1_and_end_at_the_largest() {
    let one = batch_of(&[Op::Delete { key: b"k" }]);
    let two = batch_of(&[Op::Delete { key: b"k" }, Op::Delete { key: b"j" }]);
    let out_of_range =
        |first, count| Err::<Vec<u8>, _>(InvalidInput::SequenceOutOfRange { first, count });
    let encode = |batch: &WriteBatch, first| {
        batch.encode(first).map_err(|err| match err {
            StorageError::InvalidInput(input) => input,
            other => panic!("{other:?}"),
        })
    };
    assert_eq!(
        encode(&one, Sequence::ZERO),
        out_of_range(Sequence::ZERO, 1)
    );
    assert_eq!(one.last_sequence(Sequence::MAX), Some(Sequence::MAX));
    assert!(encode(&one, Sequence::MAX).is_ok());
    assert_eq!(encode(&two, Sequence::MAX), out_of_range(Sequence::MAX, 2));
    assert_eq!(two.last_sequence(Sequence::MAX), None);
    let before_max = seq(Sequence::MAX.get() - 1);
    assert_eq!(two.last_sequence(before_max), Some(Sequence::MAX));
    let encoded = encode(&two, before_max).unwrap();
    assert_eq!(
        WriteBatch::decode(&encoded, &Limits::default()).unwrap().0,
        before_max
    );

    let delete = [0, 1, b'k'];
    let limits = Limits::default();
    for (first, count) in [
        (0, 1),
        (Sequence::MAX.get(), 2),
        (Sequence::MAX.get() + 1, 1),
        (u64::MAX, 1),
        (u64::MAX - 1, 3),
    ] {
        let ops = delete.repeat(usize::try_from(count).unwrap());
        assert_eq!(
            WriteBatch::decode(&record(first, count, &ops), &limits),
            Err(BatchError::SequenceOutOfRange { first, count }),
            "{first} {count}"
        );
    }
}

#[test]
fn decode_reports_the_first_problem_exactly() {
    let limits = small_limits();
    let malformed = |error| Err(BatchError::Malformed(error));
    let cases: [(&str, Vec<u8>, Decoded); 13] = [
        (
            "empty",
            vec![],
            malformed(CoreError::UnexpectedEnd {
                offset: 0,
                needed: 8,
                available: 0,
            }),
        ),
        (
            "no count",
            record(1, 1, &[])[..11].to_vec(),
            malformed(CoreError::UnexpectedEnd {
                offset: 8,
                needed: 4,
                available: 3,
            }),
        ),
        (
            "count past the end",
            record(1, 3, &[0, 0, 0, 0, 0]),
            malformed(CoreError::UnexpectedEnd {
                offset: 12,
                needed: 6,
                available: 5,
            }),
        ),
        (
            "unknown kind",
            record(1, 1, &[2, 0]),
            Err(BatchError::UnknownKind {
                offset: 12,
                found: 2,
            }),
        ),
        (
            "kind 255",
            record(1, 2, &[0, 0, 255, 0]),
            Err(BatchError::UnknownKind {
                offset: 14,
                found: 255,
            }),
        ),
        (
            "key over the limit",
            record(1, 1, &[0, 17]),
            Err(BatchError::TooLarge {
                offset: 13,
                what: Measure::Key,
                max: 16,
                found: 17,
            }),
        ),
        (
            "value over the limit",
            record(1, 1, &[1, 1, b'k', 0xAD, 0x02]),
            Err(BatchError::TooLarge {
                offset: 15,
                what: Measure::Value,
                max: 300,
                found: 301,
            }),
        ),
        (
            "key past the end",
            record(1, 1, &[0, 3, b'a']),
            malformed(CoreError::UnexpectedEnd {
                offset: 14,
                needed: 3,
                available: 1,
            }),
        ),
        (
            "value missing",
            record(1, 1, &[1, 1, b'k']),
            malformed(CoreError::UnexpectedEnd {
                offset: 15,
                needed: 1,
                available: 0,
            }),
        ),
        (
            "length not minimal",
            record(1, 1, &[0, 0x80, 0x00]),
            malformed(CoreError::VarintNonMinimal { offset: 13 }),
        ),
        (
            "fewer operations than the count",
            record(1, 2, &[1, 1, b'k', 1, b'v']),
            malformed(CoreError::UnexpectedEnd {
                offset: 17,
                needed: 1,
                available: 0,
            }),
        ),
        (
            "more operations than the count",
            record(1, 1, &[0, 0, 0, 0]),
            malformed(CoreError::TrailingBytes {
                offset: 14,
                count: 2,
            }),
        ),
        (
            "one stray byte",
            record(1, 1, &[0, 1, b'k', 0]),
            malformed(CoreError::TrailingBytes {
                offset: 15,
                count: 1,
            }),
        ),
    ];
    for (name, bytes, expected) in cases {
        assert_eq!(WriteBatch::decode(&bytes, &limits), expected, "{name}");
    }
}

#[test]
fn every_cut_of_a_record_is_malformed() {
    let batch = batch_of(&[
        Op::Put {
            key: &[1; 130],
            value: &[2; 200],
        },
        Op::Delete { key: b"gone" },
    ]);
    let encoded = batch.encode(seq(77)).unwrap();
    for len in 0..encoded.len() {
        let result = WriteBatch::decode(&encoded[..len], &Limits::default());
        assert!(
            matches!(
                result,
                Err(BatchError::Malformed(CoreError::UnexpectedEnd { .. }))
            ),
            "{len}: {result:?}"
        );
    }
    assert_eq!(
        WriteBatch::decode(&encoded, &Limits::default()),
        Ok((seq(77), batch))
    );
}

#[test]
fn decoded_batches_keep_the_limits_they_were_read_with() {
    let limits = small_limits();
    let (_, mut batch) = WriteBatch::decode(&record(1, 1, &[0, 1, b'k']), &limits).unwrap();
    assert!(matches!(
        batch.put(&[0; 17], b""),
        Err(StorageError::Limit {
            what: Measure::Key,
            max: 16,
            ..
        })
    ));
    batch.put(b"j", b"").unwrap();
    assert_eq!(batch.len(), 2);
}

#[test]
fn batch_errors_say_what_is_wrong() {
    let cases = [
        (BatchError::Empty, "the batch has no operations"),
        (
            BatchError::SequenceOutOfRange { first: 0, count: 2 },
            "sequence numbers from 0 for 2 operations aren't all between 1 and 72057594037927935",
        ),
        (
            BatchError::UnknownKind {
                offset: 12,
                found: 7,
            },
            "the operation at record offset 12 has kind 7, neither 0 (delete) nor 1 (put)",
        ),
        (
            BatchError::TooLarge {
                offset: 13,
                what: Measure::Key,
                max: 16,
                found: 17,
            },
            "a key of 17 bytes at record offset 13 is over the limit of 16 bytes",
        ),
    ];
    for (err, expected) in cases {
        assert_eq!(err.to_string(), expected);
        assert!(err.source().is_none());
        assert_eq!(err.is_limit(), matches!(err, BatchError::TooLarge { .. }));
    }
    let err = BatchError::Malformed(CoreError::VarintNonMinimal { offset: 13 });
    assert_eq!(
        err.to_string(),
        "the batch is malformed, at an offset within the record"
    );
    assert_eq!(
        err.source().map(ToString::to_string),
        Some("varint at offset 13 is not minimal: it ends in a zero byte".to_owned())
    );
    assert!(!err.is_limit());
}

/// Bytes of a length that is often 0, 127, or 128, where varints change
/// width.
fn random_bytes(rng: &mut Pcg32, max: u64) -> Vec<u8> {
    let len = match rng.range(0..4) {
        0 => 0,
        1 => 127.min(max),
        2 => 128.min(max),
        _ => rng.range(0..max + 1),
    };
    (0..len)
        .map(|_| u8::try_from(rng.range(0..256)).unwrap())
        .collect()
}

/// Random operations, and a first sequence number they fit after.
fn random_batch(rng: &mut Pcg32, size: u32) -> RandomBatch {
    let count = rng.range(1..u64::from(size) + 2);
    let ops = (0..count)
        .map(|_| {
            (
                rng.range(0..2) == 0,
                random_bytes(rng, 300),
                random_bytes(rng, 600),
            )
        })
        .collect();
    let first = match rng.range(0..3) {
        0 => 1,
        1 => Sequence::MAX.get() + 1 - count,
        _ => rng.range(1..Sequence::MAX.get() + 2 - count),
    };
    (first, ops)
}

#[test]
fn decode_reads_back_what_encode_writes() {
    check_sized(
        "a batch decodes to the batch and first sequence number it was encoded from",
        300,
        random_batch,
        |(first, ops)| {
            let mut limits = Limits::default();
            limits.max_key_bytes = 300;
            let mut batch = WriteBatch::new(MAX_BATCH_BYTES, &limits);
            for (put, key, value) in ops {
                let op = if *put {
                    Op::Put { key, value }
                } else {
                    Op::Delete { key }
                };
                batch.push(op).map_err(|err| err.to_string())?;
            }
            let first = Sequence::new(*first).ok_or("first out of range")?;
            let encoded = batch.encode(first).map_err(|err| err.to_string())?;
            if encoded.len() != batch.encoded_len() {
                return Err(format!(
                    "{} bytes, not {}",
                    encoded.len(),
                    batch.encoded_len()
                ));
            }
            let (read_first, read) =
                WriteBatch::decode(&encoded, &limits).map_err(|err| err.to_string())?;
            if read_first != first || read != batch {
                return Err("decoded another batch".to_owned());
            }
            let ops_read: Vec<_> = read.iter().collect();
            let ops_written: Vec<_> = batch.iter().collect();
            if ops_read != ops_written || ops_read.len() != ops.len() {
                return Err("the operations differ".to_owned());
            }
            if read.encode(first).map_err(|err| err.to_string())? != encoded {
                return Err("encoded again to other bytes".to_owned());
            }
            Ok(())
        },
    );
}

#[test]
fn decode_never_panics_on_damaged_records() {
    check(
        "a record with a byte changed decodes, or fails with an error",
        500,
        |rng| {
            let (first, ops) = random_batch(rng, 4);
            let mut batch = WriteBatch::new(MAX_BATCH_BYTES, &Limits::default());
            for (put, key, value) in &ops {
                if *put {
                    batch.put(key, value).unwrap();
                } else {
                    batch.delete(key).unwrap();
                }
            }
            let mut encoded = batch.encode(seq(first)).unwrap();
            let at = usize::try_from(rng.range(0..encoded.len() as u64)).unwrap();
            encoded[at] ^= u8::try_from(rng.range(1..256)).unwrap();
            encoded
        },
        |damaged| {
            if let Ok((first, batch)) = WriteBatch::decode(damaged, &Limits::default()) {
                // Whatever decodes is canonical: it encodes to the same bytes.
                let again = batch.encode(first).map_err(|err| err.to_string())?;
                if &again != damaged {
                    return Err("a decoded record encodes to other bytes".to_owned());
                }
            }
            Ok(())
        },
    );
}
