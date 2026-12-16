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

//! `recovery_64mib_wal`: opening a database whose WAL holds 64 MiB of
//! commits that no SST file holds yet.
//!
//! Each run writes the commits with a memtable large enough that none is
//! flushed, then closes the database. Closing syncs the WAL but flushes
//! nothing, so the next open does what it does after a crash: replays every
//! segment into a memtable, flushes that to a level-0 SST file, writes a
//! new manifest, and deletes the old segments. Only that open is timed. A
//! crash could also leave a torn tail, whose cost is reading one partial
//! record.

use std::path::Path;
use std::time::Instant;

use softshell_core::limits::Limits;
use softshell_core::rng::Pcg32;
use softshell_storage::batch::WriteBatch;
use softshell_storage::commit::SyncPolicy;
use softshell_storage::db::StorageOptions;

use super::{BATCH_BYTES, SEED, open};
use crate::data;
use crate::error::BenchError;
use crate::harness::{Env, Run, Workload, nanos_since};

/// The WAL bytes each run writes before the timed open: at least this many.
const WAL_BYTES: u64 = 64 << 20;

/// The puts in each commit.
const PUTS: usize = 100;

/// The commits between two looks at the WAL's size.
const LOOK_EVERY: usize = 64;

/// The `recovery_64mib_wal` workload.
pub(crate) struct Recovery64MibWal;

/// The bytes of the WAL segments in `dir`.
fn wal_bytes(dir: &Path) -> Result<u64, BenchError> {
    let doing = || format!("listing {}", dir.display());
    let mut total = 0;
    for entry in std::fs::read_dir(dir).map_err(BenchError::io(doing()))? {
        let entry = entry.map_err(BenchError::io(doing()))?;
        if entry.path().extension().is_some_and(|ext| ext == "wal") {
            total += entry.metadata().map_err(BenchError::io(doing()))?.len();
        }
    }
    Ok(total)
}

impl Workload for Recovery64MibWal {
    fn name(&self) -> &'static str {
        "recovery_64mib_wal"
    }

    fn run(&mut self, env: &Env, run: u32) -> Result<Run, BenchError> {
        let dir = env.fresh("db")?;
        let mut options = StorageOptions::default();
        // Four times the WAL's size, so no commit switches memtables.
        options.memtable_bytes = 4 * WAL_BYTES as usize;
        let storage = open(&env.vfs, &dir, options)?;
        let mut rng = Pcg32::new(SEED, u64::from(run));
        let mut commits: usize = 0;
        while !commits.is_multiple_of(LOOK_EVERY) || wal_bytes(&dir)? < WAL_BYTES {
            let mut batch = WriteBatch::new(BATCH_BYTES, &Limits::default());
            for _ in 0..PUTS {
                batch
                    .put(&data::scattered_key(rng.next_u64()), &data::value(&mut rng))
                    .map_err(BenchError::storage("adding a put to a batch"))?;
            }
            storage
                .write(batch, SyncPolicy::Never)
                .map_err(BenchError::storage("committing a batch"))?;
            commits += 1;
        }
        storage
            .close()
            .map_err(BenchError::storage("closing the database"))?;
        let wal = wal_bytes(&dir)?;
        let start = Instant::now();
        let storage = open(&env.vfs, &dir, StorageOptions::default())?;
        let latency = nanos_since(start);
        let elapsed = start.elapsed();
        storage
            .close()
            .map_err(BenchError::storage("closing the reopened database"))?;
        // `as` is exact for sizes below 2^53 bytes.
        let mib = wal as f64 / f64::from(1 << 20);
        Ok(Run {
            extra: vec![("wal_mib", mib)],
            ..Run::timed(vec![latency], elapsed)
        })
    }
}
