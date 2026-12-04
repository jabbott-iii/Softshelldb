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

//! The mutations that turn a seed into a new input: bit flips, inserted
//! and deleted bytes, splices of two seeds, changed length fields, and
//! boundary integers ("The fuzzer" in `docs/subsystems/cli-and-tools.md`).
//!
//! Every choice comes from the [`Pcg32`] passed in, so the same generator
//! state makes the same input. No mutation makes an input longer than
//! [`MAX_INPUT_BYTES`], or makes one that is already longer longer still.

// Seeds are files, and a mutated input can hold anything: no index, slice,
// or length arithmetic here may panic on them.
#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

use std::ops::Range;

use softshell_core::bytes::{ByteReader, ByteWriter};
use softshell_core::rng::Pcg32;
use softshell_core::varint;

/// The longest input a mutation makes: 64 KiB, enough to nest past every
/// depth limit or to hold several records, while each input stays quick
/// to run.
pub(crate) const MAX_INPUT_BYTES: usize = 64 * 1024;

/// How many mutations one input gets: 1 to 16.
const MUTATIONS: Range<u64> = 1..17;

/// The most bytes one insertion or deletion adds or removes.
const MAX_CHUNK: usize = 64;

/// How far a changed length field moves, up or down: 1 to 16.
const DELTAS: Range<u64> = 1..17;

/// The widths of a fixed-width integer field, in bytes.
const WIDTHS: [usize; 4] = [1, 2, 4, 8];

/// Integers at the edges of the common field widths, of the integers an
/// `f64` holds exactly (2^53), and of `i64` and `u64`.
const BOUNDARIES: [u64; 18] = [
    0,
    1,
    0x7F,
    0x80,
    0xFF,
    0x100,
    0x7FFF,
    0x8000,
    0xFFFF,
    0x1_0000,
    0x7FFF_FFFF,
    0x8000_0000,
    0xFFFF_FFFF,
    0x1_0000_0000,
    0x20_0000_0000_0000,
    0x7FFF_FFFF_FFFF_FFFF,
    0x8000_0000_0000_0000,
    u64::MAX,
];

/// One kind of change to an input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mutation {
    /// Flip one bit.
    FlipBit,
    /// Insert 1 to 64 bytes: random ones, or a copy of a piece of the input.
    Insert,
    /// Delete 1 to 64 bytes.
    Delete,
    /// Join the start of the input to the end of a seed.
    Splice,
    /// Move an integer field up or down by a little.
    LengthField,
    /// Write one of the [`BOUNDARIES`].
    Boundary,
}

impl Mutation {
    const ALL: [Self; 6] = [
        Self::FlipBit,
        Self::Insert,
        Self::Delete,
        Self::Splice,
        Self::LengthField,
        Self::Boundary,
    ];
}

/// How a boundary integer is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Form {
    /// Over a fixed-width field.
    Fixed,
    /// Inserted as a varint.
    Varint,
    /// Inserted as decimal text, for text formats such as JSON.
    Text,
}

impl Form {
    const ALL: [Self; 3] = [Self::Fixed, Self::Varint, Self::Text];
}

/// The byte order of a fixed-width field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Order {
    Little,
    Big,
}

/// Writes the next input into `out`: a random seed with 1 to 16 random
/// mutations. With no seeds, the mutations start from an empty input.
pub(crate) fn next_input<S: AsRef<[u8]>>(rng: &mut Pcg32, seeds: &[S], out: &mut Vec<u8>) {
    out.clear();
    if let Some(seed) = pick(rng, seeds) {
        out.extend_from_slice(seed.as_ref());
    }
    for _ in 0..rng.range(MUTATIONS) {
        if let Some(&mutation) = pick(rng, &Mutation::ALL) {
            apply(rng, mutation, seeds, out);
        }
    }
}

fn apply<S: AsRef<[u8]>>(rng: &mut Pcg32, mutation: Mutation, seeds: &[S], input: &mut Vec<u8>) {
    match mutation {
        Mutation::FlipBit => flip_bit(rng, input),
        Mutation::Insert => insert_bytes(rng, input),
        Mutation::Delete => delete_bytes(rng, input),
        Mutation::Splice => {
            if let Some(seed) = pick(rng, seeds) {
                splice(rng, input, seed.as_ref());
            }
        }
        Mutation::LengthField => change_length_field(rng, input),
        Mutation::Boundary => write_boundary(rng, input),
    }
}

/// Flips one bit. An empty input stays empty.
fn flip_bit(rng: &mut Pcg32, input: &mut [u8]) {
    let at = below(rng, input.len());
    if let Some(byte) = input.get_mut(at) {
        // Rotating by a uniform `u32` picks each of the 8 bits equally.
        *byte ^= 1u8.rotate_left(rng.next_u32());
    }
}

/// Inserts 1 to 64 bytes at a random place: random bytes, or a copy of a
/// piece of the input, which repeats structure such as `[[` or a record
/// header.
fn insert_bytes(rng: &mut Pcg32, input: &mut Vec<u8>) {
    let len = between(rng, 1, MAX_CHUNK);
    let at = between(rng, 0, input.len());
    let bytes: Vec<u8> = if coin(rng) && !input.is_empty() {
        let start = below(rng, input.len());
        let end = start.saturating_add(len).min(input.len());
        input.get(start..end).unwrap_or_default().to_vec()
    } else {
        (0..len).map(|_| random_byte(rng)).collect()
    };
    insert(input, at, &bytes);
}

/// Deletes 1 to 64 bytes, never more than the input holds. An empty input
/// stays empty.
fn delete_bytes(rng: &mut Pcg32, input: &mut Vec<u8>) {
    let len = between(rng, 1, MAX_CHUNK.min(input.len()));
    let start = between(rng, 0, input.len().saturating_sub(len));
    if let Some(end) = start.checked_add(len)
        && end <= input.len()
    {
        input.drain(start..end);
    }
}

/// Cuts the input at a random place and appends the part of `seed` after
/// another, as much of it as fits.
fn splice(rng: &mut Pcg32, input: &mut Vec<u8>, seed: &[u8]) {
    let keep = between(rng, 0, input.len());
    let from = between(rng, 0, seed.len());
    input.truncate(keep);
    insert(input, keep, seed.get(from..).unwrap_or_default());
}

/// Moves an integer in the input up or down by 1 to 16, wrapping: a
/// varint, or a fixed-width field of 1, 2, 4, or 8 bytes in either byte
/// order. Where no canonical varint starts, a fixed-width field changes
/// instead.
fn change_length_field(rng: &mut Pcg32, input: &mut Vec<u8>) {
    let delta = delta(rng);
    if coin(rng) {
        let at = below(rng, input.len());
        if change_varint(input, at, delta) {
            return;
        }
    }
    change_fixed(rng, input, delta);
}

/// Replaces the canonical varint that starts at `at` with the varint of
/// its value plus `delta`, wrapping. Whether there was one to change, and
/// the result fit.
fn change_varint(input: &mut Vec<u8>, at: usize, delta: i64) -> bool {
    let Some(rest) = input.get(at..) else {
        return false;
    };
    let mut reader = ByteReader::new(rest);
    let Ok(value) = varint::read_u64(&mut reader) else {
        return false;
    };
    let len = reader.position();
    replace(
        input,
        at,
        len,
        &encode_varint(value.wrapping_add_signed(delta)),
    )
}

/// Adds `delta`, wrapping, to a fixed-width field at a random place. An
/// input shorter than the width picked is left alone.
fn change_fixed(rng: &mut Pcg32, input: &mut [u8], delta: i64) {
    let width = pick(rng, &WIDTHS).copied().unwrap_or(1);
    let order = order(rng);
    let at = between(rng, 0, input.len().saturating_sub(width));
    if let Some(field) = input.get_mut(at..at.saturating_add(width)) {
        let value = read_field(field, order).wrapping_add_signed(delta);
        write_field(field, order, value);
    }
}

/// Writes one of the [`BOUNDARIES`] at a random place: over a fixed-width
/// field in either byte order, or inserted as a varint or as decimal text,
/// with a minus sign half the time.
fn write_boundary(rng: &mut Pcg32, input: &mut Vec<u8>) {
    let value = pick(rng, &BOUNDARIES).copied().unwrap_or(0);
    let at = between(rng, 0, input.len());
    match pick(rng, &Form::ALL).copied().unwrap_or(Form::Text) {
        Form::Fixed => {
            let width = pick(rng, &WIDTHS).copied().unwrap_or(1);
            let mut field = vec![0; width];
            write_field(&mut field, order(rng), value);
            // Over the bytes at `at`, running past the end if too few remain.
            let len = width.min(input.len().saturating_sub(at));
            replace(input, at, len, &field);
        }
        Form::Varint => insert(input, at, &encode_varint(value)),
        Form::Text => {
            let sign = if coin(rng) { "-" } else { "" };
            insert(input, at, format!("{sign}{value}").as_bytes());
        }
    }
}

/// Inserts `bytes` at `at`, or as many of them as fit in
/// [`MAX_INPUT_BYTES`].
fn insert(input: &mut Vec<u8>, at: usize, bytes: &[u8]) {
    let room = MAX_INPUT_BYTES.saturating_sub(input.len());
    let bytes = bytes.get(..room.min(bytes.len())).unwrap_or_default();
    if at <= input.len() {
        input.splice(at..at, bytes.iter().copied());
    }
}

/// Replaces the `len` bytes at `at` with `bytes`, unless that would make
/// the input longer than both [`MAX_INPUT_BYTES`] and itself. Whether it
/// did.
fn replace(input: &mut Vec<u8>, at: usize, len: usize, bytes: &[u8]) -> bool {
    let Some(end) = at.checked_add(len).filter(|&end| end <= input.len()) else {
        return false;
    };
    let new_len = input.len().saturating_sub(len).saturating_add(bytes.len());
    if new_len > MAX_INPUT_BYTES.max(input.len()) {
        return false;
    }
    input.splice(at..end, bytes.iter().copied());
    true
}

/// Where a field of `width` bytes sits in the 8 bytes of a `u64` in
/// `order`.
fn field_range(order: Order, width: usize) -> Range<usize> {
    match order {
        Order::Little => 0..width,
        Order::Big => 8usize.saturating_sub(width)..8,
    }
}

/// The value of a field of up to 8 bytes in `order`; 0 for a wider one.
fn read_field(field: &[u8], order: Order) -> u64 {
    let mut bytes = [0; 8];
    if let Some(slot) = bytes.get_mut(field_range(order, field.len()))
        && slot.len() == field.len()
    {
        slot.copy_from_slice(field);
    }
    match order {
        Order::Little => u64::from_le_bytes(bytes),
        Order::Big => u64::from_be_bytes(bytes),
    }
}

/// Writes the low bytes of `value` into a field of up to 8 bytes in
/// `order`; a wider field is left alone.
fn write_field(field: &mut [u8], order: Order, value: u64) {
    let bytes = match order {
        Order::Little => value.to_le_bytes(),
        Order::Big => value.to_be_bytes(),
    };
    if let Some(slot) = bytes.get(field_range(order, field.len()))
        && slot.len() == field.len()
    {
        field.copy_from_slice(slot);
    }
}

/// The canonical varint of `value`.
fn encode_varint(value: u64) -> Vec<u8> {
    let mut writer = ByteWriter::new();
    varint::write_u64(&mut writer, value);
    writer.into_vec()
}

/// A uniform index in `0..n`; 0 when `n` is 0.
fn below(rng: &mut Pcg32, n: usize) -> usize {
    let n = u64::try_from(n).unwrap_or(u64::MAX);
    usize::try_from(rng.range(0..n)).unwrap_or(0)
}

/// A uniform value in `low..=high`; `low` when `high` is smaller.
fn between(rng: &mut Pcg32, low: usize, high: usize) -> usize {
    low.saturating_add(below(rng, high.saturating_sub(low).saturating_add(1)))
}

/// A uniformly chosen item; `None` when there are none.
fn pick<'a, T>(rng: &mut Pcg32, items: &'a [T]) -> Option<&'a T> {
    items.get(below(rng, items.len()))
}

fn coin(rng: &mut Pcg32) -> bool {
    rng.next_u32() & 1 == 1
}

fn random_byte(rng: &mut Pcg32) -> u8 {
    let [byte, ..] = rng.next_u32().to_le_bytes();
    byte
}

fn order(rng: &mut Pcg32) -> Order {
    if coin(rng) { Order::Little } else { Order::Big }
}

/// A move of 1 to 16, up or down.
fn delta(rng: &mut Pcg32) -> i64 {
    let size = i64::try_from(rng.range(DELTAS)).unwrap_or(1);
    if coin(rng) { size } else { size.wrapping_neg() }
}

#[cfg(test)]
mod tests {
    use softshell_core::testing::check;

    use super::*;

    /// 0 to `max` random bytes.
    fn random_bytes(rng: &mut Pcg32, max: usize) -> Vec<u8> {
        let len = between(rng, 0, max);
        (0..len).map(|_| random_byte(rng)).collect()
    }

    /// An input, and the seed of the generator that mutates it.
    fn case(rng: &mut Pcg32) -> (Vec<u8>, u64) {
        (random_bytes(rng, 200), rng.next_u64())
    }

    /// Whether `long` is `short` with one run of bytes inserted somewhere.
    fn is_one_insertion(short: &[u8], long: &[u8]) -> bool {
        if long.len() < short.len() {
            return false;
        }
        let prefix = short.iter().zip(long).take_while(|(a, b)| a == b).count();
        let suffix = short
            .iter()
            .rev()
            .zip(long.iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        prefix.saturating_add(suffix) >= short.len()
    }

    #[test]
    fn the_same_generator_state_makes_the_same_inputs() {
        let seeds = [b"{\"a\": [1, 2.5, null]}".to_vec(), vec![0x80, 0x01, 0xFF]];
        let run = |seed| {
            let mut rng = Pcg32::new(seed, 1);
            let mut out = Vec::new();
            (0..1_000)
                .map(|_| {
                    next_input(&mut rng, &seeds, &mut out);
                    out.clone()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(run(7), run(7));
        assert_ne!(run(7), run(8));
    }

    #[test]
    fn inputs_never_grow_past_the_limit_or_a_longer_seed() {
        let longest = MAX_INPUT_BYTES + 100;
        let seeds = [vec![b'x'; longest], b"[]".to_vec()];
        let mut rng = Pcg32::new(1, 2);
        let mut out = Vec::new();
        for _ in 0..2_000 {
            next_input(&mut rng, &seeds, &mut out);
            assert!(out.len() <= longest, "{}", out.len());
        }
    }

    #[test]
    fn with_no_seeds_mutations_start_from_an_empty_input() {
        let none: [Vec<u8>; 0] = [];
        let mut rng = Pcg32::new(3, 4);
        let mut out = vec![1, 2, 3];
        let mut nonempty = 0;
        for _ in 0..1_000 {
            next_input(&mut rng, &none, &mut out);
            // 16 mutations that each add at most 64 bytes.
            assert!(out.len() <= 16 * 64, "{}", out.len());
            nonempty += usize::from(!out.is_empty());
        }
        assert!(nonempty > 0);
    }

    #[test]
    fn flip_bit_flips_exactly_one_bit() {
        check("flip_bit flips one bit", 500, case, |(input, seed)| {
            let mut out = input.clone();
            flip_bit(&mut Pcg32::new(*seed, 0), &mut out);
            let flipped: u32 = input
                .iter()
                .zip(&out)
                .map(|(a, b)| (a ^ b).count_ones())
                .sum();
            let expected = u32::from(!input.is_empty());
            if out.len() == input.len() && flipped == expected {
                Ok(())
            } else {
                Err(format!("{flipped} bits flipped: {out:?}"))
            }
        });
    }

    #[test]
    fn insert_adds_1_to_64_bytes_in_one_place() {
        check("insert_bytes adds one run", 500, case, |(input, seed)| {
            let mut out = input.clone();
            insert_bytes(&mut Pcg32::new(*seed, 0), &mut out);
            let added = out.len().checked_sub(input.len());
            if matches!(added, Some(1..=64)) && is_one_insertion(input, &out) {
                Ok(())
            } else {
                Err(format!("{added:?} bytes added: {out:?}"))
            }
        });
    }

    #[test]
    fn insert_stops_at_the_limit() {
        let mut rng = Pcg32::new(5, 6);
        let mut full = vec![0; MAX_INPUT_BYTES];
        insert_bytes(&mut rng, &mut full);
        assert_eq!(full.len(), MAX_INPUT_BYTES);
        let mut nearly = vec![0; MAX_INPUT_BYTES - 3];
        for _ in 0..3 {
            insert_bytes(&mut rng, &mut nearly);
        }
        assert_eq!(nearly.len(), MAX_INPUT_BYTES);
    }

    #[test]
    fn delete_removes_1_to_64_bytes_from_one_place() {
        check(
            "delete_bytes removes one run",
            500,
            case,
            |(input, seed)| {
                let mut out = input.clone();
                delete_bytes(&mut Pcg32::new(*seed, 0), &mut out);
                let removed = input.len().checked_sub(out.len());
                let ok = if input.is_empty() {
                    out.is_empty()
                } else {
                    matches!(removed, Some(1..=64)) && is_one_insertion(&out, input)
                };
                if ok {
                    Ok(())
                } else {
                    Err(format!("{removed:?} bytes removed: {out:?}"))
                }
            },
        );
    }

    #[test]
    fn splice_joins_a_start_of_the_input_to_an_end_of_the_seed() {
        let generate = |rng: &mut Pcg32| {
            (
                random_bytes(rng, 200),
                random_bytes(rng, 200),
                rng.next_u64(),
            )
        };
        check(
            "splice joins two pieces",
            500,
            generate,
            |(input, other, seed)| {
                let mut out = input.clone();
                splice(&mut Pcg32::new(*seed, 0), &mut out, other);
                let joined = (0..=input.len().min(out.len())).any(|keep| {
                    out.split_at_checked(keep).is_some_and(|(head, tail)| {
                        input.starts_with(head) && other.ends_with(tail)
                    })
                });
                if joined {
                    Ok(())
                } else {
                    Err(format!("{out:?}"))
                }
            },
        );
    }

    #[test]
    fn a_varint_moves_by_the_delta_and_may_change_length() {
        let mut input = vec![b'a', 0x05, b'z'];
        assert!(change_varint(&mut input, 1, 3));
        assert_eq!(input, [b'a', 0x08, b'z']);
        assert!(change_varint(&mut input, 1, 120));
        assert_eq!(input, [b'a', 0x80, 0x01, b'z']);
        assert!(change_varint(&mut input, 1, -1));
        assert_eq!(input, [b'a', 0x7F, b'z']);
        let mut zero = vec![0x00];
        assert!(change_varint(&mut zero, 0, -1));
        assert_eq!(
            zero,
            [0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01]
        );
    }

    #[test]
    fn no_varint_changes_where_none_starts_or_none_fits() {
        // Overlong, cut short, at the end, and in an empty input.
        for (bytes, at) in [
            (vec![0x80, 0x00], 0),
            (vec![b'a', 0x80], 1),
            (vec![0x01], 1),
            (vec![], 0),
        ] {
            let mut input = bytes.clone();
            assert!(!change_varint(&mut input, at, 1), "{bytes:?} at {at}");
            assert_eq!(input, bytes);
        }
        // 0 - 1 wraps to a 10-byte varint, which a full input has no room for.
        let mut full = vec![0x00; MAX_INPUT_BYTES];
        assert!(!change_varint(&mut full, 0, -1));
        assert_eq!(full, vec![0x00; MAX_INPUT_BYTES]);
    }

    #[test]
    fn fixed_fields_read_and_write_in_both_byte_orders() {
        assert_eq!(read_field(&[0x01, 0x02], Order::Little), 0x0201);
        assert_eq!(read_field(&[0x01, 0x02], Order::Big), 0x0102);
        let mut field = [0xFF, 0xFF];
        let value = read_field(&field, Order::Little).wrapping_add(1);
        write_field(&mut field, Order::Little, value);
        assert_eq!(field, [0x00, 0x00]);
        let mut field = [0x00, 0xFF];
        write_field(&mut field, Order::Big, 0x0100);
        assert_eq!(field, [0x01, 0x00]);
        let mut eight = [0; 8];
        write_field(&mut eight, Order::Big, 0x0102_0304_0506_0708);
        assert_eq!(eight, [1, 2, 3, 4, 5, 6, 7, 8]);
        // A field wider than a `u64` is neither read nor written.
        let mut nine = [0xAA; 9];
        assert_eq!(read_field(&nine, Order::Big), 0);
        write_field(&mut nine, Order::Little, u64::MAX);
        assert_eq!(nine, [0xAA; 9]);
    }

    #[test]
    fn a_fixed_field_change_keeps_the_length_and_spans_at_most_8_bytes() {
        check(
            "change_fixed changes one field",
            500,
            case,
            |(input, seed)| {
                let mut rng = Pcg32::new(*seed, 0);
                let mut out = input.clone();
                let delta = delta(&mut rng);
                change_fixed(&mut rng, &mut out, delta);
                let changed: Vec<usize> = input
                    .iter()
                    .zip(&out)
                    .enumerate()
                    .filter(|(_, (a, b))| a != b)
                    .map(|(i, _)| i)
                    .collect();
                let span = match (changed.first(), changed.last()) {
                    (Some(first), Some(last)) => last.saturating_sub(*first).saturating_add(1),
                    _ => 0,
                };
                // A field always changes, unless the input is shorter than its width.
                if out.len() == input.len() && span <= 8 && (span > 0 || input.len() < 8) {
                    Ok(())
                } else {
                    Err(format!("{span} bytes changed: {out:?}"))
                }
            },
        );
    }

    #[test]
    fn writes_a_boundary_integer_in_one_of_its_forms() {
        let mut forms: Vec<Vec<u8>> = Vec::new();
        for value in BOUNDARIES {
            forms.push(encode_varint(value));
            forms.push(value.to_string().into_bytes());
            forms.push(format!("-{value}").into_bytes());
            for width in WIDTHS {
                for order in [Order::Little, Order::Big] {
                    let mut field = vec![0; width];
                    write_field(&mut field, order, value);
                    forms.push(field);
                }
            }
        }
        // No form is in the input before the mutation.
        let input = b"abc";
        for seed in 0..300 {
            let mut out = input.to_vec();
            write_boundary(&mut Pcg32::new(seed, 0), &mut out);
            let found = forms
                .iter()
                .any(|form| out.windows(form.len()).any(|w| w == form.as_slice()));
            assert!(found, "seed {seed}: {out:?}");
        }
    }

    #[test]
    fn no_mutation_grows_a_full_input_or_a_longer_one() {
        let seeds = [vec![7; 100]];
        let longer = MAX_INPUT_BYTES + 10;
        for mutation in Mutation::ALL {
            let mut rng = Pcg32::new(11, 12);
            for _ in 0..100 {
                let mut full = vec![b'1'; MAX_INPUT_BYTES];
                apply(&mut rng, mutation, &seeds, &mut full);
                assert!(
                    full.len() <= MAX_INPUT_BYTES,
                    "{mutation:?}: {}",
                    full.len()
                );
                let mut over = vec![b'1'; longer];
                apply(&mut rng, mutation, &seeds, &mut over);
                assert!(over.len() <= longer, "{mutation:?}: {}", over.len());
            }
        }
    }
}
