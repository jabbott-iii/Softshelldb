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

use std::error::Error as _;
use std::fmt;

use softshell_core::bytes::ByteWriter;
use softshell_core::error::{Chain, Context, CoreError};
use softshell_core::limits::Limits;
use softshell_core::rng::Pcg32;
use softshell_core::testing::check_sized;
use softshell_core::varint;

use super::*;

use SlzErrorKind as K;

fn defaults() -> Limits {
    Limits::default()
}

/// The default limits, with `max_decompressed_bytes` set to `max`.
fn limit(max: usize) -> Limits {
    let mut limits = Limits::default();
    limits.max_decompressed_bytes = max;
    limits
}

fn varint_bytes(n: u64) -> Vec<u8> {
    let mut w = ByteWriter::new();
    varint::write_u64(&mut w, n);
    w.into_vec()
}

/// The parts of a stream, joined.
fn stream(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

/// The most bytes `compress` may write for `n` bytes of input.
fn bound(n: usize) -> usize {
    n + n / 128 + 12
}

/// Asserts that `result` is the error `kind` at `offset`.
#[track_caller]
fn assert_error<T: fmt::Debug>(result: Result<T, SlzError>, offset: u64, kind: &SlzErrorKind) {
    let err = result.unwrap_err();
    assert_eq!((err.offset(), err.kind()), (offset, kind), "{err}");
}

/// Asserts that `input` is [`SlzErrorKind::Malformed`] at the offset of
/// `error`, which happened while `doing`.
#[track_caller]
fn assert_malformed(input: &[u8], doing: &'static str, error: CoreError) {
    let offset = error.offset().unwrap();
    assert_error(
        decompress(input, defaults()),
        offset,
        &K::Malformed(Context::new(doing, error)),
    );
}

/// The bytes 0, 1, 2, … up to `n`: no four of them repeat, so they hold no
/// match.
fn distinct(n: u8) -> Vec<u8> {
    (0..n).collect()
}

#[test]
fn compresses_each_kind_of_sequence_as_the_spec_lays_out() {
    let a = |n: usize| vec![b'a'; n];
    let cases: Vec<(&str, Vec<u8>, Vec<u8>)> = vec![
        ("empty", Vec::new(), vec![0x00, 0x00]),
        ("one literal", a(1), vec![0x01, 0x10, b'a']),
        (
            "14 literals",
            distinct(14),
            stream(&[&[0x0E, 0xE0], &distinct(14)]),
        ),
        (
            "15 literals, with a varint of 0",
            distinct(15),
            stream(&[&[0x0F, 0xF0, 0x00], &distinct(15)]),
        ),
        (
            "143 literals, with a two-byte varint",
            distinct(143),
            stream(&[&[0x8F, 0x01, 0xF0, 0x80, 0x01], &distinct(143)]),
        ),
        (
            "a match of 4 at offset 4",
            b"abcdabcd".to_vec(),
            stream(&[&[0x08, 0x40], b"abcd", &[0x04, 0x00, 0x00]]),
        ),
        (
            "a match of 4 that overlaps its own output",
            a(5),
            vec![0x05, 0x10, b'a', 0x01, 0x00, 0x00],
        ),
        (
            "a match of 18",
            a(19),
            vec![0x13, 0x1E, b'a', 0x01, 0x00, 0x00],
        ),
        (
            "a match of 19, with a varint of 0",
            a(20),
            vec![0x14, 0x1F, b'a', 0x01, 0x00, 0x00, 0x00],
        ),
        (
            "a match of 147, with a two-byte varint",
            a(148),
            vec![0x94, 0x01, 0x1F, b'a', 0x01, 0x00, 0x80, 0x01, 0x00],
        ),
        (
            "15 literals, then a match",
            stream(&[&distinct(15), &[0, 1, 2, 3]]),
            stream(&[&[0x13, 0xF0, 0x00], &distinct(15), &[0x0F, 0x00, 0x00]]),
        ),
    ];
    for (name, input, expected) in cases {
        let compressed = compress(&input);
        assert_eq!(compressed, expected, "{name}");
        assert_eq!(
            decompress(&compressed, limit(input.len())),
            Ok(input),
            "{name}"
        );
    }
}

#[test]
fn decompresses_streams_another_encoder_could_write() {
    let cases: [(&str, Vec<u8>, &[u8]); 4] = [
        (
            "a match at offset 2 that overlaps its own output",
            vec![0x06, 0x20, b'a', b'b', 0x02, 0x00, 0x00],
            b"ababab",
        ),
        (
            "a match at offset 3, longer than the bytes it starts from",
            vec![0x0B, 0x34, b'a', b'b', b'c', 0x03, 0x00, 0x00],
            b"abcabcabcab",
        ),
        (
            "two matches in a row, the second from the first's output",
            vec![0x0A, 0x20, b'a', b'b', 0x01, 0x00, 0x00, 0x06, 0x00, 0x00],
            b"abbbbbabbb",
        ),
        (
            "a match, then a last sequence of two literals",
            vec![0x09, 0x30, b'x', b'y', b'z', 0x03, 0x00, 0x20, b'!', b'?'],
            b"xyzxyzx!?",
        ),
    ];
    for (name, input, expected) in cases {
        assert_eq!(
            decompress(&input, defaults()).as_deref(),
            Ok(expected),
            "{name}"
        );
    }
}

#[test]
fn the_declared_length_is_checked_against_the_limit() {
    let data = vec![7; 100];
    let compressed = compress(&data);
    assert_eq!(decompress(&compressed, limit(100)), Ok(data));
    assert_error(
        decompress(&compressed, limit(99)),
        0,
        &K::TooLarge {
            max: 99,
            found: 100,
        },
    );
    assert_eq!(decompress(&[0x00, 0x00], limit(0)), Ok(Vec::new()));
    assert_error(
        decompress(&[0x01, 0x10, b'a'], limit(0)),
        0,
        &K::TooLarge { max: 0, found: 1 },
    );
}

#[test]
fn the_declared_length_is_checked_before_anything_after_it() {
    let max = defaults().max_decompressed_bytes;
    let found = u64::try_from(max).unwrap() + 1;
    for tail in [&[][..], &[0xFF], &[0x10, b'a', 0x00, 0x00]] {
        let input = stream(&[&varint_bytes(found), tail]);
        assert_error(
            decompress(&input, defaults()),
            0,
            &K::TooLarge { max, found },
        );
    }
    assert_error(
        decompress(&varint_bytes(u64::MAX), defaults()),
        0,
        &K::TooLarge {
            max,
            found: u64::MAX,
        },
    );
}

#[test]
fn a_stream_expands_up_to_the_limit() {
    // One literal, then one match that repeats it to 1 MiB: 11 bytes, with
    // the declared length and the match's varint three bytes each.
    let len = 1 << 20;
    let input = stream(&[
        &varint_bytes(len),
        &[0x1F, b'z', 0x01, 0x00],
        &varint_bytes(len - 1 - 19),
        &[0x00],
    ]);
    assert_eq!(input.len(), 11);
    let len = usize::try_from(len).unwrap();
    assert_eq!(decompress(&input, limit(len)), Ok(vec![b'z'; len]));
    assert_error(
        decompress(&input, limit(len - 1)),
        0,
        &K::TooLarge {
            max: len - 1,
            found: 1 << 20,
        },
    );
}

#[test]
fn rejects_an_offset_before_the_start_of_the_output() {
    for offset in [2, 3, 0x100, u16::MAX] {
        let [low, high] = offset.to_le_bytes();
        assert_error(
            decompress(&[0x05, 0x10, b'a', low, high, 0x00], defaults()),
            3,
            &K::OffsetOutOfRange {
                offset,
                produced: 1,
            },
        );
    }
    // The output so far counts every sequence before the match.
    assert_error(
        decompress(
            &[0x0A, 0x20, b'a', b'b', 0x01, 0x00, 0x00, 0x07, 0x00, 0x00],
            defaults(),
        ),
        7,
        &K::OffsetOutOfRange {
            offset: 7,
            produced: 6,
        },
    );
}

#[test]
fn rejects_an_offset_of_zero() {
    assert_error(
        decompress(&[0x05, 0x10, b'a', 0x00, 0x00, 0x00], defaults()),
        3,
        &K::OffsetOutOfRange {
            offset: 0,
            produced: 1,
        },
    );
}

#[test]
fn rejects_literals_past_the_end_of_the_output() {
    assert_error(
        decompress(&[0x02, 0x30, b'a', b'b', b'c'], defaults()),
        1,
        &K::LiteralsPastEnd {
            found: 3,
            remaining: 2,
        },
    );
    // After a match completes the output, only an empty sequence is left.
    assert_error(
        decompress(&[0x05, 0x10, b'a', 0x01, 0x00, 0x10, b'b'], defaults()),
        5,
        &K::LiteralsPastEnd {
            found: 1,
            remaining: 0,
        },
    );
    // A length in a varint is checked before the literals are read.
    assert_error(
        decompress(&[0x10, 0xF0, 0x02], defaults()),
        1,
        &K::LiteralsPastEnd {
            found: 17,
            remaining: 16,
        },
    );
    let input = stream(&[&[0x10, 0xF0], &varint_bytes(u64::MAX)]);
    assert_error(
        decompress(&input, defaults()),
        1,
        &K::LiteralsPastEnd {
            found: u64::MAX,
            remaining: 16,
        },
    );
}

#[test]
fn rejects_a_match_past_the_end_of_the_output() {
    assert_error(
        decompress(&[0x05, 0x11, b'a', 0x01, 0x00], defaults()),
        1,
        &K::MatchPastEnd {
            found: 5,
            remaining: 4,
        },
    );
    assert_error(
        decompress(&[0x14, 0x1F, b'a', 0x01, 0x00, 0x01], defaults()),
        1,
        &K::MatchPastEnd {
            found: 20,
            remaining: 19,
        },
    );
    let input = stream(&[&[0x14, 0x1F, b'a', 0x01, 0x00], &varint_bytes(u64::MAX)]);
    assert_error(
        decompress(&input, defaults()),
        1,
        &K::MatchPastEnd {
            found: u64::MAX,
            remaining: 19,
        },
    );
}

#[test]
fn rejects_a_match_in_the_last_sequence() {
    for low in 1..=15 {
        assert_error(
            decompress(&[0x01, 0x10 | low, b'a'], defaults()),
            1,
            &K::MatchInLastSequence,
        );
        assert_error(
            decompress(&[0x05, 0x10, b'a', 0x01, 0x00, low], defaults()),
            5,
            &K::MatchInLastSequence,
        );
    }
}

#[test]
fn rejects_bytes_after_the_last_sequence() {
    let doing = "checking that the stream ends after its last sequence";
    assert_malformed(
        &[0x01, 0x10, b'a', 0x00],
        doing,
        CoreError::TrailingBytes {
            offset: 3,
            count: 1,
        },
    );
    assert_malformed(
        &[0x00, 0x00, 0x00, 0x00],
        doing,
        CoreError::TrailingBytes {
            offset: 2,
            count: 2,
        },
    );
}

#[test]
fn rejects_input_that_ends_early() {
    let end = |offset, needed, available| CoreError::UnexpectedEnd {
        offset,
        needed,
        available,
    };
    let cases: [(&[u8], &str, CoreError); 6] = [
        (&[], "reading the decompressed length", end(0, 1, 0)),
        (&[0x80], "reading the decompressed length", end(0, 2, 1)),
        (&[0x05], "reading a token", end(1, 1, 0)),
        (&[0x05, 0x50, b'a', b'b'], "reading literals", end(2, 5, 2)),
        (
            &[0x05, 0x10, b'a', 0x01],
            "reading a match offset",
            end(3, 2, 1),
        ),
        (
            &[0x14, 0x1F, b'a', 0x01, 0x00],
            "reading a match length",
            end(5, 1, 0),
        ),
    ];
    for (input, doing, error) in cases {
        assert_malformed(input, doing, error);
    }
    assert_malformed(&[0x10, 0xF0], "reading a literal length", end(2, 1, 0));
}

#[test]
fn every_truncation_is_an_unexpected_end() {
    // 143 literals and a match of 147, each with a two-byte varint, after
    // a two-byte declared length.
    let mut data = distinct(143);
    data.extend_from_within(..147.min(data.len()));
    data.extend_from_within(..4);
    let compressed = compress(&data);
    assert_eq!(
        compressed,
        stream(&[
            &[0xA2, 0x02, 0xFF, 0x80, 0x01],
            &distinct(143),
            &[0x8F, 0x00, 0x80, 0x01, 0x00],
        ])
    );
    for len in 0..compressed.len() {
        let err = decompress(&compressed[..len], defaults()).unwrap_err();
        let K::Malformed(context) = err.kind() else {
            panic!("{len}: {err}");
        };
        assert!(
            matches!(context.error(), CoreError::UnexpectedEnd { .. }),
            "{len}: {err}"
        );
        assert!(err.offset() <= len as u64, "{len}: {err}");
    }
}

#[test]
fn rejects_varints_that_are_not_canonical() {
    let non_minimal = |offset| CoreError::VarintNonMinimal { offset };
    assert_malformed(
        &[0x80, 0x00, 0x00, 0x00],
        "reading the decompressed length",
        non_minimal(0),
    );
    assert_malformed(
        &stream(&[&[0x0F, 0xF0, 0x80, 0x00], &distinct(15)]),
        "reading a literal length",
        non_minimal(2),
    );
    assert_malformed(
        &[0x14, 0x1F, b'a', 0x01, 0x00, 0x80, 0x00, 0x00],
        "reading a match length",
        non_minimal(5),
    );
    assert_malformed(
        &[0xFF; 11],
        "reading the decompressed length",
        CoreError::VarintOverlong {
            offset: 0,
            bits: 64,
        },
    );
}

#[test]
fn matches_reach_back_at_most_65_535_bytes() {
    // "SLZ!", zeros, and "SLZ!" again: the zeros are one match at offset
    // 1, and the second "SLZ!" is a match at offset 65,535 when it starts
    // 65,535 bytes after the first.
    let marked = |zeros: usize| {
        let mut data = b"SLZ!".to_vec();
        data.resize(4 + zeros, 0);
        data.extend_from_slice(b"SLZ!");
        data
    };
    let reachable = marked(65_531);
    let compressed = compress(&reachable);
    assert_eq!(
        compressed,
        stream(&[
            &varint_bytes(65_539),
            &[0x5F],
            b"SLZ!\0",
            &[0x01, 0x00],
            &varint_bytes(65_530 - 19),
            &[0x00, 0xFF, 0xFF, 0x00],
        ])
    );
    assert_eq!(decompress(&compressed, defaults()), Ok(reachable));

    // One byte further, the second "SLZ!" is literals.
    let unreachable = marked(65_532);
    let compressed = compress(&unreachable);
    assert_eq!(
        compressed,
        stream(&[
            &varint_bytes(65_540),
            &[0x5F],
            b"SLZ!\0",
            &[0x01, 0x00],
            &varint_bytes(65_531 - 19),
            &[0x40],
            b"SLZ!",
        ])
    );
    assert_eq!(decompress(&compressed, defaults()), Ok(unreachable));
}

#[test]
fn errors_name_the_offset_and_never_the_input() {
    let message = |input: &[u8], limits| decompress(input, limits).unwrap_err().to_string();
    assert_eq!(
        message(&compress(&[b'Q'; 100]), limit(99)),
        "SLZ at offset 0: a declared length of 100 is over the limit of 99"
    );
    assert_eq!(
        message(&[0x02, 0x30, b'Q', b'Q', b'Q'], defaults()),
        "SLZ at offset 1: a literal length of 3 runs past the declared length, with 2 left to produce"
    );
    assert_eq!(
        message(&[0x05, 0x10, b'Q', 0x02, 0x00, 0x00], defaults()),
        "SLZ at offset 3: match offset 2 is outside the output, whose length so far is 1"
    );
    assert_eq!(
        message(&[0x05, 0x11, b'Q', 0x01, 0x00], defaults()),
        "SLZ at offset 1: a match length of 5 runs past the declared length, with 4 left to produce"
    );
    assert_eq!(
        message(&[0x01, 0x11, b'Q'], defaults()),
        "SLZ at offset 1: the sequence that completes the output gives a match length; the last \
         sequence holds literals only"
    );
    assert_eq!(
        message(&[0x05, 0x10, b'Q'], defaults()),
        "SLZ at offset 3: the bytes are malformed"
    );
}

#[test]
fn errors_chain_to_their_cause() {
    let err = decompress(&[0x01, 0x10, b'a', 0x00], defaults()).unwrap_err();
    assert_eq!(
        Chain::new(&err).to_string(),
        "SLZ at offset 3: the bytes are malformed: while checking that the stream ends after its \
         last sequence: 1 unexpected trailing byte at offset 3"
    );
    // One of each kind but `Malformed`, in the order the enum lists them.
    for result in [
        decompress(&[0x05, 0x10, b'a', 0x01, 0x00, 0x00], limit(4)),
        decompress(&[0x02, 0x30, b'a', b'b', b'c'], defaults()),
        decompress(&[0x05, 0x10, b'a', 0x02, 0x00, 0x00], defaults()),
        decompress(&[0x05, 0x11, b'a', 0x01, 0x00], defaults()),
        decompress(&[0x01, 0x11, b'a'], defaults()),
    ] {
        let err = result.unwrap_err();
        assert!(err.source().is_none(), "{err}");
    }
}

/// Bytes to compress, of one of five shapes, longer as `size` grows: random
/// bytes, a short pattern repeated, a small alphabet, words, and copies of
/// earlier slices from up to 70,000 bytes back, so some reach past the
/// 65,535 bytes a match can.
fn data(rng: &mut Pcg32, size: u32) -> Vec<u8> {
    let size = u64::from(size);
    let byte = |rng: &mut Pcg32| rng.next_u32().to_le_bytes()[0];
    let len =
        |rng: &mut Pcg32, scale: u64| usize::try_from(rng.range(0..size * scale + 1)).unwrap();
    let mut data = Vec::new();
    match rng.range(0..5) {
        0 => {
            let n = len(rng, 64);
            data.extend((0..n).map(|_| byte(rng)));
        }
        1 => {
            let pattern: Vec<u8> = (0..rng.range(1..9)).map(|_| byte(rng)).collect();
            let n = len(rng, 700);
            data.extend(pattern.iter().cycle().take(n));
        }
        2 => {
            let symbols = rng.range(2..5);
            let n = len(rng, 64);
            data.extend((0..n).map(|_| b'a' + u8::try_from(rng.range(0..symbols)).unwrap()));
        }
        3 => {
            let words: Vec<Vec<u8>> = (0..rng.range(1..12))
                .map(|_| {
                    (0..rng.range(1..10))
                        .map(|_| b'a' + byte(rng) % 26)
                        .collect()
                })
                .collect();
            let n = len(rng, 64);
            while data.len() < n {
                let word = &words[usize::try_from(rng.range(0..words.len() as u64)).unwrap()];
                data.extend_from_slice(word);
                data.push(b' ');
            }
        }
        _ => {
            let n = len(rng, 1000);
            while data.len() < n {
                if data.is_empty() || rng.range(0..3) == 0 {
                    let fresh = rng.range(1..64);
                    data.extend((0..fresh).map(|_| byte(rng)));
                } else {
                    let back = usize::try_from(rng.range(1..70_001))
                        .unwrap()
                        .min(data.len());
                    let start = data.len() - back;
                    let copy = usize::try_from(rng.range(1..300)).unwrap();
                    for i in 0..copy {
                        data.push(data[start + i]);
                    }
                }
            }
        }
    }
    data
}

#[test]
fn slz_round_trips() {
    check_sized(
        "SLZ round-trips under the exact limit, and one less fails",
        1000,
        data,
        |data| {
            let compressed = compress(data);
            if compressed.len() > bound(data.len()) {
                return Err(format!(
                    "{} bytes compress to {}, over the bound of {}",
                    data.len(),
                    compressed.len(),
                    bound(data.len())
                ));
            }
            if compress(data) != compressed {
                return Err("two calls compress the input differently".to_owned());
            }
            let back = decompress(&compressed, limit(data.len()))
                .map_err(|e| format!("{e} with a limit of {}", data.len()))?;
            if back != *data {
                return Err("the stream decompresses to other bytes".to_owned());
            }
            if let Some(max) = data.len().checked_sub(1) {
                let found = data.len() as u64;
                let err = decompress(&compressed, limit(max)).err();
                if err.as_ref().map(|e| (e.offset(), e.kind()))
                    != Some((0, &K::TooLarge { max, found }))
                {
                    return Err(format!("with a limit of {max}: {err:?}"));
                }
            }
            Ok(())
        },
    );
}

#[test]
fn growth_stays_within_the_bound() {
    let mut rng = Pcg32::new(0x51A2, 3);
    let mut random = vec![0; 100_000];
    random.fill_with(|| rng.next_u32().to_le_bytes()[0]);
    // Long literal runs, each followed by the shortest match, cost the
    // most per byte: a token, a two-byte varint, and an offset.
    let mut runs = Vec::new();
    for _ in 0..500 {
        runs.extend((0..143).map(|_| rng.next_u32().to_le_bytes()[0]));
        runs.extend_from_slice(b"\x01\x02\x03\x04");
    }
    for data in [random, runs] {
        let compressed = compress(&data);
        assert!(
            compressed.len() <= bound(data.len()),
            "{} bytes compress to {}",
            data.len(),
            compressed.len()
        );
        assert_eq!(decompress(&compressed, defaults()), Ok(data));
    }
}
