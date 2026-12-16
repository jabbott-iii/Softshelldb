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

//! The seeded generators that every workload's data comes from: keys in
//! sorted or scattered order, values, and Zipfian choices. Nothing is
//! downloaded, and the same seed gives the same data on every machine.

use softshell_core::rng::Pcg32;

/// The length of every key: 16 hexadecimal digits.
pub(crate) const KEY_BYTES: usize = 16;

/// The length of every value, as the random-write budget states.
pub(crate) const VALUE_BYTES: usize = 100;

/// `n` as 16 lowercase hexadecimal digits, so keys sort as their numbers do.
fn hex(n: u64) -> [u8; KEY_BYTES] {
    let mut key = [0; KEY_BYTES];
    for (i, digit) in key.iter_mut().enumerate() {
        // `i` < 16, so the shift is at most 60.
        let nibble = (n >> (60 - 4 * i)) & 0xF;
        *digit = b"0123456789abcdef"[nibble as usize];
    }
    key
}

/// Key `i` in sorted order: the keys of 0, 1, 2, … sort in that order.
pub(crate) fn sorted_key(i: u64) -> [u8; KEY_BYTES] {
    hex(i)
}

/// Key `i` in scattered order: `i` times an odd constant, so neighboring
/// indexes land far apart in the key space, and no two indexes share a key.
pub(crate) fn scattered_key(i: u64) -> [u8; KEY_BYTES] {
    hex(i.wrapping_mul(0x9E37_79B9_7F4A_7C15))
}

/// A value of [`VALUE_BYTES`]: random bytes, then a copy of them, so block
/// compression stores it in about half its size, as values with some
/// repetition in them compress.
pub(crate) fn value(rng: &mut Pcg32) -> [u8; VALUE_BYTES] {
    let mut value = [0; VALUE_BYTES];
    let (random, copy) = value.split_at_mut(VALUE_BYTES / 2);
    for chunk in random.chunks_mut(4) {
        let bytes = rng.next_u32().to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
    copy.copy_from_slice(random);
    value
}

/// Indexes from 0 to `n − 1` with Zipfian frequencies: index `i` comes up
/// in proportion to `1 / (i + 1)^θ`, so a few indexes get most of the
/// choices. This is the generator of the Yahoo! Cloud Serving Benchmark
/// (YCSB), from Gray et al., "Quickly Generating Billion-Record Synthetic
/// Databases" (SIGMOD 1994), with YCSB's θ of 0.99.
#[derive(Clone, Debug)]
pub(crate) struct Zipfian {
    n: u64,
    theta: f64,
    alpha: f64,
    zeta_n: f64,
    eta: f64,
}

impl Zipfian {
    /// YCSB's skew.
    pub(crate) const THETA: f64 = 0.99;

    /// A generator over `0..n`, with skew `theta` between 0 and 1. `n` is at
    /// least 2.
    pub(crate) fn new(n: u64, theta: f64) -> Self {
        let n = n.max(2);
        let zeta = |count: u64| (1..=count).map(|i| (i as f64).powf(-theta)).sum::<f64>();
        let zeta_n = zeta(n);
        let zeta_2 = zeta(2);
        // `as` is exact for counts below 2^53.
        let eta = (1.0 - (2.0 / n as f64).powf(1.0 - theta)) / (1.0 - zeta_2 / zeta_n);
        Self {
            n,
            theta,
            alpha: 1.0 / (1.0 - theta),
            zeta_n,
            eta,
        }
    }

    /// The next index, from 0 to `n − 1`.
    pub(crate) fn next(&self, rng: &mut Pcg32) -> u64 {
        let u = rng.next_f64();
        let uz = u * self.zeta_n;
        if uz < 1.0 {
            return 0;
        }
        if uz < 1.0 + 0.5_f64.powf(self.theta) {
            return 1;
        }
        let scaled = self.n as f64 * (self.eta * u - self.eta + 1.0).powf(self.alpha);
        // `as` saturates, and the `min` keeps a rounding at the top in range.
        (scaled as u64).min(self.n - 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorted_keys_sort_as_their_indexes() {
        assert_eq!(&sorted_key(0), b"0000000000000000");
        assert_eq!(&sorted_key(255), b"00000000000000ff");
        assert_eq!(&sorted_key(u64::MAX), b"ffffffffffffffff");
        let keys: Vec<_> = [0, 1, 9, 10, 16, 1 << 40, u64::MAX]
            .map(sorted_key)
            .to_vec();
        assert!(keys.is_sorted());
    }

    #[test]
    fn scattered_keys_are_distinct_and_out_of_order() {
        let keys: Vec<_> = (0..10_000).map(scattered_key).collect();
        let mut sorted = keys.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), keys.len());
        assert!(!keys.is_sorted());
        assert_eq!(&scattered_key(0), b"0000000000000000");
        assert_eq!(&scattered_key(1), b"9e3779b97f4a7c15");
    }

    #[test]
    fn values_repeat_their_random_half_and_follow_the_seed() {
        let mut rng = Pcg32::new(7, 0);
        let first = value(&mut rng);
        assert_eq!(first[..50], first[50..]);
        let second = value(&mut rng);
        assert_ne!(first, second);
        assert_eq!(value(&mut Pcg32::new(7, 0)), first);
    }

    #[test]
    fn zipfian_stays_in_range_and_favors_the_first_indexes() {
        let n = 1_000;
        let zipf = Zipfian::new(n, Zipfian::THETA);
        let mut rng = Pcg32::new(1, 2);
        let mut counts = vec![0_u32; 1_000];
        let draws = 200_000;
        for _ in 0..draws {
            let i = zipf.next(&mut rng);
            assert!(i < n);
            counts[usize::try_from(i).expect("small")] += 1;
        }
        // Index 0 comes up with probability 1 / zeta(n), about 13.4% for
        // n = 1,000; index 1 about half as often; and the most frequent
        // tenth of the indexes takes most draws.
        let p0 = f64::from(counts[0]) / f64::from(draws);
        assert!((0.12..0.15).contains(&p0), "{p0}");
        let ratio = f64::from(counts[0]) / f64::from(counts[1]);
        assert!((1.8..2.2).contains(&ratio), "{ratio}");
        let top: u32 = counts[..100].iter().sum();
        assert!(top > draws / 2, "{top}");
        assert!(counts[999] < counts[0]);
    }

    #[test]
    fn zipfian_follows_the_seed() {
        let zipf = Zipfian::new(100, Zipfian::THETA);
        let draws = |seed| {
            let mut rng = Pcg32::new(seed, 0);
            (0..20).map(|_| zipf.next(&mut rng)).collect::<Vec<_>>()
        };
        assert_eq!(draws(3), draws(3));
        assert_ne!(draws(3), draws(4));
    }
}
