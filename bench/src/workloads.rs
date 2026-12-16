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

//! The benchmark workloads, one for each budget in `docs/00-overview.md`
//! that roadmap task M4.5 measures, and the YCSB-style workloads, which
//! report numbers without a budget. "Benchmarks" in
//! `docs/subsystems/cli-and-tools.md` describes each.

mod amplification;
mod crc;
mod reads;
mod recovery;
mod writes;
mod ycsb;

use std::path::Path;
use std::sync::Arc;

use softshell_core::limits::Limits;
use softshell_core::rng::Pcg32;
use softshell_platform::vfs::Vfs;
use softshell_storage::batch::WriteBatch;
use softshell_storage::commit::SyncPolicy;
use softshell_storage::db::{Storage, StorageOptions, StorageStats};

use crate::data;
use crate::error::BenchError;
use crate::harness::Workload;

/// The seed every workload's generators start from; each run adds its
/// number as the generator's stream.
pub(crate) const SEED: u64 = 0x5EA5_4E11;

/// The most bytes one write batch may hold: room for [`LOAD_BATCH`] puts.
const BATCH_BYTES: usize = 1 << 20;

/// The puts in each batch that loads a database.
const LOAD_BATCH: u64 = 1_000;

/// Every workload, in the order `cargo xtask bench` runs them.
pub(crate) fn all() -> Vec<Box<dyn Workload>> {
    vec![
        Box::new(crc::Crc32c::new()),
        Box::new(reads::PointReadCached::new()),
        Box::new(writes::RandomWrite),
        Box::new(writes::BulkLoadSorted),
        Box::new(recovery::Recovery64MibWal),
        Box::new(amplification::Amplification),
        Box::new(ycsb::Ycsb::new(ycsb::Mix::A)),
        Box::new(ycsb::Ycsb::new(ycsb::Mix::B)),
        Box::new(ycsb::Ycsb::new(ycsb::Mix::C)),
        Box::new(ycsb::Ycsb::new(ycsb::Mix::E)),
        Box::new(ycsb::Ycsb::new(ycsb::Mix::F)),
    ]
}

/// Opens the database in `dir`.
fn open(vfs: &Arc<dyn Vfs>, dir: &Path, options: StorageOptions) -> Result<Storage, BenchError> {
    Storage::open(Arc::clone(vfs), dir, options)
        .map_err(BenchError::storage("opening the database"))
}

/// A batch of one put.
fn put(key: &[u8], value: &[u8]) -> Result<WriteBatch, BenchError> {
    let mut batch = WriteBatch::new(BATCH_BYTES, &Limits::default());
    batch
        .put(key, value)
        .map_err(BenchError::storage("adding a put to a batch"))?;
    Ok(batch)
}

/// Writes the scattered keys of `0..count`, each with a value from `rng`,
/// in batches of [`LOAD_BATCH`] puts, without syncing each commit.
fn load(storage: &Storage, count: u64, rng: &mut Pcg32) -> Result<(), BenchError> {
    let mut next = 0;
    while next < count {
        let end = count.min(next + LOAD_BATCH);
        let mut batch = WriteBatch::new(BATCH_BYTES, &Limits::default());
        for i in next..end {
            batch
                .put(&data::scattered_key(i), &data::value(rng))
                .map_err(BenchError::storage("adding a put to a batch"))?;
        }
        storage
            .write(batch, SyncPolicy::Never)
            .map_err(BenchError::storage("loading the database"))?;
        next = end;
    }
    Ok(())
}

/// Where the background work of a write workload's run went, from its
/// stats, in seconds: the time commits spent slowed down or stalled by
/// backpressure, and the time flushes and compactions took. These explain
/// a missed write budget.
fn background_seconds(stats: &StorageStats) -> Vec<(&'static str, f64)> {
    vec![
        ("stalled_seconds", stats.stall_time.as_secs_f64()),
        ("flush_seconds", stats.flush_time.as_secs_f64()),
        ("compaction_seconds", stats.compaction_time.as_secs_f64()),
    ]
}

/// The bytes of one put of [`data::KEY_BYTES`] and [`data::VALUE_BYTES`].
const ENTRY_BYTES: u64 = (data::KEY_BYTES + data::VALUE_BYTES) as u64;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workload_names_are_the_specs_and_unique() {
        let names: Vec<&str> = all().iter().map(|w| w.name()).collect();
        assert_eq!(
            names,
            [
                "crc32c",
                "point_read_cached",
                "random_write",
                "bulk_load_sorted",
                "recovery_64mib_wal",
                "amplification",
                "ycsb_a",
                "ycsb_b",
                "ycsb_c",
                "ycsb_e",
                "ycsb_f",
            ]
        );
    }
}
