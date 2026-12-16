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

//! `point_read_cached`: point reads on one thread of keys whose data blocks
//! are all in the block cache.

use std::hint::black_box;
use std::time::Instant;

use softshell_core::rng::Pcg32;
use softshell_storage::db::{Storage, StorageOptions};
use softshell_storage::iter::KeyRange;

use super::{SEED, load, open};
use crate::data;
use crate::error::BenchError;
use crate::harness::{Env, NOT_PREPARED, Run, Workload, nanos_since};

/// The keys the database holds: about 29 MB of keys and values, whose
/// blocks the default 64 MiB block cache holds with room to spare.
pub(super) const KEYS: u64 = 250_000;

/// The reads in each run.
const READS: usize = 1_000_000;

/// Loads [`KEYS`] scattered keys into a new database in `env`, under the
/// default options, compacts them into one level of SST files, and reads
/// each key once, so every data block is in the block cache.
pub(super) fn loaded(env: &Env) -> Result<Storage, BenchError> {
    let dir = env.fresh("db")?;
    let storage = open(&env.vfs, &dir, StorageOptions::default())?;
    load(&storage, KEYS, &mut Pcg32::new(SEED, u64::MAX))?;
    storage
        .compact_range(KeyRange::all())
        .map_err(BenchError::storage("compacting the database"))?;
    let snapshot = storage.snapshot();
    for i in 0..KEYS {
        storage
            .get(&data::scattered_key(i), &snapshot)
            .map_err(BenchError::storage("reading every key once"))?;
    }
    Ok(storage)
}

/// The `point_read_cached` workload.
pub(crate) struct PointReadCached {
    storage: Option<Storage>,
}

impl PointReadCached {
    pub(crate) fn new() -> Self {
        Self { storage: None }
    }
}

impl Workload for PointReadCached {
    fn name(&self) -> &'static str {
        "point_read_cached"
    }

    fn prepare(&mut self, env: &Env) -> Result<(), BenchError> {
        self.storage = Some(loaded(env)?);
        Ok(())
    }

    fn run(&mut self, _env: &Env, run: u32) -> Result<Run, BenchError> {
        let storage = self.storage.as_ref().ok_or(NOT_PREPARED)?;
        let mut rng = Pcg32::new(SEED, u64::from(run));
        let snapshot = storage.snapshot();
        let before = storage.stats();
        let mut latencies = Vec::with_capacity(READS);
        let start = Instant::now();
        for _ in 0..READS {
            let key = data::scattered_key(rng.range(0..KEYS));
            let read = Instant::now();
            let value = storage
                .get(&key, &snapshot)
                .map_err(BenchError::storage("reading a key"))?;
            latencies.push(nanos_since(read));
            if black_box(value).is_none() {
                return Err(BenchError::Broken(
                    "a key the workload loaded reads as missing",
                ));
            }
        }
        let elapsed = start.elapsed();
        let after = storage.stats();
        let hits = after.block_cache_hits - before.block_cache_hits;
        let misses = after.block_cache_misses - before.block_cache_misses;
        // `as` is exact for counts below 2^53.
        let hit_ratio = hits as f64 / (hits + misses).max(1) as f64;
        Ok(Run {
            extra: vec![("block_cache_hit_ratio", hit_ratio)],
            ..Run::timed(latencies, elapsed)
        })
    }

    fn finish(&mut self) -> Result<(), BenchError> {
        match self.storage.take() {
            Some(storage) => storage
                .close()
                .map_err(BenchError::storage("closing the database")),
            None => Ok(()),
        }
    }
}
