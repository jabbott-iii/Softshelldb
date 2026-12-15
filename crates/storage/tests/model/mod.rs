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

//! The model that `iter_model` and `model_random_ops` check reads
//! against, a `BTreeMap` of each key's value, and the random keys, ranges,
//! and reads they use to compare a snapshot with it.

use std::collections::BTreeMap;
use std::ops::{Bound, RangeBounds};

use softshell_core::rng::Pcg32;
use softshell_storage::db::{Snapshot, Storage};
use softshell_storage::iter::{Direction, KeyRange};

/// Each key's value, as a snapshot should read it.
pub(crate) type Model = BTreeMap<Vec<u8>, Vec<u8>>;

/// The keys and values a scan yields, in order.
type Scan = Vec<(Vec<u8>, Vec<u8>)>;

/// A user key of up to 3 bytes from 4, so that versions of one key, keys
/// that are prefixes of each other, and `0xFF` bytes are common, or now
/// and then a longer key of any bytes.
pub(crate) fn random_key(rng: &mut Pcg32) -> Vec<u8> {
    const BYTES: [u8; 4] = [0x00, b'a', b'b', 0xFF];
    if rng.range(0..16) == 0 {
        let len = rng.range(4..13);
        return (0..len).map(|_| rng.next_u32().to_le_bytes()[0]).collect();
    }
    let len = rng.range(0..4);
    (0..len)
        .map(|_| BYTES[usize::try_from(rng.range(0..4)).expect("an index below 4 fits a usize")])
        .collect()
}

/// A random bound for one end of a range.
fn random_bound(rng: &mut Pcg32) -> Bound<Vec<u8>> {
    match rng.range(0..5) {
        0 => Bound::Unbounded,
        1 | 2 => Bound::Included(random_key(rng)),
        _ => Bound::Excluded(random_key(rng)),
    }
}

/// A random range: one with two bounds, or a prefix.
pub(crate) fn random_range(rng: &mut Pcg32) -> KeyRange {
    if rng.range(0..3) == 0 {
        return KeyRange::prefix(&random_key(rng));
    }
    let start = random_bound(rng);
    let end = random_bound(rng);
    KeyRange::new(
        start.as_ref().map(Vec::as_slice),
        end.as_ref().map(Vec::as_slice),
    )
}

/// Every key and value of `range` in `storage` at `at`, walked in
/// `direction`.
fn scan(
    storage: &Storage,
    range: &KeyRange,
    at: &Snapshot,
    direction: Direction,
) -> Result<Scan, String> {
    storage
        .iter(range.clone(), at, direction)
        .map_err(|err| err.to_string())?
        .collect::<Result<_, _>>()
        .map_err(|err| err.to_string())
}

/// Checks that `storage` reads at `at` as `model` says, with reads drawn
/// from `rng`.
pub(crate) fn compare(
    storage: &Storage,
    at: &Snapshot,
    model: &Model,
    rng: &mut Pcg32,
) -> Result<(), String> {
    let everything: Vec<_> = model.clone().into_iter().collect();
    let mut ranges = vec![KeyRange::all()];
    ranges.extend((0..12).map(|_| random_range(rng)));
    for range in &ranges {
        let expected: Vec<_> = everything
            .iter()
            .filter(|(key, _)| range.contains(key.as_slice()))
            .cloned()
            .collect();
        let forward = scan(storage, range, at, Direction::Forward)?;
        if forward != expected {
            return Err(format!(
                "{range:?} forward: {forward:?}, expected {expected:?}"
            ));
        }
        let reverse = scan(storage, range, at, Direction::Reverse)?;
        if !reverse.iter().eq(expected.iter().rev()) {
            return Err(format!(
                "{range:?} in reverse: {reverse:?}, expected {expected:?} reversed"
            ));
        }
    }
    for _ in 0..50 {
        let key = random_key(rng);
        let found = storage.get(&key, at).map_err(|err| err.to_string())?;
        let expected = model.get(&key);
        if found.as_ref() != expected {
            return Err(format!(
                "get `{}`: {found:?}, expected {expected:?}",
                key.escape_ascii()
            ));
        }
    }
    Ok(())
}
