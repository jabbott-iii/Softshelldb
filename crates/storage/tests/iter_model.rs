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

//! `iter_model`: reads through `Storage` checked against a model, a
//! `BTreeMap` of each key's value, through the public API only. Random
//! batches go into both, under memtable sizes small enough that commits
//! switch memtables and flush them to SST files as they go, with explicit
//! flushes too. Snapshots of both are taken along the way, and at the end
//! every snapshot must still read exactly as the model did when it was
//! taken: ranges and prefixes walked forward and in reverse, and point
//! reads.

use std::collections::BTreeMap;
use std::ops::{Bound, RangeBounds};
use std::path::Path;
use std::sync::Arc;

use softshell_core::limits::Limits;
use softshell_core::rng::Pcg32;
use softshell_core::testing::check_sized;
use softshell_platform::mem::MemVfs;
use softshell_storage::batch::WriteBatch;
use softshell_storage::commit::SyncPolicy;
use softshell_storage::db::{Snapshot, Storage, StorageOptions};
use softshell_storage::iter::{Direction, KeyRange};

/// Each key's value, as a snapshot should read it.
type Model = BTreeMap<Vec<u8>, Vec<u8>>;

/// The keys and values a scan yields, in order.
type Scan = Vec<(Vec<u8>, Vec<u8>)>;

/// A put of a key and a value, or a delete of a key with `None`.
type Write = (Vec<u8>, Option<Vec<u8>>);

/// A user key of up to 3 bytes from 4, so that versions of one key, keys
/// that are prefixes of each other, and `0xFF` bytes are common, or now
/// and then a longer key of any bytes.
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

/// A random range: one with two bounds, or a prefix.
fn random_range(rng: &mut Pcg32) -> KeyRange {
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

/// What happens after one batch.
#[derive(Debug)]
enum After {
    Nothing,
    /// Take a snapshot, and keep it to the end.
    Snapshot,
    /// Flush every memtable.
    Flush,
}

/// One batch of a workload, and what follows it.
#[derive(Debug)]
struct Step {
    writes: Vec<Write>,
    sync: SyncPolicy,
    after: After,
}

#[derive(Debug)]
struct Workload {
    /// The active memtable's size that switches to a new one: 0 switches
    /// before every commit.
    memtable_bytes: usize,
    steps: Vec<Step>,
    /// The seed of the reads that check each snapshot.
    reads: u64,
}

fn workload(rng: &mut Pcg32, size: u32) -> Workload {
    // Each commit can make a level-0 file, and until a table cache comes
    // with roadmap task M4.3 every read opens each file that overlaps its
    // range, so the workloads stay small.
    let count = size * 2;
    let steps = (0..count)
        .map(|_| Step {
            writes: (0..rng.range(1..6))
                .map(|_| {
                    let value = (rng.range(0..3) != 0).then(|| {
                        let len = rng.range(0..9);
                        (0..len).map(|_| rng.next_u32().to_le_bytes()[0]).collect()
                    });
                    (random_key(rng), value)
                })
                .collect(),
            sync: if rng.range(0..2) == 0 {
                SyncPolicy::Always
            } else {
                SyncPolicy::Never
            },
            after: match rng.range(0..u64::from(count / 8 + 4)) {
                0 => After::Snapshot,
                1 => After::Flush,
                _ => After::Nothing,
            },
        })
        .collect();
    Workload {
        memtable_bytes: [0, 128, 512, 2048, 64 * 1024 * 1024]
            [usize::try_from(rng.range(0..5)).expect("an index below 5 fits a usize")],
        steps,
        reads: rng.next_u64(),
    }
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
fn compare(storage: &Storage, at: &Snapshot, model: &Model, rng: &mut Pcg32) -> Result<(), String> {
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

#[test]
fn iter_model() {
    check_sized(
        "ranges and prefixes at random snapshots match the model in both directions",
        64,
        workload,
        |workload| {
            let mut options = StorageOptions::default();
            options.memtable_bytes = workload.memtable_bytes;
            let storage = Storage::open(Arc::new(MemVfs::new()), Path::new("db"), options)
                .map_err(|err| err.to_string())?;
            let limits = Limits::default();
            let mut model = Model::new();
            let mut snapshots = Vec::new();
            for step in &workload.steps {
                let mut batch = WriteBatch::new(1 << 20, &limits);
                for (key, value) in &step.writes {
                    match value {
                        Some(value) => batch.put(key, value),
                        None => batch.delete(key),
                    }
                    .map_err(|err| err.to_string())?;
                    match value {
                        Some(value) => model.insert(key.clone(), value.clone()),
                        None => model.remove(key),
                    };
                }
                storage
                    .write(batch, step.sync)
                    .map_err(|err| err.to_string())?;
                match step.after {
                    After::Nothing => {}
                    After::Snapshot => snapshots.push((storage.snapshot(), model.clone())),
                    After::Flush => storage.flush().map_err(|err| err.to_string())?,
                }
            }
            snapshots.push((storage.snapshot(), model));
            let mut rng = Pcg32::new(workload.reads, 0);
            for (n, (at, model)) in snapshots.iter().enumerate() {
                compare(&storage, at, model, &mut rng)
                    .map_err(|err| format!("snapshot {n} of {}, {at:?}: {err}", snapshots.len()))?;
            }
            storage.close().map_err(|err| err.to_string())
        },
    );
}
