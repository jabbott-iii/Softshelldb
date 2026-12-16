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

//! `amplification`: write and space amplification of random overwrites at
//! steady state, with flushes and compactions on the committing thread
//! (`BackgroundMode::Inline`), so every run does the same work for the
//! same seed.
//!
//! The sizes are the defaults scaled down 16 times: 4 MiB memtables and
//! compaction output files, and a 16 MiB level 1. A database of 1,000,000
//! keys, about 116 MB of keys and values, then fills levels 1 and 2, as
//! about 1.9 GB would under the defaults. Preparation loads every key once
//! and compacts them into the deepest level, and each run overwrites
//! 1,000,000 keys drawn uniformly, so the live data stays the same size
//! while every level turns over.
//!
//! Each run measures only its second half, once level 1 has filled:
//!
//! - Write amplification: the bytes flushes and compactions wrote to SST
//!   files in the second half, over the bytes of keys and values its
//!   commits wrote. The WAL isn't counted.
//! - Space amplification: every 20,000 commits of the second half,
//!   `StorageStats::space_amplification`, the bytes of every level over
//!   the bytes of the deepest. The deepest level holds every key once,
//!   because the overwrites add no key, so this is the database's size over
//!   its live data's. The run reports the median sample, and the largest.

use std::path::Path;
use std::time::Instant;

use softshell_core::rng::Pcg32;
use softshell_storage::commit::SyncPolicy;
use softshell_storage::compaction::BackgroundMode;
use softshell_storage::db::{StorageOptions, StorageStats};
use softshell_storage::iter::KeyRange;

use super::{SEED, load, open, put};
use crate::data;
use crate::error::BenchError;
use crate::harness::{Env, Run, Workload, median, nanos_since};

/// The keys of the database.
const LIVE_KEYS: u64 = 1_000_000;

/// The overwrites in each run.
const WRITES: u64 = LIVE_KEYS;

/// The commits between two space-amplification samples.
const SAMPLE_EVERY: u64 = 20_000;

/// The `amplification` workload.
pub(crate) struct Amplification;

/// The options of every database of the workload.
fn options() -> StorageOptions {
    let mut options = StorageOptions::default();
    options.memtable_bytes = 4 << 20;
    options.target_file_bytes = 4 << 20;
    options.l1_target_bytes =
        std::num::NonZeroU64::new(16 << 20).unwrap_or(std::num::NonZeroU64::MIN);
    options.background = BackgroundMode::Inline;
    options
}

/// The bytes flushes and compactions have written to SST files.
fn sst_written(stats: &StorageStats) -> u64 {
    stats.levels.iter().map(|level| level.bytes_written).sum()
}

/// Copies every file of the closed database in `from` into `to`, which is
/// empty.
fn copy_database(from: &Path, to: &Path) -> Result<(), BenchError> {
    let doing = || format!("copying {} to {}", from.display(), to.display());
    for entry in std::fs::read_dir(from).map_err(BenchError::io(doing()))? {
        let entry = entry.map_err(BenchError::io(doing()))?;
        if entry
            .file_type()
            .map_err(BenchError::io(doing()))?
            .is_file()
        {
            std::fs::copy(entry.path(), to.join(entry.file_name()))
                .map_err(BenchError::io(doing()))?;
        }
    }
    Ok(())
}

impl Workload for Amplification {
    fn name(&self) -> &'static str {
        "amplification"
    }

    fn prepare(&mut self, env: &Env) -> Result<(), BenchError> {
        let dir = env.fresh("base")?;
        let storage = open(&env.vfs, &dir, options())?;
        load(&storage, LIVE_KEYS, &mut Pcg32::new(SEED, u64::MAX))?;
        storage
            .compact_range(KeyRange::all())
            .map_err(BenchError::storage("compacting the database"))?;
        storage
            .close()
            .map_err(BenchError::storage("closing the database"))
    }

    fn run(&mut self, env: &Env, run: u32) -> Result<Run, BenchError> {
        let dir = env.fresh("db")?;
        copy_database(&env.dir.join("base"), &dir)?;
        let storage = open(&env.vfs, &dir, options())?;
        let mut rng = Pcg32::new(SEED, u64::from(run));
        let mut latencies = Vec::with_capacity(usize::try_from(WRITES).unwrap_or(0));
        let mut half = StorageStats::default();
        let mut samples = Vec::new();
        let start = Instant::now();
        for n in 1..=WRITES {
            let key = data::scattered_key(rng.range(0..LIVE_KEYS));
            let batch = put(&key, &data::value(&mut rng))?;
            let write = Instant::now();
            storage
                .write(batch, SyncPolicy::Never)
                .map_err(BenchError::storage("committing a write"))?;
            latencies.push(nanos_since(write));
            if n == WRITES / 2 {
                half = storage.stats();
            }
            if n > WRITES / 2 && n.is_multiple_of(SAMPLE_EVERY) {
                samples.extend(storage.stats().space_amplification());
            }
        }
        let elapsed = start.elapsed();
        let end = storage.stats();
        storage
            .close()
            .map_err(BenchError::storage("closing the database"))?;
        let written = sst_written(&end) - sst_written(&half);
        let user = end.user_bytes - half.user_bytes;
        // `as` is exact for sizes below 2^53 bytes.
        let write_amp = (user > 0).then(|| written as f64 / user as f64);
        let largest = samples.iter().copied().fold(f64::NAN, f64::max);
        let mut result = Run::timed(latencies, elapsed);
        result.write_amp = write_amp;
        result.space_amp = median(&samples);
        result.extra = vec![("space_amp_largest", largest)];
        Ok(result)
    }
}
