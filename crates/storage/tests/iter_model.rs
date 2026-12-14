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

mod model;

use std::path::Path;
use std::sync::Arc;

use softshell_core::limits::Limits;
use softshell_core::rng::Pcg32;
use softshell_core::testing::check_sized;
use softshell_platform::mem::MemVfs;
use softshell_storage::batch::WriteBatch;
use softshell_storage::commit::SyncPolicy;
use softshell_storage::db::{Storage, StorageOptions};

use model::{Model, compare, random_key};

/// A put of a key and a value, or a delete of a key with `None`.
type Write = (Vec<u8>, Option<Vec<u8>>);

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
