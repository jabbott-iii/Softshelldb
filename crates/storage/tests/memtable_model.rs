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

//! `memtable_model`: a memtable checked against a model, a `BTreeMap` of
//! every version, through the public API only. Random batches go into
//! both, snapshots of both are taken along the way, and at the end every
//! snapshot must still read exactly as the model did when it was taken:
//! its versions in both directions, the newest version of a key at a
//! sequence number, and ranges of user keys walked from both ends.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::ops::{Bound, RangeBounds};

use softshell_core::limits::Limits;
use softshell_core::rng::Pcg32;
use softshell_core::testing::check_sized;
use softshell_storage::batch::{MAX_BATCH_BYTES, WriteBatch};
use softshell_storage::key::Sequence;
use softshell_storage::memtable::{Entry, MemTable};

/// A version as the tests compare it: its user key, its sequence number,
/// and a put's value, or `None` for a tombstone.
type Version = (Vec<u8>, u64, Option<Vec<u8>>);

/// A put of a key and a value, or a delete of a key with `None`.
type Write = (Vec<u8>, Option<Vec<u8>>);

/// Each version's value, or `None` for a tombstone, under its user key
/// and its sequence number, newest first.
type Versions = BTreeMap<(Vec<u8>, Reverse<u64>), Option<Vec<u8>>>;

fn version(entry: Entry<'_>) -> Version {
    (
        entry.user_key().to_vec(),
        entry.sequence().get(),
        entry.value().map(<[u8]>::to_vec),
    )
}

/// What a memtable should hold: each version under its user key and its
/// sequence number, newest first.
#[derive(Clone, Debug, Default)]
struct Model {
    versions: Versions,
    data_bytes: usize,
    last_sequence: u64,
}

impl Model {
    fn apply(&mut self, first: u64, writes: &[Write]) {
        for (sequence, (key, value)) in (first..).zip(writes) {
            self.data_bytes += key.len() + 8 + value.as_ref().map_or(0, Vec::len);
            self.versions
                .insert((key.clone(), Reverse(sequence)), value.clone());
            self.last_sequence = sequence;
        }
    }

    /// Every version whose user key is in `user_keys`, in order.
    fn range(&self, user_keys: (Bound<&[u8]>, Bound<&[u8]>)) -> Vec<Version> {
        self.versions
            .iter()
            .filter(|((key, _), _)| user_keys.contains(key.as_slice()))
            .map(|((key, Reverse(sequence)), value)| (key.clone(), *sequence, value.clone()))
            .collect()
    }

    /// The newest version of `user_key` at or below `at`.
    fn get(&self, user_key: &[u8], at: u64) -> Option<Version> {
        self.versions
            .range((user_key.to_vec(), Reverse(at))..)
            .next()
            .filter(|((key, _), _)| key == user_key)
            .map(|((key, Reverse(sequence)), value)| (key.clone(), *sequence, value.clone()))
    }
}

/// A user key of up to 3 bytes from 4, so that versions of one key and
/// keys that are prefixes of each other are common, or now and then a
/// longer key of any bytes.
fn random_key(rng: &mut Pcg32) -> Vec<u8> {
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

/// One batch of a workload, and whether a snapshot is taken after it.
#[derive(Debug)]
struct Step {
    /// How far past the last sequence number the batch starts: 1 for no
    /// gap.
    gap: u64,
    writes: Vec<Write>,
    snapshot: bool,
}

#[derive(Debug)]
struct Workload {
    steps: Vec<Step>,
    /// The seed of the reads that check each snapshot.
    reads: u64,
}

fn workload(rng: &mut Pcg32, size: u32) -> Workload {
    let count = size * 10;
    let steps = (0..count)
        .map(|_| Step {
            gap: if rng.range(0..10) == 0 {
                rng.range(2..1_000)
            } else {
                1
            },
            writes: (0..rng.range(1..9))
                .map(|_| {
                    let value = (rng.range(0..4) != 0).then(|| {
                        let len = rng.range(0..13);
                        (0..len).map(|_| rng.next_u32().to_le_bytes()[0]).collect()
                    });
                    (random_key(rng), value)
                })
                .collect(),
            snapshot: rng.range(0..u64::from(count / 6 + 1)) == 0,
        })
        .collect();
    Workload {
        steps,
        reads: rng.next_u64(),
    }
}

/// Checks that `memtable` reads as `model` does, with reads drawn from
/// `rng`.
fn compare(memtable: &MemTable, model: &Model, rng: &mut Pcg32) -> Result<(), String> {
    if memtable.len() != model.versions.len()
        || memtable.data_bytes() != model.data_bytes
        || memtable.last_sequence().get() != model.last_sequence
    {
        return Err(format!(
            "{memtable:?}, but the model has {} versions, {} bytes, and last sequence number {}",
            model.versions.len(),
            model.data_bytes,
            model.last_sequence
        ));
    }
    let everything = model.range((Bound::Unbounded, Bound::Unbounded));
    let forward: Vec<_> = memtable.iter().map(version).collect();
    if forward != everything {
        return Err("iterating forward differs from the model".into());
    }
    if !memtable
        .iter()
        .rev()
        .map(version)
        .eq(everything.iter().rev().cloned())
    {
        return Err("iterating backward differs from the model".into());
    }

    for _ in 0..200 {
        let key = random_key(rng);
        let at = match rng.range(0..4) {
            0 => 0,
            1 => Sequence::MAX.get(),
            _ => rng.range(0..model.last_sequence + 2),
        };
        let found = memtable
            .get(
                &key,
                Sequence::new(at).expect("`at` is at most `Sequence::MAX`"),
            )
            .map(version);
        let expected = model.get(&key, at);
        if found != expected {
            return Err(format!(
                "get `{}` at {at}: {found:?}, expected {expected:?}",
                key.escape_ascii()
            ));
        }
    }

    for _ in 0..12 {
        let start = random_bound(rng);
        let end = random_bound(rng);
        let bounds = (
            start.as_ref().map(Vec::as_slice),
            end.as_ref().map(Vec::as_slice),
        );
        let expected = model.range(bounds);
        let forward: Vec<_> = memtable.range(bounds).map(version).collect();
        if forward != expected {
            return Err(format!(
                "range {bounds:?} forward: {forward:?}, expected {expected:?}"
            ));
        }
        let backward: Vec<_> = memtable.range(bounds).rev().map(version).collect();
        if !backward.iter().eq(expected.iter().rev()) {
            return Err(format!("range {bounds:?} backward differs"));
        }
        // From both ends at once, in a random order: each version comes
        // out once, and the iterator stays ended.
        let mut iter = memtable.range(bounds);
        let mut front = Vec::new();
        let mut back = Vec::new();
        loop {
            let next = if rng.range(0..2) == 0 {
                iter.next().map(|entry| front.push(version(entry)))
            } else {
                iter.next_back().map(|entry| back.push(version(entry)))
            };
            if next.is_none() {
                break;
            }
        }
        if iter.next().is_some() || iter.next_back().is_some() {
            return Err(format!("range {bounds:?} went on after it ended"));
        }
        front.extend(back.into_iter().rev());
        if front != expected {
            return Err(format!(
                "range {bounds:?} from both ends: {front:?}, expected {expected:?}"
            ));
        }
    }
    Ok(())
}

#[test]
fn memtable_model() {
    check_sized(
        "memtable inserts and snapshots match the model, and old snapshots never change",
        100,
        workload,
        |workload| {
            let limits = Limits::default();
            let mut memtable = MemTable::new();
            let mut model = Model::default();
            let mut snapshots = Vec::new();
            for step in &workload.steps {
                let first = model.last_sequence + step.gap;
                let mut batch = WriteBatch::new(MAX_BATCH_BYTES, &limits);
                for (key, value) in &step.writes {
                    match value {
                        Some(value) => batch.put(key, value),
                        None => batch.delete(key),
                    }
                    .map_err(|err| err.to_string())?;
                }
                let last = memtable
                    .apply(
                        Sequence::new(first).expect("workloads stay far below `Sequence::MAX`"),
                        &batch,
                    )
                    .map_err(|err| err.to_string())?;
                model.apply(first, &step.writes);
                if last.get() != model.last_sequence {
                    return Err(format!(
                        "apply returned {last}, not {}",
                        model.last_sequence
                    ));
                }
                if step.snapshot {
                    snapshots.push((memtable.clone(), model.clone()));
                }
            }
            snapshots.push((memtable, model));
            let mut rng = Pcg32::new(workload.reads, 0);
            for (n, (memtable, model)) in snapshots.iter().enumerate() {
                compare(memtable, model, &mut rng)
                    .map_err(|err| format!("snapshot {n} of {}: {err}", snapshots.len()))?;
            }
            Ok(())
        },
    );
}
