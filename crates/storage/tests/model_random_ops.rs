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

//! `model_random_ops`: random puts, deletes, snapshots, flushes,
//! compactions, and reopens through `Storage`, checked against a model, a
//! `BTreeMap` of each key's value, through the public API only.
//!
//! Each operation goes to both. Reads of the latest state, and of every
//! snapshot taken since the last reopen, must match the model as it was:
//! ranges and prefixes walked forward and in reverse, and point reads. A
//! snapshot is read only through the `Storage` that took it, so each reopen
//! first checks the snapshots, then closes or drops the database, opens it
//! again, and checks that it recovered every commit and reads as the
//! model. Each workload picks small files and levels, so compactions run
//! often, and runs them on background threads or on the committing thread
//! (`BackgroundMode`), besides the `compact_range` calls it makes.

mod model;

use std::num::{NonZeroU64, NonZeroUsize};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use softshell_core::error::Chain;
use softshell_core::limits::Limits;
use softshell_core::rng::Pcg32;
use softshell_core::testing::check_sized;
use softshell_platform::mem::MemVfs;
use softshell_storage::batch::WriteBatch;
use softshell_storage::commit::SyncPolicy;
use softshell_storage::compaction::BackgroundMode;
use softshell_storage::db::{Snapshot, Storage, StorageOptions};
use softshell_storage::iter::KeyRange;

use model::{Model, compare, random_key, random_range};

/// The database's directory.
const DIR: &str = "db";

/// A put of a key and a value, or a delete of a key with `None`.
type Write = (Vec<u8>, Option<Vec<u8>>);

/// How a reopen ends the open database.
#[derive(Clone, Copy, Debug)]
enum End {
    Close,
    /// Drop it, which closes it too.
    Drop,
}

#[derive(Debug)]
enum Op {
    /// Commit these writes as one batch.
    Write {
        writes: Vec<Write>,
        sync: SyncPolicy,
    },
    /// Take a snapshot, and keep it until the next reopen.
    Snapshot,
    /// Read the latest state.
    Read,
    /// Flush every memtable.
    Flush,
    /// Compact every file that may hold a key of the range.
    Compact(KeyRange),
    /// Check the snapshots, end the database, and open it again.
    Reopen(End),
}

#[derive(Debug)]
struct Workload {
    /// The active memtable's size that switches to a new one: 0 switches
    /// before every commit.
    memtable_bytes: usize,
    /// Where flushes and compactions run.
    background: BackgroundMode,
    /// The size at which a compaction starts a new file: 0 starts one at
    /// each new key once a block is written.
    target_file_bytes: u64,
    /// Level 1's size target.
    l1_target_bytes: NonZeroU64,
    /// The level-0 file count that makes a compaction due.
    l0_compaction_trigger: NonZeroUsize,
    ops: Vec<Op>,
    /// The seed of the reads that check each state.
    reads: u64,
}

fn random_value(rng: &mut Pcg32) -> Vec<u8> {
    let len = rng.range(0..9);
    (0..len).map(|_| rng.next_u32().to_le_bytes()[0]).collect()
}

fn random_sync(rng: &mut Pcg32) -> SyncPolicy {
    match rng.range(0..3) {
        0 => SyncPolicy::Always,
        1 => SyncPolicy::Interval(Duration::from_millis(1)),
        _ => SyncPolicy::Never,
    }
}

/// One of `from`, picked at random.
fn pick<T: Copy>(rng: &mut Pcg32, from: &[T]) -> T {
    let len = u64::try_from(from.len()).expect("a slice's length fits a u64");
    let index = usize::try_from(rng.range(0..len)).expect("an index of a slice fits a usize");
    *from.get(index).expect("the index is below the length")
}

fn workload(rng: &mut Pcg32, size: u32) -> Workload {
    // Each reopen flushes the WAL to a level-0 file, and until a table
    // cache comes with roadmap task M4.3 every read opens each file that
    // overlaps its range, so the workloads stay small.
    let count = size + 8;
    let ops = (0..count)
        .map(|_| match rng.range(0..21) {
            0 | 1 => Op::Snapshot,
            2 | 3 => Op::Read,
            4 => Op::Flush,
            5 => Op::Reopen(End::Close),
            6 => Op::Reopen(End::Drop),
            7 => Op::Compact(random_range(rng)),
            _ => Op::Write {
                writes: (0..rng.range(1..6))
                    .map(|_| {
                        let value = (rng.range(0..3) != 0).then(|| random_value(rng));
                        (random_key(rng), value)
                    })
                    .collect(),
                sync: random_sync(rng),
            },
        })
        .collect();
    Workload {
        memtable_bytes: pick(rng, &[0, 128, 512, 2048, 64 * 1024 * 1024]),
        background: pick(rng, &[BackgroundMode::Inline, BackgroundMode::Threads]),
        target_file_bytes: pick(rng, &[0, 256, 4096, 64 * 1024 * 1024]),
        l1_target_bytes: NonZeroU64::new(pick(rng, &[1, 512, 4096, 256 * 1024 * 1024]))
            .expect("no choice is 0"),
        l0_compaction_trigger: NonZeroUsize::new(pick(rng, &[1, 2, 4])).expect("no choice is 0"),
        ops,
        reads: rng.next_u64(),
    }
}

/// What a run expects of the database.
struct Run {
    vfs: Arc<MemVfs>,
    options: StorageOptions,
    model: Model,
    /// The last sequence number committed.
    last: u64,
    /// The snapshots taken since the last reopen, each with the model as
    /// it was then.
    snapshots: Vec<(Snapshot, Model)>,
    rng: Pcg32,
}

impl Run {
    fn open(&self) -> Result<Storage, String> {
        Storage::open(self.vfs.clone(), Path::new(DIR), self.options.clone())
            .map_err(|err| format!("the open failed: {}", Chain::new(&err)))
    }

    fn write(
        &mut self,
        storage: &Storage,
        writes: &[Write],
        sync: SyncPolicy,
    ) -> Result<(), String> {
        let mut batch = WriteBatch::new(1 << 20, &Limits::default());
        for (key, value) in writes {
            match value {
                Some(value) => batch.put(key, value),
                None => batch.delete(key),
            }
            .map_err(|err| err.to_string())?;
            match value {
                Some(value) => self.model.insert(key.clone(), value.clone()),
                None => self.model.remove(key),
            };
        }
        let last = storage
            .write(batch, sync)
            .map_err(|err| format!("the commit failed: {}", Chain::new(&err)))?
            .get();
        let expected = self.last + u64::try_from(writes.len()).map_err(|err| err.to_string())?;
        if last != expected {
            return Err(format!("the commit took sequence {last}, not {expected}"));
        }
        self.last = last;
        Ok(())
    }

    /// Reads the latest state, which must hold every commit.
    fn read(&mut self, storage: &Storage) -> Result<(), String> {
        let at = storage.snapshot();
        if at.sequence().get() != self.last {
            return Err(format!(
                "the snapshot is at sequence {}, not {}",
                at.sequence().get(),
                self.last
            ));
        }
        compare(storage, &at, &self.model, &mut self.rng)
            .map_err(|err| format!("the latest state: {err}"))
    }

    /// Checks every snapshot taken since the last reopen, and forgets them.
    fn check_snapshots(&mut self, storage: &Storage) -> Result<(), String> {
        let snapshots = std::mem::take(&mut self.snapshots);
        for (n, (at, model)) in snapshots.iter().enumerate() {
            compare(storage, at, model, &mut self.rng)
                .map_err(|err| format!("snapshot {n} of {}, {at:?}: {err}", snapshots.len()))?;
        }
        Ok(())
    }

    /// Checks the snapshots, ends `storage`, opens the database again, and
    /// checks that it holds every commit.
    fn reopen(&mut self, storage: Storage, end: End) -> Result<Storage, String> {
        self.check_snapshots(&storage)?;
        match end {
            End::Close => storage
                .close()
                .map_err(|err| format!("the close failed: {}", Chain::new(&err)))?,
            End::Drop => drop(storage),
        }
        let storage = self.open()?;
        self.read(&storage)
            .map_err(|err| format!("after a reopen: {err}"))?;
        Ok(storage)
    }
}

#[test]
fn model_random_ops() {
    check_sized(
        "random puts, deletes, snapshots, flushes, compactions, and reopens match the model",
        48,
        workload,
        |workload| {
            let mut options = StorageOptions::default();
            options.memtable_bytes = workload.memtable_bytes;
            options.background = workload.background;
            options.target_file_bytes = workload.target_file_bytes;
            options.l1_target_bytes = workload.l1_target_bytes;
            options.l0_compaction_trigger = workload.l0_compaction_trigger;
            let mut run = Run {
                vfs: Arc::new(MemVfs::new()),
                options,
                model: Model::new(),
                last: 0,
                snapshots: Vec::new(),
                rng: Pcg32::new(workload.reads, 0),
            };
            let mut storage = run.open()?;
            for (n, op) in workload.ops.iter().enumerate() {
                let failed = |err| format!("operation {n}, {op:?}: {err}");
                match op {
                    Op::Write { writes, sync } => {
                        run.write(&storage, writes, *sync).map_err(failed)?;
                    }
                    Op::Snapshot => run.snapshots.push((storage.snapshot(), run.model.clone())),
                    Op::Read => run.read(&storage).map_err(failed)?,
                    Op::Flush => storage
                        .flush()
                        .map_err(|err| failed(format!("the flush failed: {}", Chain::new(&err))))?,
                    Op::Compact(range) => storage.compact_range(range.clone()).map_err(|err| {
                        failed(format!("the compaction failed: {}", Chain::new(&err)))
                    })?,
                    Op::Reopen(end) => storage = run.reopen(storage, *end).map_err(failed)?,
                }
            }
            let storage = run
                .reopen(storage, End::Close)
                .map_err(|err| format!("at the end: {err}"))?;
            storage
                .close()
                .map_err(|err| format!("the last close failed: {}", Chain::new(&err)))
        },
    );
}
