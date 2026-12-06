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

//! Bloom filters: the part of an SST file that tells a lookup it can skip
//! the file, because the key it wants is definitely not there (format
//! version 1, with the SST format).
//!
//! A bloom filter is an array of `m` bits. Adding a key sets
//! [`PROBES`] of them, at positions its hash picks; a key is "maybe
//! present" when all of its positions are set, and definitely absent when
//! any is clear. So it never misses a key that was added (no false
//! negatives), and with [`BITS_PER_KEY`] bits per key it wrongly says
//! "maybe" for about 0.8% of other keys (false positives).
//!
//! The hash is part of the file format, and changing it is a format
//! change:
//!
//! ```text
//! h       = mix64(fnv1a64(user_key))     mix64 is SplitMix64's finalizer
//! probe i = (low32(h) + i × high32(h)) mod m,  for i = 0, 1, …, 6
//! ```
//!
//! The sum is computed exactly, in 64 bits, where it can't overflow. Bit
//! `b` of the filter is bit `b mod 8` of byte `b / 8`, counting from the
//! least significant bit. A filter for `n` keys has
//! `m = 8 × ceil(max(10 × n, 64) / 8)` bits: the minimum of 64 keeps the
//! false-positive rate of a filter for a few keys near the rest.

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

use std::fmt;

use softshell_core::hash::fnv1a64;

/// The bits a filter gives each key it holds.
pub const BITS_PER_KEY: usize = 10;

/// The bits each key sets, and each lookup tests.
pub const PROBES: u64 = 7;

/// The fewest bits a filter has.
const MIN_BITS: usize = 64;

/// SplitMix64's finalizer (Stafford's "Mix13"): a bijection on 64-bit
/// words in which each input bit affects every output bit. FNV-1a alone
/// leaves its high bits poorly mixed for short keys.
const fn mix64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// The hash that picks a key's bits.
fn hash(user_key: &[u8]) -> u64 {
    mix64(fnv1a64(user_key))
}

/// The bit positions that `hash` picks in a filter of `bits` bits, which
/// is at least 1.
fn probes(hash: u64, bits: u64) -> impl Iterator<Item = u64> {
    let low = hash & 0xFFFF_FFFF;
    let high = hash >> 32;
    // `low + i × high` is below 7 × 2^32, so it fits in 64 bits, and
    // `bits` is at least 1, so the remainder never divides by zero.
    (0..PROBES).map(move |i| {
        low.wrapping_add(i.wrapping_mul(high))
            .checked_rem(bits)
            .unwrap_or(0)
    })
}

/// The byte and the mask of bit `bit`.
fn locate(bit: u64) -> (usize, u8) {
    // A filter's bits number at most 8 × its length, a `usize`, so the
    // byte index fits.
    let byte = usize::try_from(bit >> 3).unwrap_or(usize::MAX);
    (byte, 1 << (bit & 7))
}

/// Collects the user keys of one SST file and builds its filter.
///
/// Add each distinct user key once: a key added twice is held once, but
/// counts twice toward the filter's size.
///
/// ```
/// use softshell_storage::bloom::{BloomFilter, FilterBuilder};
///
/// let mut builder = FilterBuilder::new();
/// builder.add(b"shell");
/// builder.add(b"tide");
/// let filter = BloomFilter::new(builder.finish()).ok_or("empty filter")?;
/// assert_eq!(filter.as_bytes().len(), 8); // the 64-bit minimum
/// assert!(filter.may_contain(b"shell"));
/// assert!(filter.may_contain(b"tide"));
/// # Ok::<(), &str>(())
/// ```
#[derive(Clone, Default)]
pub struct FilterBuilder {
    /// The hash of each key added.
    hashes: Vec<u64>,
}

impl FilterBuilder {
    /// A builder holding no keys.
    #[must_use]
    pub const fn new() -> Self {
        Self { hashes: Vec::new() }
    }

    /// Adds `user_key`.
    pub fn add(&mut self, user_key: &[u8]) {
        self.hashes.push(hash(user_key));
    }

    /// The number of keys added.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.hashes.len()
    }

    /// Whether no key was added.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.hashes.is_empty()
    }

    /// The filter's bytes: `ceil(max(10 × n, 64) / 8)` of them for `n`
    /// keys, with every key's bits set. A builder with no keys gives the
    /// 64-bit minimum, all clear.
    #[must_use]
    pub fn finish(&self) -> Vec<u8> {
        let bits = self.hashes.len().saturating_mul(BITS_PER_KEY).max(MIN_BITS);
        let mut filter = vec![0; bits.div_ceil(8)];
        // The length is at least 8, so this has at least 64 bits.
        let bits = u64::try_from(filter.len())
            .unwrap_or(u64::MAX)
            .saturating_mul(8);
        for &hash in &self.hashes {
            for bit in probes(hash, bits) {
                let (byte, mask) = locate(bit);
                if let Some(slot) = filter.get_mut(byte) {
                    *slot |= mask;
                }
            }
        }
        filter
    }
}

impl fmt::Debug for FilterBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FilterBuilder")
            .field("keys", &self.hashes.len())
            .finish()
    }
}

/// A bloom filter read from an SST file: answers whether a user key may be
/// in the file.
#[derive(Clone, PartialEq, Eq)]
pub struct BloomFilter {
    /// The bit array, at least one byte.
    bits: Vec<u8>,
}

impl BloomFilter {
    /// The filter whose bit array is `bits`, as [`FilterBuilder::finish`]
    /// writes it, or `None` when `bits` is empty, which holds no bit to
    /// probe.
    ///
    /// Any other length is a filter: the format fixes the hash and the
    /// probes, not the size.
    #[must_use]
    pub fn new(bits: Vec<u8>) -> Option<Self> {
        if bits.is_empty() {
            None
        } else {
            Some(Self { bits })
        }
    }

    /// Whether `user_key` may be in the file: `false` means it is
    /// definitely not, and `true` that the file must be read to know.
    #[must_use]
    pub fn may_contain(&self, user_key: &[u8]) -> bool {
        let bits = u64::try_from(self.bits.len())
            .unwrap_or(u64::MAX)
            .saturating_mul(8);
        probes(hash(user_key), bits).all(|bit| {
            let (byte, mask) = locate(bit);
            self.bits.get(byte).is_some_and(|&slot| slot & mask != 0)
        })
    }

    /// The bit array.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bits
    }
}

impl fmt::Debug for BloomFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BloomFilter")
            .field("bytes", &self.bits.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use softshell_core::rng::Pcg32;

    use super::*;

    /// The filter for `keys`.
    fn filter(keys: &[&[u8]]) -> BloomFilter {
        let mut builder = FilterBuilder::new();
        for key in keys {
            builder.add(key);
        }
        BloomFilter::new(builder.finish()).unwrap()
    }

    #[test]
    fn mix64_is_splitmix64s_finalizer() {
        // Each input is SplitMix64's state after one step from the seed in
        // the comment, so each output is that generator's first output, as
        // its reference implementation in C gives it.
        // Seed 0: state 0x9E3779B97F4A7C15.
        assert_eq!(mix64(0x9E37_79B9_7F4A_7C15), 0xE220_A839_7B1D_CDAF);
        // Seed 1234567: state 1234567 + 0x9E3779B97F4A7C15.
        assert_eq!(
            mix64(1_234_567_u64.wrapping_add(0x9E37_79B9_7F4A_7C15)),
            0x599E_D017_FB08_FC85
        );
        assert_eq!(mix64(0), 0);
    }

    #[test]
    fn the_hash_is_mix64_of_fnv1a64() {
        assert_eq!(hash(b"a"), mix64(0xAF63_DC4C_8601_EC8C));
        assert_eq!(hash(b""), mix64(0xCBF2_9CE4_8422_2325));
    }

    #[test]
    fn probes_step_by_the_high_half_from_the_low_half() {
        let hash = (5_u64 << 32) | 3;
        let positions: Vec<u64> = probes(hash, 1_000).collect();
        assert_eq!(positions, [3, 8, 13, 18, 23, 28, 33]);
        let positions: Vec<u64> = probes(hash, 16).collect();
        assert_eq!(positions, [3, 8, 13, 2, 7, 12, 1]);
        // The sum is exact: with both halves at their largest it passes
        // 2^32 without wrapping in 32 bits.
        let hash = u64::MAX;
        let positions: Vec<u64> = probes(hash, u64::MAX).collect();
        let half = 0xFFFF_FFFF_u64;
        let expected: Vec<u64> = (0..7).map(|i| half + i * half).collect();
        assert_eq!(positions, expected);
        assert!(probes(hash, 1).all(|bit| bit == 0));
    }

    #[test]
    fn bits_count_from_the_low_bit_of_each_byte() {
        assert_eq!(locate(0), (0, 0x01));
        assert_eq!(locate(7), (0, 0x80));
        assert_eq!(locate(8), (1, 0x01));
        assert_eq!(locate(21), (2, 0x20));
    }

    #[test]
    fn a_filter_has_ten_bits_per_key_and_at_least_64() {
        let sizes = [
            (0, 8),
            (1, 8),
            (6, 8),
            (7, 9),
            (8, 10),
            (100, 125),
            (101, 127),
        ];
        for (keys, bytes) in sizes {
            let mut builder = FilterBuilder::new();
            for n in 0..keys {
                builder.add(&u32::to_le_bytes(n));
            }
            assert_eq!(builder.len(), keys as usize);
            assert_eq!(builder.is_empty(), keys == 0);
            assert_eq!(builder.finish().len(), bytes, "{keys} keys");
        }
    }

    #[test]
    fn an_empty_builder_gives_a_filter_that_holds_nothing() {
        let filter = BloomFilter::new(FilterBuilder::new().finish()).unwrap();
        assert_eq!(filter.as_bytes(), [0; 8]);
        assert!(!filter.may_contain(b""));
        assert!(!filter.may_contain(b"anything"));
    }

    #[test]
    fn one_key_sets_exactly_its_probes() {
        let filter = filter(&[b"shell"]);
        let mut expected = [0_u8; 8];
        for bit in probes(hash(b"shell"), 64) {
            let (byte, mask) = locate(bit);
            *expected.get_mut(byte).unwrap() |= mask;
        }
        assert_eq!(filter.as_bytes(), expected);
        assert!(filter.may_contain(b"shell"));
    }

    #[test]
    fn an_empty_bit_array_is_no_filter() {
        assert_eq!(BloomFilter::new(Vec::new()), None);
        let one = BloomFilter::new(vec![0xFF]).unwrap();
        assert!(one.may_contain(b"any key at all"));
        let one = BloomFilter::new(vec![0]).unwrap();
        assert!(!one.may_contain(b"any key at all"));
    }

    #[test]
    fn every_key_added_may_be_present() {
        let mut rng = Pcg32::new(0x5EED, 1);
        let keys: Vec<Vec<u8>> = (0..5_000)
            .map(|_| {
                let len = usize::try_from(rng.range(0..24)).unwrap();
                (0..len).map(|_| rng.next_u32().to_le_bytes()[0]).collect()
            })
            .collect();
        let refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
        let filter = filter(&refs);
        for key in &keys {
            assert!(filter.may_contain(key), "{key:?}");
        }
    }

    #[test]
    fn about_one_absent_key_in_120_is_a_false_positive() {
        // The even numbers below 20,000 are present and the odd ones
        // absent, as 8-byte big-endian keys. With 10 bits per key and 7
        // probes, the expected rate is about 0.82%, and
        // `op_counts::point_lookup_absent` (M4.3) allows 1.2%. A separate
        // model of the format in Python, not kept in the repository, also
        // counts 86, which checks the hash and the probes bit for bit.
        let present: Vec<[u8; 8]> = (0..10_000_u64).map(|n| (n * 2).to_be_bytes()).collect();
        let refs: Vec<&[u8]> = present.iter().map(|key| &key[..]).collect();
        let filter = filter(&refs);
        assert_eq!(filter.as_bytes().len(), 12_500);
        let false_positives = (0..10_000_u64)
            .filter(|n| filter.may_contain(&(n * 2 + 1).to_be_bytes()))
            .count();
        assert_eq!(false_positives, 86);
    }

    #[test]
    fn debug_shows_sizes_not_bits() {
        let mut builder = FilterBuilder::new();
        builder.add(b"secret");
        assert_eq!(format!("{builder:?}"), "FilterBuilder { keys: 1 }");
        let filter = BloomFilter::new(builder.finish()).unwrap();
        assert_eq!(format!("{filter:?}"), "BloomFilter { bytes: 8 }");
    }
}
